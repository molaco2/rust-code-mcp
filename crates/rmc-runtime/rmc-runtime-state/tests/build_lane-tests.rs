use std::cell::RefCell;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::ThreadId;
use std::time::Duration;

use super::*;

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

thread_local! {
    static LANE_EXIT_FLAG: RefCell<Option<DropFlag>> = const { RefCell::new(None) };
}

#[tokio::test(flavor = "current_thread")]
async fn sequential_jobs_reuse_same_worker_thread_and_shutdown_joins_cleanly() {
    let caller_tid = std::thread::current().id();
    let lane = BuildLane::new();
    let exited = Arc::new(AtomicBool::new(false));
    let install_flag = Arc::clone(&exited);

    let first_tid: ThreadId = lane
        .run(move || {
            LANE_EXIT_FLAG.with(|slot| {
                *slot.borrow_mut() = Some(DropFlag(install_flag));
            });
            std::thread::current().id()
        })
        .await
        .expect("first lane job succeeds");

    assert_ne!(
        first_tid, caller_tid,
        "lane must execute off the caller thread"
    );

    for step in 0..3 {
        let tid = lane
            .run(move || (step, std::thread::current().id()))
            .await
            .expect("sequential lane job succeeds")
            .1;
        assert_eq!(tid, first_tid, "sequential jobs must reuse one OS thread");
    }

    assert!(!exited.load(Ordering::SeqCst));
    lane.shutdown().await;
    assert!(
        exited.load(Ordering::SeqCst),
        "shutdown().await must join and exit the worker thread"
    );
    assert_eq!(lane.run(|| 1usize).await, Err(BuildLaneError::Closed));
    assert_eq!(lane.enqueue_detached(|| {}), Err(BuildLaneError::Closed));
}

#[tokio::test(flavor = "current_thread")]
async fn panicking_job_is_isolated_and_subsequent_jobs_succeed_on_same_thread() {
    let lane = BuildLane::new();
    let first_tid = lane.run(|| std::thread::current().id()).await.unwrap();

    let panic_err = lane
        .run(|| -> usize { panic!("synthetic build panic") })
        .await
        .expect_err("panicking job must return BuildLaneError::Panicked");
    assert!(
        matches!(&panic_err, BuildLaneError::Panicked(msg) if msg.contains("synthetic build panic")),
        "unexpected panic error: {panic_err:?}"
    );

    lane.enqueue_detached(|| panic!("detached build panic"))
        .expect("detached job enqueues");

    let (value, second_tid) = lane
        .run(|| (42usize, std::thread::current().id()))
        .await
        .expect("lane survives sync and detached panics");
    assert_eq!(value, 42);
    assert_eq!(second_tid, first_tid);
    lane.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn queue_full_cancel_queued_and_shutdown_evict_pending_immediately() {
    let lane = BuildLane::new();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    lane.enqueue_detached(move || {
        let _ = started_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(30));
    })
    .expect("blocking sentinel enqueues");
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("worker started running job 0");

    let executed = Arc::new(AtomicUsize::new(0));
    let evicted_dropped = Arc::new(AtomicBool::new(false));
    let mut ids = Vec::with_capacity(BUILD_LANE_QUEUE_CAPACITY);
    for idx in 0..BUILD_LANE_QUEUE_CAPACITY {
        let ran = Arc::clone(&executed);
        let flag = (idx == 0).then(|| DropFlag(Arc::clone(&evicted_dropped)));
        let id = lane
            .enqueue_detached(move || {
                let _flag = flag;
                ran.fetch_add(1, Ordering::SeqCst);
            })
            .expect("queued job fits within capacity");
        ids.push(id);
    }

    assert_eq!(
        lane.enqueue_detached(|| {}),
        Err(BuildLaneError::QueueFull),
        "queue must fail fast once BUILD_LANE_QUEUE_CAPACITY pending jobs are queued"
    );

    // Immediate eviction drops the closure outside the mutex and frees one slot.
    assert!(lane.cancel_queued(ids[0]));
    assert!(!lane.cancel_queued(ids[0]));
    assert!(
        evicted_dropped.load(Ordering::SeqCst),
        "evicted job closure must drop immediately"
    );
    let ran = Arc::clone(&executed);
    lane.enqueue_detached(move || {
        ran.fetch_add(1, Ordering::SeqCst);
    })
    .expect("evicting one queued job restores queue capacity");

    // Shutdown evicts all remaining queued jobs instead of draining 64 of them.
    let shutdown_lane = lane.clone();
    let shutdown_task = tokio::spawn(async move { shutdown_lane.shutdown().await });
    tokio::task::yield_now().await;
    release_tx.send(()).unwrap();
    shutdown_task.await.unwrap();
    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "evicted and shutdown-drained pending jobs must never execute"
    );
}

#[test]
fn reclaim_allocator_memory_and_arena_cap_policy() {
    assert!(should_apply_arena_cap(None));
    assert!(should_apply_arena_cap(Some(OsStr::new(""))));
    assert!(!should_apply_arena_cap(Some(OsStr::new("2"))));

    // Touch heap chunks smaller than glibc's 128 KiB mmap threshold so pages
    // land inside malloc arenas, drop them, and trim back to the OS.
    {
        let mut chunks: Vec<Vec<u8>> = (0..2048).map(|_| vec![0x5au8; 16 * 1024]).collect();
        std::hint::black_box(&mut chunks);
    }
    let reclaimed = reclaim_allocator_memory();

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    assert!(
        reclaimed,
        "malloc_trim(0) should reclaim pages after dropping a 32 MiB heap burst"
    );
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    assert!(!reclaimed);
}

#[test]
fn drop_outside_tokio_runtime_synchronously_joins_worker_thread() {
    let exited = Arc::new(AtomicBool::new(false));
    let install_flag = Arc::clone(&exited);
    let lane = BuildLane::new();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    rt.block_on(async {
        lane.run(move || {
            LANE_EXIT_FLAG.with(|slot| {
                *slot.borrow_mut() = Some(DropFlag(install_flag));
            });
        })
        .await
        .expect("install exit sentinel on lane thread");
    });
    // Drop the Tokio runtime first so `Drop` runs outside any async executor.
    drop(rt);
    assert!(!exited.load(Ordering::SeqCst));
    drop(lane);
    assert!(
        exited.load(Ordering::SeqCst),
        "dropping BuildLane outside Tokio must synchronously join the worker thread"
    );
}
