use super::*;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;

impl WorkspaceLockRegistry {
    fn lock_map_len(&self) -> usize {
        self.locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Hang bound only; every ordering below is proved with `await_contention`, never a sleep.
const HANG: Duration = Duration::from_secs(30);

fn workspace(temp_dir: &TempDir, name: &str) -> (PathBuf, WorkspaceFs) {
    let path = temp_dir.path().join(name);
    std::fs::create_dir(&path).unwrap();
    let root = WorkspaceRoot::open(&path).unwrap().handle();
    (path, root)
}

async fn finish<T>(task: tokio::task::JoinHandle<T>) -> T {
    timeout(HANG, task)
        .await
        .expect("task must finish")
        .expect("task joins")
}

#[tokio::test]
async fn workspace_lock_blocks_same_workspace() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();

    let guard = registry.lock_exclusive(&workspace).await.unwrap();
    let waiter_registry = registry.clone();
    let waiter_workspace = workspace.clone();
    let waiter = tokio::spawn(async move {
        let _guard = waiter_registry
            .lock_exclusive(&waiter_workspace)
            .await
            .unwrap();
    });

    // Deterministic: wait until the spawned task is provably contending on the lock,
    // then assert it cannot proceed while we hold it (no timing sleep).
    registry.await_contention(1).await;
    assert!(!waiter.is_finished());

    drop(guard);
    waiter.await.unwrap();
}

/// T17 / PR-49: exclusive lock barrier repeated ≥20 times without wedge
/// or lost contender (registry-level complement to sole-lock act stress).
#[tokio::test]
async fn exclusive_lock_serializes_across_twenty_barrier_trials() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();

    for trial in 0..20 {
        let guard = registry.lock_exclusive(&workspace).await.unwrap();
        let waiter_registry = registry.clone();
        let waiter_workspace = workspace.clone();
        let waiter = tokio::spawn(async move {
            let _guard = waiter_registry
                .lock_exclusive(&waiter_workspace)
                .await
                .unwrap();
        });
        registry.await_contention(1).await;
        assert!(
            !waiter.is_finished(),
            "trial {trial}: contender must wait while exclusive held"
        );
        drop(guard);
        waiter
            .await
            .unwrap_or_else(|e| panic!("trial {trial}: waiter join failed: {e}"));
        assert_eq!(
            registry.waiting_count(),
            0,
            "trial {trial}: waiting count must drain after release"
        );
    }
}

#[tokio::test]
async fn global_lock_blocks_workspace_lock() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();

    let guard = registry.lock_all().await;
    let waiter_registry = registry.clone();
    let waiter_workspace = workspace.clone();
    let waiter = tokio::spawn(async move {
        let _guard = waiter_registry
            .lock_exclusive(&waiter_workspace)
            .await
            .unwrap();
    });

    registry.await_contention(1).await;
    assert!(!waiter.is_finished());

    drop(guard);
    waiter.await.unwrap();
}

#[tokio::test]
async fn workspace_aliases_share_session_and_lock_root_identity() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();

    let plain = WorkspaceRoot::open(&workspace).unwrap().handle();
    let alias = WorkspaceRoot::open(&workspace.join(".")).unwrap().handle();
    assert_eq!(plain.identity(), alias.identity());

    let sessions = crate::EditSessionRegistry::new();
    sessions.mark_pending(&workspace.join("."));
    assert!(sessions.has_pending_edits(&workspace));

    let guard = registry.lock_exclusive_root(&plain, &workspace).await;
    assert_eq!(guard.identity(), plain.identity());
    let waiter_registry = registry.clone();
    let waiter_workspace = workspace.clone();
    let waiter = tokio::spawn(async move {
        let guard = waiter_registry
            .lock_exclusive_root(&alias, &waiter_workspace.join("."))
            .await;
        guard.identity()
    });

    registry.await_contention(1).await;
    assert!(!waiter.is_finished());

    drop(guard);
    assert_eq!(waiter.await.unwrap(), plain.identity());
}

/// P10 10.06: readers of one workspace overlap. Every reader holds its guard until all readers
/// reach the barrier, which only happens when all guards are held at the same time.
#[tokio::test]
async fn readers_of_one_workspace_overlap() {
    let temp_dir = TempDir::new().unwrap();
    let (path, root) = workspace(&temp_dir, "workspace");
    for readers in [2, 4, 8, 12] {
        let registry = WorkspaceLockRegistry::new();
        let barrier = Arc::new(tokio::sync::Barrier::new(readers));
        let tasks = (0..readers)
            .map(|_| {
                let (registry, root, path, barrier) = (
                    registry.clone(),
                    root.clone(),
                    path.clone(),
                    Arc::clone(&barrier),
                );
                tokio::spawn(async move {
                    let guard = registry.lock_shared_root(&root, &path).await;
                    assert_eq!(guard.mode(), WorkspaceLockMode::Shared);
                    barrier.wait().await;
                    drop(guard);
                })
            })
            .collect::<Vec<_>>();
        for task in tasks {
            finish(task).await;
        }
        assert_eq!(registry.waiting_count(), 0, "{readers} readers");
    }
}

/// A same-workspace writer excludes readers, and readers exclude a writer.
#[tokio::test]
async fn same_workspace_writer_and_readers_exclude_each_other() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path, root) = workspace(&temp_dir, "workspace");

    let writer = registry.lock_exclusive_root(&root, &path).await;
    assert!(writer.is_exclusive());
    let (reader_registry, reader_root, reader_path) =
        (registry.clone(), root.clone(), path.clone());
    let reader = tokio::spawn(async move {
        reader_registry
            .lock_shared_root(&reader_root, &reader_path)
            .await
            .mode()
    });
    registry.await_contention(1).await;
    assert!(
        !reader.is_finished(),
        "a reader entered while the writer held the workspace"
    );
    drop(writer);
    assert_eq!(finish(reader).await, WorkspaceLockMode::Shared);

    let first = registry.lock_shared_root(&root, &path).await;
    let second = registry.lock_shared_root(&root, &path).await;
    let (writer_registry, writer_root, writer_path) =
        (registry.clone(), root.clone(), path.clone());
    let writer = tokio::spawn(async move {
        writer_registry
            .lock_exclusive_root(&writer_root, &writer_path)
            .await
            .mode()
    });
    registry.await_contention(1).await;
    assert!(
        !writer.is_finished(),
        "a writer entered while readers held the workspace"
    );
    drop(first);
    registry.await_contention(1).await;
    assert!(
        !writer.is_finished(),
        "a writer entered while one reader still held the workspace"
    );
    drop(second);
    assert_eq!(finish(writer).await, WorkspaceLockMode::Exclusive);
    assert_eq!(registry.waiting_count(), 0);
}

/// Operations on different workspaces progress while one workspace is held exclusively.
#[tokio::test]
async fn different_workspaces_progress_independently() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path_a, root_a) = workspace(&temp_dir, "a");
    let (path_b, root_b) = workspace(&temp_dir, "b");

    let _writer_a = registry.lock_exclusive_root(&root_a, &path_a).await;
    let reader_b = timeout(HANG, registry.lock_shared_root(&root_b, &path_b))
        .await
        .expect("reader on b");
    drop(reader_b);
    let writer_b = timeout(HANG, registry.lock_exclusive_root(&root_b, &path_b))
        .await
        .expect("writer on b");
    assert!(writer_b.is_exclusive());
    assert_ne!(writer_b.identity(), root_a.identity());
    assert_eq!(registry.waiting_count(), 0);
}

/// `lock_all` waits for an in-flight reader, then excludes readers and writers of every
/// workspace until it is released.
#[tokio::test]
async fn lock_all_waits_for_in_flight_readers_and_excludes_all() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path_a, root_a) = workspace(&temp_dir, "a");
    let (path_b, root_b) = workspace(&temp_dir, "b");

    let reader_a = registry.lock_shared_root(&root_a, &path_a).await;
    let all_registry = registry.clone();
    let all = tokio::spawn(async move { all_registry.lock_all().await });
    registry.await_contention(1).await;
    assert!(
        !all.is_finished(),
        "lock_all entered while a reader was in flight"
    );

    let (reader_registry, reader_root, reader_path) =
        (registry.clone(), root_b.clone(), path_b.clone());
    let reader_b = tokio::spawn(async move {
        reader_registry
            .lock_shared_root(&reader_root, &reader_path)
            .await
            .mode()
    });
    let (writer_registry, writer_root, writer_path) =
        (registry.clone(), root_a.clone(), path_a.clone());
    let writer_a = tokio::spawn(async move {
        writer_registry
            .lock_exclusive_root(&writer_root, &writer_path)
            .await
            .mode()
    });
    registry.await_contention(3).await;
    assert!(
        !reader_b.is_finished() && !writer_a.is_finished(),
        "new work entered while lock_all was queued"
    );

    drop(reader_a);
    let all = finish(all).await;
    registry.await_contention(2).await;
    assert!(
        !reader_b.is_finished() && !writer_a.is_finished(),
        "new work entered while lock_all was held"
    );
    drop(all);
    assert_eq!(finish(reader_b).await, WorkspaceLockMode::Shared);
    assert_eq!(finish(writer_a).await, WorkspaceLockMode::Exclusive);
    assert_eq!(registry.waiting_count(), 0);
}

/// tokio's lock is fair: a queued writer blocks a later reader; aborting the writer lets that
/// reader in while the first reader still holds the workspace.
#[tokio::test]
async fn queued_writer_blocks_later_reader_and_aborted_writer_lets_it_in() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path, root) = workspace(&temp_dir, "workspace");

    let first_reader = registry.lock_shared_root(&root, &path).await;
    let (writer_registry, writer_root, writer_path) =
        (registry.clone(), root.clone(), path.clone());
    let writer = tokio::spawn(async move {
        writer_registry
            .lock_exclusive_root(&writer_root, &writer_path)
            .await
            .mode()
    });
    registry.await_contention(1).await;
    let (reader_registry, reader_root, reader_path) =
        (registry.clone(), root.clone(), path.clone());
    let later_reader = tokio::spawn(async move {
        reader_registry
            .lock_shared_root(&reader_root, &reader_path)
            .await
            .mode()
    });
    registry.await_contention(2).await;
    assert!(
        !writer.is_finished(),
        "the writer entered while a reader held the workspace"
    );
    assert!(
        !later_reader.is_finished(),
        "a later reader overtook the queued writer"
    );

    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    assert_eq!(finish(later_reader).await, WorkspaceLockMode::Shared);
    assert_eq!(registry.waiting_count(), 0);
    drop(first_reader);
}

/// Aborted waiters of every kind leave the acquisition path: `waiting_count` drains to zero and
/// the lock is free afterwards.
#[tokio::test]
async fn aborted_waiters_drain_waiting_count() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path, root) = workspace(&temp_dir, "workspace");

    let writer = registry.lock_exclusive_root(&root, &path).await;
    let mut waiters = Vec::new();
    for index in 0..4 {
        let (registry, root, path) = (registry.clone(), root.clone(), path.clone());
        waiters.push(tokio::spawn(async move {
            if index % 2 == 0 {
                drop(registry.lock_shared_root(&root, &path).await);
            } else {
                drop(registry.lock_exclusive_root(&root, &path).await);
            }
        }));
    }
    let all_registry = registry.clone();
    waiters.push(tokio::spawn(
        async move { drop(all_registry.lock_all().await) },
    ));
    registry.await_contention(5).await;
    for waiter in &waiters {
        waiter.abort();
    }
    for waiter in waiters {
        assert!(waiter.await.unwrap_err().is_cancelled());
    }
    assert_eq!(registry.waiting_count(), 0);
    drop(writer);
    let again = timeout(HANG, registry.lock_exclusive_root(&root, &path))
        .await
        .expect("lock is free");
    drop(again);
    drop(
        timeout(HANG, registry.lock_all())
            .await
            .expect("barrier is free"),
    );
}

/// The workspace map holds weak entries and prunes dead ones on insert, so it stays bounded by
/// the live locks.
#[tokio::test]
async fn lock_map_prunes_dead_entries() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (held_path, held_root) = workspace(&temp_dir, "held");
    let held = registry.lock_shared_root(&held_root, &held_path).await;
    for index in 0..20 {
        let (path, root) = workspace(&temp_dir, &format!("w{index}"));
        let guard = registry.lock_exclusive_root(&root, &path).await;
        assert_eq!(
            registry.lock_map_len(),
            2,
            "iteration {index}: the held lock and this one"
        );
        drop(guard);
    }
    let same = registry.lock_shared_root(&held_root, &held_path).await;
    assert_eq!(
        registry.lock_map_len(),
        2,
        "a live entry is reused, the dead one stays until the next insert"
    );
    drop((held, same));
    let (path, root) = workspace(&temp_dir, "last");
    let _last = registry.lock_shared_root(&root, &path).await;
    assert_eq!(registry.lock_map_len(), 1);
}

#[tokio::test]
async fn directory_wrappers_return_err_for_an_inadmissible_directory() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let missing = temp_dir.path().join("missing");
    let file = temp_dir.path().join("file");
    std::fs::write(&file, b"not a directory").unwrap();
    for dir in [&missing, &file] {
        assert!(
            registry.lock_shared(dir).await.is_err(),
            "{}",
            dir.display()
        );
        assert!(
            registry.lock_exclusive(dir).await.is_err(),
            "{}",
            dir.display()
        );
    }
    assert_eq!(registry.waiting_count(), 0);
    assert_eq!(registry.lock_map_len(), 0);
}

/// `ensure_exclusive` fails closed on a shared guard and on another workspace; a downgraded
/// guard admits readers and still excludes writers.
#[tokio::test]
async fn exclusive_check_and_downgrade() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path, root) = workspace(&temp_dir, "workspace");
    let (_, other) = workspace(&temp_dir, "other");

    let shared = registry.lock_shared_root(&root, &path).await;
    assert_eq!(
        shared.ensure_exclusive(&root),
        Err(WorkspaceLockError::SharedGuard)
    );
    drop(shared);
    let exclusive = registry.lock_exclusive_root(&root, &path).await;
    assert_eq!(exclusive.ensure_exclusive(&root), Ok(()));
    assert_eq!(
        exclusive.ensure_exclusive(&other),
        Err(WorkspaceLockError::OtherWorkspace)
    );

    let downgraded = exclusive.downgrade();
    assert_eq!(downgraded.mode(), WorkspaceLockMode::Shared);
    assert_eq!(
        downgraded.ensure_exclusive(&root),
        Err(WorkspaceLockError::SharedGuard)
    );
    let reader = timeout(HANG, registry.lock_shared_root(&root, &path))
        .await
        .expect("a reader enters a downgraded lock");
    let (writer_registry, writer_root, writer_path) =
        (registry.clone(), root.clone(), path.clone());
    let writer = tokio::spawn(async move {
        writer_registry
            .lock_exclusive_root(&writer_root, &writer_path)
            .await
            .mode()
    });
    registry.await_contention(1).await;
    assert!(!writer.is_finished(), "a writer entered a downgraded lock");
    drop((reader, downgraded));
    assert_eq!(finish(writer).await, WorkspaceLockMode::Exclusive);
}

/// `run_owned` and `run_blocking` keep the guard until their work ends, even when the caller
/// is dropped; `run_blocking` hands the guard back.
#[tokio::test]
async fn owned_and_blocking_runs_keep_the_guard_after_the_caller_is_dropped() {
    let registry = WorkspaceLockRegistry::new();
    let temp_dir = TempDir::new().unwrap();
    let (path, root) = workspace(&temp_dir, "workspace");

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (request_registry, request_root, request_path) =
        (registry.clone(), root.clone(), path.clone());
    let request = tokio::spawn(async move {
        let guard = request_registry
            .lock_exclusive_root(&request_root, &request_path)
            .await;
        guard
            .run_owned(move |guard| async move {
                entered_tx.send(()).unwrap();
                release_rx.await.unwrap();
                guard.is_exclusive()
            })
            .await
    });
    entered_rx.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let (contender_registry, contender_root, contender_path) =
        (registry.clone(), root.clone(), path.clone());
    let contender = tokio::spawn(async move {
        contender_registry
            .lock_exclusive_root(&contender_root, &contender_path)
            .await
            .mode()
    });
    registry.await_contention(1).await;
    assert!(
        !contender.is_finished(),
        "a dropped request released the owned sequence's lock"
    );
    release_tx.send(()).unwrap();
    assert_eq!(finish(contender).await, WorkspaceLockMode::Exclusive);

    let guard = registry.lock_shared_root(&root, &path).await;
    let (guard, mode) = guard.run_blocking(|guard| guard.mode()).await.unwrap();
    assert_eq!(
        (mode, guard.identity()),
        (WorkspaceLockMode::Shared, root.identity())
    );
}

fn small_runtime(blocking_threads: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(blocking_threads)
        .enable_all()
        .build()
        .unwrap()
}

/// Four concurrent reads must make progress even with only one blocking worker. Each read
/// waits for all the others, then awaits nested blocking work (the embedding/scoring/DNS shape).
#[test]
fn async_reads_release_a_single_blocking_worker_for_nested_work() {
    const READERS: usize = 4;
    let runtime = small_runtime(1);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let barrier = Arc::new(tokio::sync::Barrier::new(READERS + 1));
        let mut reads = Vec::new();
        for index in 0..READERS {
            let guard = registry.lock_shared_root(&root, &path).await;
            let barrier = Arc::clone(&barrier);
            reads.push(tokio::spawn(async move {
                guard
                    .run_read(move |guard| async move {
                        barrier.wait().await;
                        let answer = tokio::task::spawn_blocking(move || index + 1)
                            .await
                            .unwrap();
                        assert_eq!(guard.mode(), WorkspaceLockMode::Shared);
                        answer
                    })
                    .await
                    .unwrap()
            }));
        }
        timeout(HANG, barrier.wait())
            .await
            .expect("all reads release the only worker");
        let mut total = 0;
        for read in reads {
            total += finish(read).await;
        }
        assert_eq!(total, READERS * (READERS + 1) / 2);
        drop(
            timeout(HANG, registry.lock_exclusive_root(&root, &path))
                .await
                .expect("reads released their guards"),
        );
    });
}

/// Waking inside poll, before the async owner starts waiting, cannot be lost. Repeated wakes
/// also cannot start a second concurrent poll of the pinned future.
#[test]
fn read_driver_keeps_early_wakes_and_never_overlaps_polls() {
    let runtime = small_runtime(2);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_shared_root(&root, &path).await;
        let active = Arc::new(AtomicUsize::new(0));
        let result = timeout(
            HANG,
            guard.run_read(move |guard| async move {
                let mut polls = 0;
                std::future::poll_fn(move |context| {
                    assert_eq!(
                        active.fetch_add(1, Ordering::SeqCst),
                        0,
                        "overlapping polls"
                    );
                    polls += 1;
                    let result = if polls == 64 {
                        Poll::Ready(guard.identity())
                    } else {
                        for _ in 0..8 {
                            context.waker().wake_by_ref();
                        }
                        Poll::Pending
                    };
                    assert_eq!(active.fetch_sub(1, Ordering::SeqCst), 1);
                    result
                })
                .await
            }),
        )
        .await
        .expect("early wakes are retained")
        .unwrap();
        assert_eq!(result, root.identity());
    });
}

/// Force the second poll onto another worker: reserve one worker, then occupy the first poll's
/// worker with a queued job before releasing the reserved worker. No timing or TLS assumption.
#[test]
fn read_driver_can_move_polls_between_blocking_threads() {
    let runtime = small_runtime(2);
    runtime.block_on(async {
        let (reserved_tx, reserved_rx) = tokio::sync::oneshot::channel();
        let (release_reserved, reserved_release) = std::sync::mpsc::channel();
        let reserved = tokio::task::spawn_blocking(move || {
            reserved_tx.send(std::thread::current().id()).unwrap();
            reserved_release.recv_timeout(HANG).unwrap();
        });
        let reserved_thread = timeout(HANG, reserved_rx).await.unwrap().unwrap();
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_shared_root(&root, &path).await;
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (occupied_tx, occupied_rx) = tokio::sync::oneshot::channel();
        let (release_occupied, occupied_release) = std::sync::mpsc::channel();
        let request = tokio::spawn(async move {
            guard
                .run_read(move |guard| async move {
                    let mut first = Some((first_tx, occupied_tx, occupied_release));
                    std::future::poll_fn(move |context| {
                        if let Some((first_tx, occupied_tx, occupied_release)) = first.take() {
                            let first_thread = std::thread::current().id();
                            let occupied = tokio::task::spawn_blocking(move || {
                                occupied_tx.send(std::thread::current().id()).unwrap();
                                occupied_release.recv_timeout(HANG).unwrap();
                            });
                            first_tx
                                .send((first_thread, context.waker().clone(), occupied))
                                .unwrap();
                            Poll::Pending
                        } else {
                            assert_eq!(guard.mode(), WorkspaceLockMode::Shared);
                            Poll::Ready(std::thread::current().id())
                        }
                    })
                    .await
                })
                .await
                .unwrap()
        });
        let (first_thread, wake, occupied) = timeout(HANG, first_rx).await.unwrap().unwrap();
        assert_ne!(first_thread, reserved_thread);
        assert_eq!(
            timeout(HANG, occupied_rx).await.unwrap().unwrap(),
            first_thread
        );
        release_reserved.send(()).unwrap();
        finish(reserved).await;
        wake.wake();
        assert_eq!(finish(request).await, reserved_thread);
        release_occupied.send(()).unwrap();
        finish(occupied).await;
    });
}

/// Dropping a request during nested work cannot unlock before the resumed read has finished its
/// write/render section. A writer proves the continuation completed before it can enter.
#[test]
fn cancelled_async_read_keeps_its_guard_through_nested_work() {
    let runtime = small_runtime(1);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_shared_root(&root, &path).await;
        let finished = Arc::new(AtomicUsize::new(0));
        let finished_read = Arc::clone(&finished);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let request = tokio::spawn(async move {
            guard
                .run_read(move |guard| async move {
                    tokio::task::spawn_blocking(move || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(HANG).unwrap();
                    })
                    .await
                    .unwrap();
                    finished_read.store(1, Ordering::SeqCst);
                    assert_eq!(guard.mode(), WorkspaceLockMode::Shared);
                })
                .await
        });
        timeout(HANG, entered_rx).await.unwrap().unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let (writer_registry, writer_root, writer_path) =
            (registry.clone(), root.clone(), path.clone());
        let writer = tokio::spawn(async move {
            let _guard = writer_registry
                .lock_exclusive_root(&writer_root, &writer_path)
                .await;
            assert_eq!(
                finished.load(Ordering::SeqCst),
                1,
                "writer entered before the continuation finished"
            );
        });
        timeout(HANG, registry.await_contention(1)).await.unwrap();
        assert!(!writer.is_finished());
        release_tx.send(()).unwrap();
        finish(writer).await;
    });
}

/// An admission waiter has not started work. Dropping it releases its guard and cannot leave a
/// detached owner behind to run later when capacity returns.
#[test]
fn cancelled_read_admission_waiter_never_starts_work() {
    let runtime = small_runtime(1);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let reserved = Arc::clone(&registry.read_admission)
            .acquire_many_owned(READ_ADMISSION_LIMIT as u32)
            .await
            .unwrap();
        let guard = registry.lock_shared_root(&root, &path).await;
        let started = Arc::new(AtomicUsize::new(0));
        let started_read = Arc::clone(&started);
        let mut request = Box::pin(guard.run_read(move |guard| async move {
            started_read.fetch_add(1, Ordering::SeqCst);
            guard.mode()
        }));
        std::future::poll_fn(|context| {
            assert!(
                request.as_mut().poll(context).is_pending(),
                "capacity is reserved"
            );
            Poll::Ready(())
        })
        .await;
        drop(request);
        let next = timeout(HANG, registry.lock_exclusive_root(&root, &path))
            .await
            .expect("unstarted request drops its guard");
        assert_eq!(started.load(Ordering::SeqCst), 0);
        drop(reserved);
        assert_eq!(
            next.run_read(|guard| async move { guard.mode() })
                .await
                .unwrap(),
            WorkspaceLockMode::Exclusive
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            0,
            "capacity did not revive a cancelled waiter"
        );
    });
}

#[test]
fn read_driver_panic_releases_its_guard_and_admission() {
    let runtime = small_runtime(1);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_shared_root(&root, &path).await;
        let error = timeout(
            HANG,
            guard.run_read(move |guard| async move {
                let _guard = guard;
                panic!("injected read panic");
            }),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.is_panic());
        assert_eq!(
            registry.read_admission.available_permits(),
            READ_ADMISSION_LIMIT
        );
        drop(
            timeout(HANG, registry.lock_exclusive_root(&root, &path))
                .await
                .expect("panic releases guard"),
        );
    });
}

/// Shutdown may drop the async owner while a poll still runs. The future, guard and admission
/// must stay together on that worker; a clone used on a second runtime cannot bypass the bound.
#[test]
fn read_driver_shutdown_keeps_in_flight_guard_and_admission() {
    let registry = WorkspaceLockRegistry::new();
    let temp = TempDir::new().unwrap();
    let (path, root) = workspace(&temp, "workspace");
    let runtime = small_runtime(1);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let reserved = runtime
        .block_on(
            Arc::clone(&registry.read_admission)
                .acquire_many_owned((READ_ADMISSION_LIMIT - 1) as u32),
        )
        .unwrap();
    let guard = runtime.block_on(registry.lock_shared_root(&root, &path));
    let request = runtime.spawn(async move {
        guard
            .run_read(move |guard| async move {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(HANG).unwrap();
                guard.mode()
            })
            .await
    });
    entered_rx.recv_timeout(HANG).unwrap();
    let shutdown = std::thread::spawn(move || runtime.shutdown_timeout(HANG));
    let other_runtime = small_runtime(1);
    other_runtime.block_on(async {
        assert!(
            timeout(HANG, request)
                .await
                .expect("shutdown cancels the async owner")
                .unwrap_err()
                .is_cancelled()
        );
        assert_eq!(
            registry.read_admission.available_permits(),
            0,
            "shutdown released admission while a poll still runs"
        );
        let (writer_registry, writer_root, writer_path) =
            (registry.clone(), root.clone(), path.clone());
        let writer = tokio::spawn(async move {
            writer_registry
                .lock_exclusive_root(&writer_root, &writer_path)
                .await
        });
        timeout(HANG, registry.await_contention(1)).await.unwrap();
        assert!(!writer.is_finished(), "shutdown unlocked an in-flight poll");
        release_tx.send(()).unwrap();
        let next = finish(writer).await;
        assert_eq!(registry.read_admission.available_permits(), 1);
        drop(reserved);
        assert_eq!(
            next.run_read(|guard| async move { guard.mode() })
                .await
                .unwrap(),
            WorkspaceLockMode::Exclusive
        );
    });
    shutdown
        .join()
        .expect("shutdown joins the completed blocking poll");
}

/// The busy workspace holds at most `WORKSPACE_READ_LIMIT` permits; its next reader waits (and is
/// visible), and a reader of another workspace is admitted and completes through `run_read`.
#[test]
fn busy_workspace_cannot_starve_another_workspace_of_admission() {
    let runtime = small_runtime(READ_ADMISSION_LIMIT);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path_a, root_a) = workspace(&temp, "a");
        let (path_b, root_b) = workspace(&temp, "b");
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let hold = Arc::new(Semaphore::new(0));
        let mut readers = Vec::new();
        for _ in 0..READ_ADMISSION_LIMIT {
            let guard = registry.lock_shared_root(&root_a, &path_a).await;
            let (entered_tx, hold) = (entered_tx.clone(), Arc::clone(&hold));
            readers.push(tokio::spawn(async move {
                guard
                    .run_read(move |_guard| async move {
                        entered_tx.send(()).unwrap();
                        drop(hold.acquire().await);
                    })
                    .await
                    .unwrap()
            }));
        }
        for _ in 0..WORKSPACE_READ_LIMIT {
            timeout(HANG, entered_rx.recv()).await.unwrap().unwrap();
        }
        timeout(HANG, registry.await_contention(1)).await.unwrap();
        assert_eq!(
            registry.waiting_count(),
            1,
            "the thirteenth reader of A waits for its workspace permit"
        );
        assert_eq!(
            registry.read_admission.available_permits(),
            READ_ADMISSION_LIMIT - WORKSPACE_READ_LIMIT
        );
        let guard_b = registry.lock_shared_root(&root_b, &path_b).await;
        let mode = timeout(HANG, guard_b.run_read(|guard| async move { guard.mode() }))
            .await
            .expect("a reader of another workspace is admitted")
            .unwrap();
        assert_eq!(mode, WorkspaceLockMode::Shared);
        assert_eq!(
            registry.waiting_count(),
            1,
            "A's thirteenth reader still waits"
        );
        hold.add_permits(READ_ADMISSION_LIMIT);
        for reader in readers {
            finish(reader).await;
        }
        assert_eq!(registry.waiting_count(), 0);
        assert_eq!(
            registry.read_admission.available_permits(),
            READ_ADMISSION_LIMIT
        );
    });
}

/// Readers past the queue bound are refused at once with a bounded-wait error and free their
/// guard; the queued ones are visible in `waiting_count` and all run when capacity returns.
#[test]
fn read_admission_queue_is_bounded_and_visible() {
    let runtime = small_runtime(2);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let reserved = Arc::clone(&registry.read_admission)
            .acquire_many_owned(READ_ADMISSION_LIMIT as u32)
            .await
            .unwrap();
        let mut queued = Vec::new();
        for _ in 0..READ_ADMISSION_QUEUE_LIMIT {
            let guard = registry.lock_shared_root(&root, &path).await;
            queued.push(tokio::spawn(async move {
                guard.run_read(|guard| async move { guard.mode() }).await
            }));
        }
        timeout(HANG, registry.await_contention(READ_ADMISSION_QUEUE_LIMIT))
            .await
            .unwrap();
        assert_eq!(registry.waiting_count(), READ_ADMISSION_QUEUE_LIMIT);
        let guard = registry.lock_shared_root(&root, &path).await;
        let refused = timeout(
            HANG,
            guard.run_read(|_guard| async move { unreachable!("a refused read never runs") }),
        )
        .await
        .expect("a refused read returns at once")
        .unwrap_err();
        assert!(
            matches!(
                refused,
                ReadError::QueueFull {
                    limit: READ_ADMISSION_QUEUE_LIMIT
                }
            ),
            "{refused}"
        );
        assert_eq!(
            registry.waiting_count(),
            READ_ADMISSION_QUEUE_LIMIT,
            "the refusal did not join the queue"
        );
        drop(reserved);
        for read in queued {
            assert_eq!(finish(read).await.unwrap(), WorkspaceLockMode::Shared);
        }
        assert_eq!(registry.waiting_count(), 0);
        assert_eq!(registry.read_queued.load(Ordering::SeqCst), 0);
        assert_eq!(
            registry.read_admission.available_permits(),
            READ_ADMISSION_LIMIT
        );
        drop(
            timeout(HANG, registry.lock_exclusive_root(&root, &path))
                .await
                .expect("refused and finished reads released their guards"),
        );
    });
}

/// An outstanding workspace permit keeps its entry alive even when the sequence drops its guard
/// early, so a new acquirer shares the same cap instead of getting a fresh full semaphore.
#[test]
fn workspace_permit_keeps_its_entry_and_cap_alive() {
    let runtime = small_runtime(2);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_shared_root(&root, &path).await;
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(Semaphore::new(0));
        let held = Arc::clone(&release);
        let read = tokio::spawn(async move {
            guard
                .run_read(move |guard| async move {
                    drop(guard);
                    dropped_tx.send(()).unwrap();
                    drop(held.acquire().await);
                })
                .await
                .unwrap()
        });
        timeout(HANG, dropped_rx).await.unwrap().unwrap();
        let next = registry.lock_shared_root(&root, &path).await;
        assert_eq!(registry.lock_map_len(), 1);
        assert_eq!(
            next.entry.reads.available_permits(),
            WORKSPACE_READ_LIMIT - 1,
            "the new acquirer shares the entry that still holds the running read's permit"
        );
        release.add_permits(1);
        finish(read).await;
        assert_eq!(next.entry.reads.available_permits(), WORKSPACE_READ_LIMIT);
    });
}

#[tokio::test]
async fn guard_membership_tracks_the_registry_and_its_clones() {
    let registry = WorkspaceLockRegistry::new();
    let foreign = WorkspaceLockRegistry::new();
    let temp = TempDir::new().unwrap();
    let (path, root) = workspace(&temp, "workspace");
    let guard = registry.lock_exclusive_root(&root, &path).await;
    assert!(registry.owns(&guard));
    assert!(guard.belongs_to(&registry.clone()));
    assert!(!foreign.owns(&guard));
    let guard = guard.downgrade();
    assert!(registry.owns(&guard));
    assert!(!foreign.owns(&guard));
}

#[tokio::test]
async fn run_exclusive_async_refuses_shared_guard_without_running() {
    let registry = WorkspaceLockRegistry::new();
    let temp = TempDir::new().unwrap();
    let (path, root) = workspace(&temp, "workspace");
    let guard = registry.lock_shared_root(&root, &path).await;
    let err = guard
        .run_exclusive_async(
            async move { unreachable!("shared guard must be refused before spawning") },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ExclusiveRunError::SharedGuard), "{err}");
    // Shared guard was dropped cleanly on refusal, so an exclusive acquirer enters immediately.
    drop(
        timeout(HANG, registry.lock_exclusive_root(&root, &path))
            .await
            .expect("refused exclusive run released its shared guard"),
    );
}

#[test]
fn run_exclusive_async_keeps_guard_when_caller_is_dropped() {
    let runtime = small_runtime(2);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_exclusive_root(&root, &path).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(Semaphore::new(0));
        let hold = Arc::clone(&release);

        // Ownership of `guard` is enforced by `run_exclusive_async` itself — no manual guard
        // capture is required inside the future.
        let caller = tokio::spawn(async move {
            guard
                .run_exclusive_async(async move {
                    entered_tx.send(()).unwrap();
                    drop(hold.acquire().await);
                    "done"
                })
                .await
        });
        timeout(HANG, entered_rx).await.unwrap().unwrap();

        let contender_registry = registry.clone();
        let (contender_root, contender_path) = (root.clone(), path.clone());
        let contender = tokio::spawn(async move {
            let _guard = contender_registry
                .lock_exclusive_root(&contender_root, &contender_path)
                .await;
        });
        timeout(HANG, registry.await_contention(1)).await.unwrap();

        // Abort the calling request future mid-flight: the runtime-owned exclusive task must keep
        // holding the exclusive guard until the operation completes.
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        tokio::task::yield_now().await;
        assert!(
            !contender.is_finished(),
            "dropping the caller must not release the exclusive guard mid-operation"
        );

        release.add_permits(1);
        timeout(HANG, contender)
            .await
            .expect("contender acquires lock once runtime-owned exclusive task completes")
            .unwrap();
    });
}

#[test]
fn run_exclusive_async_bypasses_read_semaphores_even_when_read_queue_is_full() {
    let runtime = small_runtime(2);
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path_a, root_a) = workspace(&temp, "workspace-a");
        let (path_b, root_b) = workspace(&temp, "workspace-b");

        // Exhaust every global read permit and fill the entire read admission queue.
        let reserved = Arc::clone(&registry.read_admission)
            .acquire_many_owned(READ_ADMISSION_LIMIT as u32)
            .await
            .unwrap();
        let mut queued = Vec::new();
        for _ in 0..READ_ADMISSION_QUEUE_LIMIT {
            let guard = registry.lock_shared_root(&root_a, &path_a).await;
            queued.push(tokio::spawn(async move {
                guard.run_read(|guard| async move { guard.mode() }).await
            }));
        }
        timeout(HANG, registry.await_contention(READ_ADMISSION_QUEUE_LIMIT))
            .await
            .unwrap();
        assert_eq!(registry.read_admission.available_permits(), 0);
        assert_eq!(
            registry.read_queued.load(Ordering::SeqCst),
            READ_ADMISSION_QUEUE_LIMIT
        );

        // An exclusive writer on workspace B must execute immediately without touching read
        // semaphores or failing with ReadError::QueueFull.
        let guard_b = timeout(HANG, registry.lock_exclusive_root(&root_b, &path_b))
            .await
            .expect("exclusive lock on workspace B does not wait on workspace A readers");
        let answer = timeout(HANG, guard_b.run_exclusive_async(async move { 7usize }))
            .await
            .expect("run_exclusive_async must not stall on saturated read semaphores")
            .expect("run_exclusive_async must succeed even when read queue is full");
        assert_eq!(answer, 7);
        assert_eq!(registry.read_admission.available_permits(), 0);
        assert_eq!(
            registry.read_queued.load(Ordering::SeqCst),
            READ_ADMISSION_QUEUE_LIMIT
        );

        drop(reserved);
        for read in queued {
            assert_eq!(finish(read).await.unwrap(), WorkspaceLockMode::Shared);
        }
        assert_eq!(registry.waiting_count(), 0);
    });
}

#[test]
fn run_exclusive_async_polls_synchronous_work_off_async_workers() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let registry = WorkspaceLockRegistry::new();
        let temp = TempDir::new().unwrap();
        let (path, root) = workspace(&temp, "workspace");
        let guard = registry.lock_exclusive_root(&root, &path).await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let exclusive = tokio::spawn(async move {
            guard
                .run_exclusive_async(async move {
                    started_tx.send(()).unwrap();
                    // Synchronous blocking wait: if this ran on the sole async worker thread,
                    // the concurrent async task below could never progress.
                    release_rx.recv().unwrap();
                    42usize
                })
                .await
                .unwrap()
        });

        timeout(HANG, started_rx).await.unwrap().unwrap();

        // While the exclusive task is blocked synchronously, the sole async worker remains free.
        let async_progress = timeout(HANG, tokio::spawn(async { "responsive" }))
            .await
            .expect("sole async worker must stay responsive during run_exclusive_async")
            .unwrap();
        assert_eq!(async_progress, "responsive");

        release_tx.send(()).unwrap();
        assert_eq!(timeout(HANG, exclusive).await.unwrap().unwrap(), 42);
    });
}

#[tokio::test]
async fn run_exclusive_blocking_refuses_shared_guard_and_retains_exclusive_guard_on_panic() {
    let registry = WorkspaceLockRegistry::new();
    let temp = TempDir::new().unwrap();
    let (path, root) = workspace(&temp, "workspace");

    let shared = registry.lock_shared_root(&root, &path).await;
    let err = shared
        .run_exclusive_blocking(async move {
            unreachable!("shared guard must be refused before polling")
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ExclusiveRunError::SharedGuard), "{err}");
    drop(shared);

    let guard = registry.lock_exclusive_root(&root, &path).await;
    let panic_err = guard
        .run_exclusive_blocking(async move {
            panic!("injected inner exclusive blocking panic");
        })
        .await
        .unwrap_err();
    assert!(panic_err.is_panic(), "{panic_err}");

    // Even after the inner blocking future panicked, the caller still owns `guard`, so a
    // contending exclusive writer (such as `clear_runtime`) cannot race post-panic bookkeeping.
    let contender_registry = registry.clone();
    let (contender_root, contender_path) = (root.clone(), path.clone());
    let contender = tokio::spawn(async move {
        let _guard = contender_registry
            .lock_exclusive_root(&contender_root, &contender_path)
            .await;
    });
    timeout(HANG, registry.await_contention(1)).await.unwrap();
    assert!(
        !contender.is_finished(),
        "inner panic must not release the caller's exclusive guard"
    );

    drop(guard);
    timeout(HANG, contender)
        .await
        .expect("contender enters once caller finishes bookkeeping and drops guard")
        .unwrap();
}

#[tokio::test]
async fn acquisition_id_advances_on_reacquire_and_survives_atomic_downgrade() {
    let registry = WorkspaceLockRegistry::new();
    let temp = TempDir::new().unwrap();
    let (path, root) = workspace(&temp, "acq-id");

    let g1 = registry.lock_shared_root(&root, &path).await;
    let id1 = g1.acquisition_id();
    drop(g1);

    let g2 = registry.lock_shared_root(&root, &path).await;
    assert_ne!(id1, g2.acquisition_id(), "drop + re-acquire gets a new id");
    drop(g2);

    let ex = registry.lock_exclusive_root(&root, &path).await;
    let ex_id = ex.acquisition_id();
    let downgraded = ex.downgrade();
    assert_eq!(
        ex_id,
        downgraded.acquisition_id(),
        "atomic downgrade must preserve acquisition_id"
    );
}
