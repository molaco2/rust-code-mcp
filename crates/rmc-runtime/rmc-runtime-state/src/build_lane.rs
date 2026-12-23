//! Dedicated reusable graph build worker lane and Linux glibc heap reclamation.
//!
//! Running sequential graph builds on arbitrary `tokio::task::spawn_blocking`
//! threads spreads gigabytes of short-lived AST and semantic-fact allocations
//! across distinct glibc per-thread arenas that stay pinned in `RssAnon`.
//! Routing graph builds onto one reusable OS worker thread, capping glibc
//! arenas at startup (`M_ARENA_MAX`), and trimming arenas (`malloc_trim(0)`)
//! immediately after each build drops its temporary state keeps idle RSS flat.

use std::any::Any;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

/// Bounded capacity of pending jobs waiting on the dedicated graph build lane.
///
/// Overload policy: async callers ([`BuildLane::run`]) apply backpressure by
/// awaiting queue capacity; detached callers ([`BuildLane::enqueue_detached`])
/// fail fast with [`BuildLaneError::QueueFull`].
pub const BUILD_LANE_QUEUE_CAPACITY: usize = 64;

/// Default process-wide glibc malloc arena cap applied at single-threaded
/// startup unless the operator explicitly exports a non-empty `MALLOC_ARENA_MAX`.
pub const DEFAULT_GLIBC_ARENA_MAX: i32 = 4;

/// Virtual stack size (8 MiB, demand-paged) for the dedicated graph build lane.
const BUILD_LANE_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Standard glibc environment override for the maximum arena count.
const GLIBC_ARENA_MAX_ENV: &str = "MALLOC_ARENA_MAX";

/// Opaque handle identifying a pending job on [`BuildLane`], allowing immediate
/// eviction via [`BuildLane::cancel_queued`] before the worker begins running it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BuildLaneJobId(u64);

/// Failures submitting or executing work on [`BuildLane`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildLaneError {
    /// Spawning the dedicated build worker OS thread failed.
    SpawnFailed(String),
    /// The bounded build lane queue is full ([`BUILD_LANE_QUEUE_CAPACITY`]).
    QueueFull,
    /// The build lane worker shut down before completing the job.
    Closed,
    /// The build closure panicked; the worker isolated it and stays alive.
    Panicked(String),
}

impl fmt::Display for BuildLaneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(err) => write!(f, "failed to spawn graph build worker: {err}"),
            Self::QueueFull => write!(
                f,
                "graph build lane queue is full (capacity {BUILD_LANE_QUEUE_CAPACITY})"
            ),
            Self::Closed => f.write_str("graph build lane worker closed before finishing job"),
            Self::Panicked(message) => write!(f, "graph build worker job panicked: {message}"),
        }
    }
}

impl std::error::Error for BuildLaneError {}

struct QueuedJob {
    id: BuildLaneJobId,
    /// Released as soon as the job leaves the queue (popped, evicted, or closed).
    permit: OwnedSemaphorePermit,
    run: Box<dyn FnOnce() + Send + 'static>,
}

#[derive(Default)]
struct QueueState {
    closed: bool,
    next_id: u64,
    queue: VecDeque<QueuedJob>,
}

struct QueueCore {
    capacity: Arc<Semaphore>,
    state: Mutex<QueueState>,
    wake: Condvar,
}

impl QueueCore {
    fn new() -> Self {
        Self {
            capacity: Arc::new(Semaphore::new(BUILD_LANE_QUEUE_CAPACITY)),
            state: Mutex::new(QueueState::default()),
            wake: Condvar::new(),
        }
    }

    fn close_and_drain(&self) -> Vec<QueuedJob> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        self.capacity.close();
        let pending = state.queue.drain(..).collect();
        self.wake.notify_all();
        pending
    }
}

/// Owns the queue core and optional worker `JoinHandle`.
///
/// The worker thread holds only `Arc<QueueCore>` (never `Arc<BuildLaneInner>`),
/// so dropping the final [`BuildLane`] handle always triggers [`Drop`].
struct BuildLaneInner {
    core: Arc<QueueCore>,
    /// Lock ordering across the module is strictly `worker` -> `core.state`.
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl BuildLaneInner {
    fn new() -> Self {
        Self {
            core: Arc::new(QueueCore::new()),
            worker: Mutex::new(None),
        }
    }

    fn push_job(
        &self,
        permit: OwnedSemaphorePermit,
        run: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<BuildLaneJobId, BuildLaneError> {
        let mut worker_slot = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = self
            .core
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            // Release both locks before dropping caller-owned closures/leases.
            drop(state);
            drop(worker_slot);
            drop(permit);
            drop(run);
            return Err(BuildLaneError::Closed);
        }
        if worker_slot.is_none() {
            let core = Arc::clone(&self.core);
            match std::thread::Builder::new()
                .name("rmc-graph-build-lane".to_string())
                .stack_size(BUILD_LANE_STACK_BYTES)
                .spawn(move || worker_loop(core))
            {
                Ok(handle) => *worker_slot = Some(handle),
                Err(error) => {
                    drop(state);
                    drop(worker_slot);
                    drop(permit);
                    drop(run);
                    return Err(BuildLaneError::SpawnFailed(error.to_string()));
                }
            }
        }
        state.next_id = state.next_id.wrapping_add(1);
        let id = BuildLaneJobId(state.next_id);
        state.queue.push_back(QueuedJob { id, permit, run });
        self.core.wake.notify_one();
        Ok(id)
    }
}

impl Drop for BuildLaneInner {
    fn drop(&mut self) {
        let pending = self.core.close_and_drain();
        // Drop pending closures/leases strictly outside the queue mutex.
        drop(pending);
        let handle = self
            .worker
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        join_on_drop(handle);
    }
}

fn join_on_drop(thread: Option<JoinHandle<()>>) {
    // Never synchronously join on a Tokio async runtime thread (would stall the
    // executor) or on the lane thread itself (self-join deadlock). The lane is
    // already closed and woken, so a detached handle still exits promptly.
    if let Some(handle) = thread
        && handle.thread().id() != std::thread::current().id()
        && tokio::runtime::Handle::try_current().is_err()
    {
        let _ = handle.join();
    }
}

fn worker_loop(core: Arc<QueueCore>) {
    loop {
        let job = {
            let mut state = core.state.lock().unwrap_or_else(PoisonError::into_inner);
            while state.queue.is_empty() && !state.closed {
                state = core
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.closed {
                return;
            }
            state.queue.pop_front()
        };
        let Some(QueuedJob { permit, run, .. }) = job else {
            continue;
        };
        drop(permit);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Reusable single-lane OS worker for heavy graph snapshot builds.
///
/// The worker thread spawns lazily on first submission, reuses one OS thread
/// across sequential builds to prevent glibc per-thread arena sprawl, supports
/// immediate pre-start eviction of queued jobs, isolates panics, and shuts down
/// asynchronously via [`BuildLane::shutdown`].
#[derive(Clone)]
pub struct BuildLane {
    inner: Arc<BuildLaneInner>,
}

impl Default for BuildLane {
    fn default() -> Self {
        Self::new()
    }
}

impl BuildLane {
    /// Construct a lazy build lane (spawns no thread until the first job).
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BuildLaneInner::new()),
        }
    }

    /// Run `work` on the dedicated reusable build lane and reclaim glibc heap
    /// arenas once immediately after `work` and its temporaries drop.
    pub async fn run<F, R>(&self, work: F) -> Result<R, BuildLaneError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let permit = self
            .inner
            .core
            .capacity
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BuildLaneError::Closed)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let run = Box::new(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .map_err(|payload| BuildLaneError::Panicked(panic_message(payload.as_ref())));
            // All temporary allocations owned by `work` have dropped before
            // trimming, so callers observe reclaimed RSS upon wakeup.
            let _ = reclaim_allocator_memory();
            let _ = reply_tx.send(outcome);
        });
        let _id = self.inner.push_job(permit, run)?;
        reply_rx.await.map_err(|_| BuildLaneError::Closed)?
    }

    /// Enqueue a detached background build onto the dedicated reusable lane
    /// without blocking an async caller.
    ///
    /// Detached callers own their own single post-work reclamation point (for
    /// example in `FinishGuard::drop` after the build executed on the worker)
    /// so background builds never double-trim or trim on async threads.
    pub fn enqueue_detached<F>(&self, work: F) -> Result<BuildLaneJobId, BuildLaneError>
    where
        F: FnOnce() + Send + 'static,
    {
        let permit = match self.inner.core.capacity.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::NoPermits) => return Err(BuildLaneError::QueueFull),
            Err(TryAcquireError::Closed) => return Err(BuildLaneError::Closed),
        };
        let run = Box::new(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        });
        self.inner.push_job(permit, run)
    }

    /// Immediately evict a pending queued job if it has not yet started on the
    /// worker thread, dropping its closure and freeing its queue slot outside
    /// the queue mutex. Returns `true` if the job was evicted before starting.
    pub fn cancel_queued(&self, id: BuildLaneJobId) -> bool {
        let removed = {
            let mut state = self
                .inner
                .core
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state
                .queue
                .iter()
                .position(|job| job.id == id)
                .and_then(|index| state.queue.remove(index))
        };
        let evicted = removed.is_some();
        drop(removed);
        evicted
    }

    /// Close the lane, evict all not-yet-started queued jobs (outside the
    /// mutex), wake the worker thread, and join it asynchronously off the Tokio
    /// runtime threads.
    pub async fn shutdown(&self) {
        let (pending, handle) = {
            let mut worker_slot = self
                .inner
                .worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let pending = self.inner.core.close_and_drain();
            (pending, worker_slot.take())
        };
        drop(pending);
        if let Some(handle) = handle
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
    }
}

/// Pure policy deciding whether to apply the default glibc arena cap.
/// Respects any non-empty `MALLOC_ARENA_MAX` environment override.
pub(crate) fn should_apply_arena_cap(env_override: Option<&OsStr>) -> bool {
    env_override.is_none_or(|value| value.is_empty())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc_allocator {
    use std::ffi::c_int;
    use std::sync::OnceLock;

    use super::{DEFAULT_GLIBC_ARENA_MAX, GLIBC_ARENA_MAX_ENV, should_apply_arena_cap};

    /// Standard glibc `<malloc.h>` parameter constant for `mallopt`: maximum
    /// number of malloc arenas (`M_ARENA_MAX = -8` on Linux glibc ABI).
    const M_ARENA_MAX: c_int = -8;

    // Safe Rust cannot invoke glibc's `malloc_trim` or `mallopt` allocator
    // controls directly; isolate both C ABI declarations here.
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> c_int;
        fn mallopt(param: c_int, value: c_int) -> c_int;
    }

    pub(super) fn reclaim() -> bool {
        // SAFETY: `malloc_trim(0)` is a standard Linux GNU libc symbol in the
        // linked `libc.so.6`. It accepts a scalar `size_t` padding value (0),
        // takes no pointers or ownership, and is documented MT-Safe by glibc
        // `malloc_trim(3)` (locking each arena internally while releasing free
        // pages back to the OS).
        let trimmed = unsafe { malloc_trim(0) };
        trimmed != 0
    }

    #[deny(unsafe_op_in_unsafe_fn)]
    pub(super) unsafe fn tune_startup() -> bool {
        static TUNED: OnceLock<bool> = OnceLock::new();
        *TUNED.get_or_init(|| {
            if !should_apply_arena_cap(std::env::var_os(GLIBC_ARENA_MAX_ENV).as_deref()) {
                return false;
            }
            // SAFETY: Caller upholds the `# Safety` contract of
            // `tune_process_allocator` by calling once during single-threaded
            // process startup before spawning threads, satisfying glibc
            // `mallopt(3)`'s non-MT-Safe global parameter update requirement.
            // `M_ARENA_MAX` (`-8`) and `DEFAULT_GLIBC_ARENA_MAX` (`4`) are
            // valid scalar `c_int` arguments with no pointer operands.
            let applied = unsafe { mallopt(M_ARENA_MAX, DEFAULT_GLIBC_ARENA_MAX as c_int) };
            applied != 0
        })
    }
}

/// Ask the platform allocator to return freed heap pages across all arenas back
/// to the OS.
///
/// Calls Linux glibc `malloc_trim(0)` when compiled for `linux`/`gnu`; returns
/// `false` as a clean no-op on other targets. Safe to invoke from any thread.
pub fn reclaim_allocator_memory() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        glibc_allocator::reclaim()
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

/// Cap process-wide Linux glibc malloc arenas ([`DEFAULT_GLIBC_ARENA_MAX`])
/// unless a non-empty `MALLOC_ARENA_MAX` is already set in the environment.
///
/// Returns `true` when glibc accepted the arena cap, or `false` when skipped
/// (explicit env override or non-glibc target).
///
/// # Safety
///
/// Linux glibc `mallopt(3)` mutates global allocator parameters without locking
/// against concurrent arena creation. Callers MUST invoke this only once during
/// single-threaded process startup, before spawning any worker threads or
/// starting an async runtime.
#[deny(unsafe_op_in_unsafe_fn)]
pub unsafe fn tune_process_allocator() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: Forwarded directly from this function's `# Safety` contract
        // requiring single-threaded startup invocation before thread creation.
        unsafe { glibc_allocator::tune_startup() }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

#[cfg(test)]
#[path = "../tests/build_lane-tests.rs"]
mod tests;
