use super::*;

#[cfg(test)]
fn key_matches_workspace(key: &SearchRuntimeCacheKey, workspace: &Path) -> bool {
    WorkspaceRoot::open(workspace).is_ok_and(|root| key.workspace == root.identity())
}

#[test]
fn search_runtime_cache_key_uses_open_root_identity() {
    let temp_dir = tempfile::tempdir().unwrap();
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let handle = WorkspaceRoot::open(&workspace.join(".")).unwrap().handle();
    let key = SearchRuntimeCacheKey::new(&handle, &workspace, "embedder:v1");

    assert_eq!(key.workspace, handle.identity());
    assert_eq!(key.embedding_identity, "embedder:v1");
}

#[test]
fn search_runtime_cache_workspace_matching_uses_root_identity() {
    let temp_dir = tempfile::tempdir().unwrap();
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let handle = WorkspaceRoot::open(&workspace).unwrap().handle();
    let key = SearchRuntimeCacheKey::new(&handle, &workspace, "embedder:v1");

    assert!(key_matches_workspace(&key, &workspace.join(".")));
    assert!(!key_matches_workspace(&key, &temp_dir.path().join("other")));
}

#[test]
fn empty_search_runtime_cache_invalidation_is_safe() {
    let cache = SearchRuntimeCache::new();
    let temp_dir = tempfile::tempdir().unwrap();

    assert_eq!(cache.invalidate_workspace(temp_dir.path()), 0);
    assert_eq!(cache.invalidate_all(), 0);

    assert!(cache.is_empty());
}

/// Invalidation and generator keys follow the captured root, not the path: after the label's
/// directory is swapped for another root, the old root's clear leaves the new root's entries.
#[test]
fn root_invalidation_ignores_a_swapped_path() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("workspace");
    std::fs::create_dir_all(&path).unwrap();
    let old_root = WorkspaceRoot::open(&path).unwrap().handle();
    std::fs::rename(&path, temp_dir.path().join("moved")).unwrap();
    std::fs::create_dir_all(&path).unwrap();
    let new_root = WorkspaceRoot::open(&path).unwrap().handle();
    assert_ne!(old_root.identity(), new_root.identity());
    let cache = SearchRuntimeCache::new();
    let old_key = SearchRuntimeCacheKey::new(&old_root, &path, "embedder:v1");
    let new_key = SearchRuntimeCacheKey::new(&new_root, &path, "embedder:v1");
    cache.seed_loading_for_test(old_key.clone());
    cache.seed_loading_for_test(new_key.clone());
    cache.invalidate_workspace_root(&old_root);
    assert!(!cache.is_loading_for_test(&old_key));
    assert!(
        cache.is_loading_for_test(&new_key),
        "another root's entry survives a path-swapped clear"
    );
}

/// P10 R3: concurrent callers of one key share one load; the load runs without the slot mutex
/// (followers join it while it is in flight), and every caller gets the loaded value.
#[test]
fn get_or_load_is_single_flight_per_key() {
    const CALLERS: usize = 8;
    let slots: Arc<Slots<u32, u64>> = Arc::default();
    let loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let callers = (0..CALLERS)
        .map(|_| {
            let (slots, loads, release_rx) = (
                Arc::clone(&slots),
                Arc::clone(&loads),
                Arc::clone(&release_rx),
            );
            std::thread::spawn(move || {
                get_or_load(&slots, &7, || {
                    loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    release_rx.lock().unwrap().recv().unwrap();
                    Ok(42)
                })
            })
        })
        .collect::<Vec<_>>();
    // Hold the load until every other caller follows it: the slot map is free during the load
    // (this thread reads it) and the load's signal is shared by the leader and every follower.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let followers = match slots.lock().unwrap().get(&7) {
            Some(Slot::Loading(done)) => Arc::strong_count(done) - 2,
            _ => 0,
        };
        if followers == CALLERS - 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "followers did not join the in-flight load"
        );
        std::thread::yield_now();
    }
    release_tx.send(()).unwrap();
    for caller in callers {
        assert_eq!(caller.join().unwrap(), Ok(42));
    }
    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(matches!(
        slots.lock().unwrap().get(&7),
        Some(Slot::Ready(42))
    ));
}

#[test]
fn get_or_load_caches_no_failure_and_no_invalidated_load() {
    let slots: Slots<u32, u64> = Mutex::default();
    assert_eq!(
        get_or_load(&slots, &1, || Err("offline".into())),
        Err("offline".to_string())
    );
    assert!(
        slots.lock().unwrap().is_empty(),
        "a failed load is not cached"
    );
    assert_eq!(get_or_load(&slots, &1, || Ok(5)), Ok(5));
    assert_eq!(get_or_load(&slots, &1, || Err("not called".into())), Ok(5));
    let refilled = get_or_load(&slots, &2, || {
        slots.lock().unwrap().remove(&2);
        Ok(9)
    });
    assert_eq!(refilled, Ok(9));
    assert!(
        slots.lock().unwrap().get(&2).is_none(),
        "an invalidated load is not cached"
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        get_or_load(&slots, &3, || panic!("load panicked"))
    }));
    assert!(panicked.is_err());
    assert!(
        slots.lock().unwrap().get(&3).is_none(),
        "a panicked load leaves no slot"
    );
}

#[test]
fn runtime_search_cache_status_reports_empty_keys() {
    let cache = SearchRuntimeCache::new();
    let status = cache.status();

    assert_eq!(status.entry_count, 0);
    assert!(status.keys.is_empty());
    assert!(cache.keys().is_empty());
}

#[test]
fn generator_cache_isolates_distinct_profiles_sharing_one_v2_identity() {
    use rmc_engine_embeddings::{self as e, DimensionWirePolicy as D};

    let ep = e::CanonicalEndpoint::parse("http://127.0.0.1:9/v1/embeddings", false).unwrap();
    let mk = |name: &str, dimensions: D| {
        let mut p = e::EmbeddingProfile::parse("local-cpu-small").unwrap();
        p.name = Arc::from(name);
        p.runtime = e::EmbeddingRuntime::OpenAiCompatible;
        p.model_id = Arc::from("bge-m3");
        (p.tokenizer_model_id, p.local_loader) = (None, None);
        p.remote = Some(e::RemoteEndpointSpec {
            endpoint: Some(ep.clone()),
            auth: e::RemoteAuth::None,
            dimensions,
            encoding_format: None,
            cost: e::CostPolicy::Unmetered,
        });
        EmbeddingBackend::from_profile(p)
    };
    let (temp, cache) = (tempfile::tempdir().unwrap(), SearchRuntimeCache::new());
    let (a, b) = (mk("corp-a", D::Send), mk("corp-b", D::Omit));
    assert_eq!(a.identity(), b.identity());
    let ga = cache.get_or_create_generator(temp.path(), &a).unwrap();
    let gb = cache.get_or_create_generator(temp.path(), &b).unwrap();
    assert!(cache.len() == 2 && ga.backend().remote_spec() != gb.backend().remote_spec());
    assert_eq!(
        (ga.backend().profile.name(), gb.backend().profile.name()),
        ("corp-a", "corp-b")
    );
}
