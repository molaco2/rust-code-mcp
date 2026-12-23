//! Per-workspace operation locks for index/cache state.
//!
//! P10 (10.06/10.07): a global read/write barrier plus one read/write lock per workspace root
//! identity. Every workspace operation holds the barrier for read and its workspace lock for read
//! (shared) or write (exclusive); `lock_all` holds the barrier for write. Order: global → map →
//! workspace; the map mutex is never held across an await.
//!
//! Rule: a task that holds a guard never acquires another registry lock. tokio's locks are fair
//! and write-preferring, so a queued `lock_all` (or a queued writer on the same workspace) blocks the
//! second acquisition behind the first guard forever.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::{Context, Poll, Wake, Waker};

use rmc_workspace_fs::{RootIdentity, WorkspaceFs, WorkspaceRoot};
use tokio::sync::{
    Notify, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore,
    TryAcquireError,
};
use tokio::task::JoinError;

/// Process-monotonic identifier assigned to every distinct workspace lock acquisition and
/// preserved across atomic [`WorkspaceLockGuard::downgrade`].
static NEXT_ACQUISITION_ID: AtomicU64 = AtomicU64::new(1);

/// Global bound on reads admitted through [`WorkspaceLockGuard::run_read`] at once.
pub const READ_ADMISSION_LIMIT: usize = WORKSPACE_READ_LIMIT + 1;
/// Per-workspace bound on admitted reads: 12 readers of one snapshot overlap. The global bound is
/// one above it, so at least one global permit is never held by a single workspace: a reader of
/// another workspace always finds a permit as soon as it is queued, however many readers the busy
/// workspace has. Both bounds apply; workspace permit first, then global (the global permit is
/// never held while waiting for a workspace permit, so no cycle).
pub const WORKSPACE_READ_LIMIT: usize = 12;
/// Bound on readers waiting for an admission permit (workspace or global). A reader that would
/// exceed it is refused with [`ReadError::QueueFull`] and drops its guard; waiters are counted in
/// [`waiting_count`](WorkspaceLockRegistry::waiting_count) while blocked.
pub const READ_ADMISSION_QUEUE_LIMIT: usize = 64;

/// Failure of [`WorkspaceLockGuard::run_read`].
#[derive(Debug)]
pub enum ReadError {
    /// The owned read task panicked or was cancelled.
    Join(JoinError),
    /// More than [`READ_ADMISSION_QUEUE_LIMIT`] readers already wait for admission; nothing ran.
    QueueFull { limit: usize },
}

impl ReadError {
    pub fn is_panic(&self) -> bool {
        matches!(self, Self::Join(error) if error.is_panic())
    }
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Join(error) if error.is_cancelled())
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Join(error) => error.fmt(f),
            Self::QueueFull { limit } => write!(
                f,
                "read admission queue is full ({limit} readers already wait); retry later"
            ),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<JoinError> for ReadError {
    fn from(error: JoinError) -> Self {
        Self::Join(error)
    }
}

/// Failure of [`WorkspaceLockGuard::run_exclusive_async`].
#[derive(Debug)]
pub enum ExclusiveRunError {
    /// The guard holds the workspace for read only; exclusive work never ran.
    SharedGuard,
    /// The owned exclusive task panicked or was cancelled.
    Join(JoinError),
}

impl ExclusiveRunError {
    pub fn is_panic(&self) -> bool {
        matches!(self, Self::Join(error) if error.is_panic())
    }
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Join(error) if error.is_cancelled())
    }
}

impl fmt::Display for ExclusiveRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SharedGuard => f.write_str(
                "exclusive async operation requires the workspace exclusive lock; the held guard is shared",
            ),
            Self::Join(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ExclusiveRunError {}

impl From<JoinError> for ExclusiveRunError {
    fn from(error: JoinError) -> Self {
        Self::Join(error)
    }
}

/// One live workspace: its operation lock and its read-admission cap.
struct WorkspaceEntry {
    lock: Arc<RwLock<()>>,
    reads: Arc<Semaphore>,
}

/// A workspace admission permit. It keeps its [`WorkspaceEntry`] alive, so the weak map entry
/// cannot die (and a new 12-permit semaphore replace it) while a permit is outstanding.
struct WorkspacePermit {
    _permit: OwnedSemaphorePermit,
    _entry: Arc<WorkspaceEntry>,
}

/// Registry of async locks keyed by exact, kind-bound workspace root identity.
#[derive(Clone)]
pub struct WorkspaceLockRegistry {
    identity: Arc<()>,
    global: Arc<RwLock<()>>,
    read_admission: Arc<Semaphore>,
    /// Workspace locks by root identity. A lock lives while a guard or an acquirer holds it; dead
    /// entries are pruned on insert, so the map holds at most the live locks plus the new one.
    locks: Arc<Mutex<HashMap<RootIdentity, Weak<WorkspaceEntry>>>>,
    /// Count of tasks currently inside an acquisition path (`lock_*`) awaiting their lock, plus a
    /// notifier pulsed on every change. This is observability for a DETERMINISTIC contention
    /// barrier ([`await_contention`](Self::await_contention)): a serialization test can wait
    /// until a competing acquirer is *provably blocked on the lock* — not merely
    /// spawned-but-unscheduled — so the proof needs no timing sleep.
    waiting: Arc<AtomicUsize>,
    waiting_changed: Arc<Notify>,
    /// Readers blocked for an admission permit; bounded by [`READ_ADMISSION_QUEUE_LIMIT`].
    read_queued: Arc<AtomicUsize>,
}

/// Which side of its workspace lock a [`WorkspaceLockGuard`] holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceLockMode {
    Shared,
    Exclusive,
}

/// Refusal of an operation that needs the workspace exclusive lock (fail closed).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceLockError {
    /// The guard holds the workspace for read only.
    SharedGuard,
    /// The guard holds another workspace.
    OtherWorkspace,
    /// The guard was acquired from another runtime's registry.
    WrongRegistry,
}

impl fmt::Display for WorkspaceLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SharedGuard => "operation requires the workspace exclusive lock; the held guard is shared",
            Self::OtherWorkspace => "operation requires the workspace exclusive lock; the held guard names another workspace",
            Self::WrongRegistry => "operation requires a guard from this workspace lock registry",
        })
    }
}

impl std::error::Error for WorkspaceLockError {}

impl Default for WorkspaceLockRegistry {
    fn default() -> Self {
        Self {
            identity: Arc::new(()),
            global: Arc::new(RwLock::new(())),
            read_admission: Arc::new(Semaphore::new(READ_ADMISSION_LIMIT)),
            locks: Arc::new(Mutex::new(HashMap::new())),
            waiting: Arc::new(AtomicUsize::new(0)),
            waiting_changed: Arc::new(Notify::new()),
            read_queued: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl WorkspaceLockRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this guard belongs to this registry (including its clones), not just its root.
    pub fn owns(&self, guard: &WorkspaceLockGuard) -> bool {
        guard.belongs_to(self)
    }

    fn lock_for(&self, root: &WorkspaceFs) -> Arc<WorkspaceEntry> {
        let key = root.identity();
        // Only valid `Weak`s are ever stored and no code that can panic runs under this mutex, so
        // a poisoned map is still consistent.
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let entry = Arc::new(WorkspaceEntry {
            lock: Arc::new(RwLock::new(())),
            reads: Arc::new(Semaphore::new(WORKSPACE_READ_LIMIT)),
        });
        locks.insert(key, Arc::downgrade(&entry));
        entry
    }

    /// Take one permit, waiting only when none is free. A blocked reader is visible in
    /// `waiting_count` and counts against [`READ_ADMISSION_QUEUE_LIMIT`]; beyond it, refuse.
    ///
    /// The queue slot is reserved with a compare-exchange (never above the limit, so no transient
    /// overcount) and the permit is tried again after the reservation and before a refusal, so a
    /// permit freed in between is never missed: a reader is refused only when the limit of readers
    /// really wait and no permit is free.
    async fn admit(&self, semaphore: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ReadError> {
        let try_acquire = || match Arc::clone(semaphore).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(TryAcquireError::NoPermits) => None,
            Err(TryAcquireError::Closed) => {
                unreachable!("the registry never closes read admission")
            }
        };
        if let Some(permit) = try_acquire() {
            return Ok(permit);
        }
        let reserved =
            self.read_queued
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |queued| {
                    (queued < READ_ADMISSION_QUEUE_LIMIT).then_some(queued + 1)
                });
        if reserved.is_err() {
            return try_acquire().ok_or(ReadError::QueueFull {
                limit: READ_ADMISSION_QUEUE_LIMIT,
            });
        }
        let _queued = QueuedRead(Arc::clone(&self.read_queued));
        if let Some(permit) = try_acquire() {
            return Ok(permit);
        }
        let _waiting = self.enter_waiting();
        Ok(Arc::clone(semaphore)
            .acquire_owned()
            .await
            .expect("the registry never closes read admission"))
    }

    /// Register the calling task as an in-flight acquirer; the returned guard decrements
    /// the waiter count (and pulses the notifier) when dropped — covering the acquired
    /// path, an early return, and cancellation.
    fn enter_waiting(&self) -> WaitingGuard {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        self.waiting_changed.notify_waiters();
        WaitingGuard {
            waiting: Arc::clone(&self.waiting),
            changed: Arc::clone(&self.waiting_changed),
        }
    }

    async fn acquire(
        &self,
        root: &WorkspaceFs,
        label: &Path,
        mode: WorkspaceLockMode,
    ) -> WorkspaceLockGuard {
        // Register as a waiter BEFORE blocking so `await_contention` can observe that this
        // task has reached the lock and is contending.
        let _waiting = self.enter_waiting();
        let global = Arc::clone(&self.global).read_owned().await;
        let entry = self.lock_for(root);
        let held = match mode {
            WorkspaceLockMode::Shared => HeldWorkspaceLock::Shared {
                _guard: Arc::clone(&entry.lock).read_owned().await,
            },
            WorkspaceLockMode::Exclusive => HeldWorkspaceLock::Exclusive {
                guard: Arc::clone(&entry.lock).write_owned().await,
            },
        };
        WorkspaceLockGuard {
            workspace: label.to_path_buf(),
            identity: root.identity(),
            acquisition_id: NEXT_ACQUISITION_ID.fetch_add(1, Ordering::Relaxed),
            workspace_root: root.clone(),
            registry_identity: Arc::clone(&self.identity),
            registry: self.clone(),
            entry,
            held,
            _global: global,
        }
    }

    /// Take an exclusive workspace lock; `dir` must admit as an existing non-symlink directory.
    pub async fn lock_exclusive(&self, dir: &Path) -> rmc_workspace_fs::Result<WorkspaceLockGuard> {
        let root = WorkspaceRoot::open(dir)?;
        Ok(self.lock_exclusive_root(&root.handle(), dir).await)
    }

    /// Take an exclusive lock for an already-admitted workspace authority.
    pub async fn lock_exclusive_root(
        &self,
        root: &WorkspaceFs,
        label: &Path,
    ) -> WorkspaceLockGuard {
        self.acquire(root, label, WorkspaceLockMode::Exclusive)
            .await
    }

    /// Take a read-side workspace lock; `dir` must admit as an existing non-symlink directory.
    pub async fn lock_shared(&self, dir: &Path) -> rmc_workspace_fs::Result<WorkspaceLockGuard> {
        let root = WorkspaceRoot::open(dir)?;
        Ok(self.lock_shared_root(&root.handle(), dir).await)
    }

    /// Take a read-side lock for an already-admitted workspace authority. Readers of one
    /// workspace overlap; a writer of that workspace excludes them.
    pub async fn lock_shared_root(&self, root: &WorkspaceFs, label: &Path) -> WorkspaceLockGuard {
        self.acquire(root, label, WorkspaceLockMode::Shared).await
    }

    /// Take the global operation lock: waits for every in-flight workspace operation and holds
    /// off every new one until the guard drops.
    pub async fn lock_all(&self) -> WorkspaceGlobalLockGuard {
        let _waiting = self.enter_waiting();
        WorkspaceGlobalLockGuard {
            _global: Arc::clone(&self.global).write_owned().await,
        }
    }

    /// Number of tasks currently blocked awaiting a lock or (for `run_read`) a read-admission permit.
    pub fn waiting_count(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Deterministic test/diagnostic barrier: resolve once at least `n` task(s) are
    /// contending for a lock (blocked inside a `lock_*` call). Unlike a
    /// fixed sleep, this proves a competing acquirer has actually reached the lock — not
    /// merely that it was spawned — so serialization tests are race-free without timing
    /// guesses. Resolves immediately when the count is already `>= n`.
    pub async fn await_contention(&self, n: usize) {
        loop {
            // Register for the next change BEFORE reading the count, so an increment racing
            // between the read and the await is not lost.
            let changed = self.waiting_changed.notified();
            if self.waiting.load(Ordering::SeqCst) >= n {
                return;
            }
            changed.await;
        }
    }
}

/// Held workspace operation lock (shared or exclusive) plus the global barrier for read.
pub struct WorkspaceLockGuard {
    workspace: PathBuf,
    identity: RootIdentity,
    acquisition_id: u64,
    workspace_root: WorkspaceFs,
    registry_identity: Arc<()>,
    registry: WorkspaceLockRegistry,
    entry: Arc<WorkspaceEntry>,
    held: HeldWorkspaceLock,
    _global: OwnedRwLockReadGuard<()>,
}

/// The held workspace side; each guard is kept for its drop.
enum HeldWorkspaceLock {
    Shared { _guard: OwnedRwLockReadGuard<()> },
    Exclusive { guard: OwnedRwLockWriteGuard<()> },
}

impl WorkspaceLockGuard {
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn identity(&self) -> RootIdentity {
        self.identity
    }

    /// Monotonically increasing identifier unique to this lock acquisition (preserved across
    /// atomic [`Self::downgrade`], distinct after any drop + re-acquire).
    pub fn acquisition_id(&self) -> u64 {
        self.acquisition_id
    }

    /// Whether this guard was acquired from `registry` or one of its clones.
    pub fn belongs_to(&self, registry: &WorkspaceLockRegistry) -> bool {
        Arc::ptr_eq(&self.registry_identity, &registry.identity)
    }

    /// The admitted workspace authority this guard was taken for.
    pub fn workspace_root(&self) -> &WorkspaceFs {
        &self.workspace_root
    }

    pub fn mode(&self) -> WorkspaceLockMode {
        match self.held {
            HeldWorkspaceLock::Shared { .. } => WorkspaceLockMode::Shared,
            HeldWorkspaceLock::Exclusive { .. } => WorkspaceLockMode::Exclusive,
        }
    }

    pub fn is_exclusive(&self) -> bool {
        self.mode() == WorkspaceLockMode::Exclusive
    }

    /// Fail closed unless this guard holds `workspace` exclusively.
    pub fn ensure_exclusive(&self, workspace: &WorkspaceFs) -> Result<(), WorkspaceLockError> {
        if workspace.identity() != self.identity {
            return Err(WorkspaceLockError::OtherWorkspace);
        }
        if !self.is_exclusive() {
            return Err(WorkspaceLockError::SharedGuard);
        }
        Ok(())
    }

    /// Keep the workspace for read: an exclusive guard becomes shared with no gap in which another
    /// writer could enter (tokio has no upgrade). A shared guard is returned unchanged.
    pub fn downgrade(self) -> Self {
        let Self {
            workspace,
            identity,
            acquisition_id,
            workspace_root,
            registry_identity,
            registry,
            entry,
            held,
            _global,
        } = self;
        let held = match held {
            HeldWorkspaceLock::Exclusive { guard } => HeldWorkspaceLock::Shared {
                _guard: guard.downgrade(),
            },
            shared => shared,
        };
        Self {
            workspace,
            identity,
            acquisition_id,
            workspace_root,
            registry_identity,
            registry,
            entry,
            held,
            _global,
        }
    }

    /// Run a whole locked sequence in one runtime-owned task that owns this guard, so a dropped
    /// request cannot release the lock before the sequence ends (P10 R4, as `act_edit` does).
    pub async fn run_owned<F, Fut>(self, sequence: F) -> Result<Fut::Output, JoinError>
    where
        F: FnOnce(Self) -> Fut,
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        tokio::spawn(sequence(self)).await
    }

    /// Run an async read with its synchronous sections off the async workers. The runtime-owned
    /// task holds the guard and a bounded admission permit until the read ends, even if its caller
    /// is dropped. Each blocking job polls once and returns on `Pending`; nested blocking jobs
    /// (embedding, scoring, DNS) can then use the same pool instead of waiting behind their callers.
    ///
    /// The future is pinned but may be polled on different blocking threads. It must be `Send` and
    /// must not use thread-local state across an await. Only one poll can be in flight at a time.
    pub async fn run_read<F, Fut>(self, sequence: F) -> Result<Fut::Output, ReadError>
    where
        F: FnOnce(Self) -> Fut + Send + 'static,
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        // Before the owner or the first poll exists, cancelling a waiter has no effects to finish.
        // A refusal drops the guard with the future, so nothing stays locked.
        let workspace_permit = WorkspacePermit {
            _permit: self.registry.admit(&self.entry.reads).await?,
            _entry: Arc::clone(&self.entry),
        };
        let permit = self.registry.admit(&self.registry.read_admission).await?;
        Ok(self
            .run_owned(move |guard| async move {
                poll_on_blocking(async move {
                    // Keep admission with the pinned future, even if shutdown drops the async owner
                    // during an in-flight blocking poll. The registry never closes the semaphore.
                    let _permits = (workspace_permit, permit);
                    sequence(guard).await
                })
                .await
            })
            .await??)
    }

    /// Run an async exclusive operation with its synchronous sections off the async workers.
    ///
    /// Unlike [`run_read`](Self::run_read), this requires an exclusive guard (refusing a shared
    /// guard fail-closed before spawning) and acquires **no** read-admission semaphores, so
    /// exclusive writers can never fail with [`ReadError::QueueFull`] or stall behind busy readers
    /// on other workspaces. The runtime-owned task retains ownership of this guard inside the
    /// pinned blocking future until `future` completes, even if the calling request future is
    /// dropped or aborted; callers cannot accidentally drop the guard before `future` runs.
    ///
    /// Each blocking poll returns on `Pending`, allowing nested blocking work (embeddings,
    /// Tantivy, graph IO) to share Tokio's blocking pool without deadlock.
    pub async fn run_exclusive_async<Fut>(
        self,
        future: Fut,
    ) -> Result<Fut::Output, ExclusiveRunError>
    where
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        if !self.is_exclusive() {
            return Err(ExclusiveRunError::SharedGuard);
        }
        Ok(self
            .run_owned(move |guard| async move {
                poll_on_blocking(async move {
                    let _guard = guard;
                    future.await
                })
                .await
            })
            .await??)
    }

    /// Run an async exclusive step on Tokio's blocking pool while the caller retains this
    /// exclusive guard (for multi-step sequences already running inside [`run_owned`](Self::run_owned)).
    ///
    /// Refuses a shared guard fail-closed before polling and acquires **no** read-admission
    /// semaphores. Because `&self` stays owned by the calling runtime-owned task, even a panic
    /// inside `future` cannot drop the workspace exclusive guard before the caller's post-step
    /// bookkeeping completes.
    pub async fn run_exclusive_blocking<Fut>(
        &self,
        future: Fut,
    ) -> Result<Fut::Output, ExclusiveRunError>
    where
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        if !self.is_exclusive() {
            return Err(ExclusiveRunError::SharedGuard);
        }
        Ok(poll_on_blocking(future).await?)
    }

    /// Run one synchronous section on a blocking thread and hand the guard back with its result.
    /// The thread owns the guard until `work` ends even when the caller is dropped. For a section
    /// containing async steps, use [`run_read`](Self::run_read), never nested `Handle::block_on`.
    pub async fn run_blocking<T, F>(self, work: F) -> Result<(Self, T), JoinError>
    where
        F: FnOnce(&Self) -> T + Send + 'static,
        T: Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            let output = work(&self);
            (self, output)
        })
        .await
    }
}

/// One stored wake permit is enough: only one poll runs, and a wake before the wait must trigger
/// the next poll. `notify_waiters` would lose that wake when no waiter has yet been registered.
struct ReadWake(Notify);

impl Wake for ReadWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

async fn poll_on_blocking<Fut>(future: Fut) -> Result<Fut::Output, JoinError>
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let mut future: Pin<Box<Fut>> = Box::pin(future);
    let wake = Arc::new(ReadWake(Notify::new()));
    loop {
        let poll_wake = Arc::clone(&wake);
        // Moving the box does not move the pinned future. On panic, this closure drops the future
        // and its guard before the join error reaches the owner. On runtime shutdown an in-flight
        // poll still owns both until it ends; there is no detached polling thread to leak or join.
        let (returned_future, result) = tokio::task::spawn_blocking(move || {
            let waker = Waker::from(poll_wake);
            let mut context = Context::from_waker(&waker);
            let result = future.as_mut().poll(&mut context);
            (future, result)
        })
        .await?;
        future = returned_future;
        match result {
            Poll::Ready(output) => return Ok(output),
            Poll::Pending => wake.0.notified().await,
        }
    }
}

/// Held global operation lock.
pub struct WorkspaceGlobalLockGuard {
    _global: OwnedRwLockWriteGuard<()>,
}

/// Decrements the registry's in-flight-acquirer count when an acquisition completes,
/// returns early, or is cancelled, pulsing the notifier so a waiter observes the change.
struct QueuedRead(Arc<AtomicUsize>);

impl Drop for QueuedRead {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct WaitingGuard {
    waiting: Arc<AtomicUsize>,
    changed: Arc<Notify>,
}

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
#[path = "../tests/workspace_locks_tests.rs"]
mod tests;
