//! Racy-window soundness, invalidation, LRU, and parity tests for `verified_cache`.

use super::*;
use crate::cache::{
    EmbeddingCacheWrite, prepare_embeddings_for, read_verified_embedding, write_embedding_cache,
};
use rmc_graph_model::{EmbeddingRecord, ExtractionModel, ItemKind, Node, NodeKind, workspace_hash};
use rmc_graph_store::{open_current, persist_complete_synthetic_model, test_graph_store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static FIXTURE_SEQ: AtomicUsize = AtomicUsize::new(0);

struct CacheFixture {
    workspace_root: PathBuf,
    embeddings_db_path: PathBuf,
    snap: OpenedSnapshot,
    node_ids: Vec<NodeId>,
}

impl Drop for CacheFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.workspace_root);
    }
}

impl CacheFixture {
    fn new(sources: &[(&str, &str)]) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = FIXTURE_SEQ.fetch_add(1, Ordering::SeqCst);
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|dir| dir.join("Cargo.lock").is_file())
            .unwrap()
            .join("target/test-data");
        let workspace_root = base.join(format!("rmc-vcache-{}-{nanos}-{seq}", std::process::id()));
        let data_root = workspace_root.join("graphs");
        fs::create_dir_all(workspace_root.join("src")).unwrap();

        let (model, node_ids) = build_fixture_model(&workspace_root, sources);
        let store = test_graph_store(&data_root, &workspace_root).unwrap();
        persist_complete_synthetic_model(&store, "vcache-fp", &model).unwrap();
        let snap = open_current(&store).unwrap().unwrap();
        let rel = store.embeddings_database(snap.graph_id()).unwrap();
        Self {
            workspace_root,
            embeddings_db_path: data_root.join(rel.to_path_buf()),
            snap,
            node_ids,
        }
    }

    fn settle_embeddings(&self) {
        let settled = SystemTime::now() - Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&self.embeddings_db_path)
            .unwrap()
            .set_modified(settled)
            .unwrap();
    }
}

fn build_fixture_model(
    workspace_root: &Path,
    sources: &[(&str, &str)],
) -> (ExtractionModel, Vec<NodeId>) {
    let ws_id = NodeId::from_components(&["ws"]);
    let crate_id = NodeId::from_components(&["ws", "crate"]);
    let root_mod = NodeId::from_components(&["ws", "crate", "root"]);
    let blank = |id, kind, name: &str, parent| Node {
        id,
        kind,
        display_name: name.into(),
        qualified_name: name.into(),
        crate_id: (kind != NodeKind::Workspace).then_some(crate_id),
        parent_id: parent,
        item_kind: None,
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: None,
        attributes: Vec::new(),
        crate_target_kind: None,
    };
    let mod_node = |id, name: &str, parent, rel: &str, len: u32| {
        let mut m = blank(id, NodeKind::Module, name, Some(parent));
        (m.file, m.span) = (Some(rel.into()), Some((0, len)));
        (m.module_source_file, m.module_child_dir) = (Some(rel.into()), Some("src".into()));
        m
    };
    let mut krate = blank(crate_id, NodeKind::Crate, "crate", Some(ws_id));
    krate.crate_target_kind = Some("lib".into());
    fs::write(workspace_root.join("src/lib.rs"), "").unwrap();
    let mut nodes = BTreeMap::from([
        (ws_id, blank(ws_id, NodeKind::Workspace, "ws", None)),
        (crate_id, krate),
        (
            root_mod,
            mod_node(root_mod, "crate", crate_id, "src/lib.rs", 0),
        ),
    ]);
    let mut contains = vec![(ws_id, crate_id), (crate_id, root_mod)];
    let mut node_ids = Vec::with_capacity(sources.len());
    for (index, (rel, content)) in sources.iter().enumerate() {
        let path = workspace_root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        let len = content.len() as u32;
        let mid = NodeId::from_components(&["ws", "crate", &format!("m_{index}")]);
        nodes.insert(
            mid,
            mod_node(mid, &format!("crate::m_{index}"), root_mod, rel, len),
        );
        contains.push((root_mod, mid));
        let nid = NodeId::from_components(&["ws", "crate", &format!("item_{index}")]);
        let mut item = blank(
            nid,
            NodeKind::Item,
            &format!("crate::item_{index}"),
            Some(mid),
        );
        item.item_kind = Some(ItemKind::Function);
        (item.file, item.span) = (Some((*rel).into()), Some((0, len)));
        nodes.insert(nid, item);
        contains.push((mid, nid));
        node_ids.push(nid);
    }
    let model = ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash: workspace_hash(workspace_root),
        workspace_id: ws_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains,
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    (model, node_ids)
}

fn valid_record(backend: &EmbeddingBackend, input: &EmbeddingInput) -> EmbeddingRecord {
    EmbeddingRecord {
        input_hash: input.input_hash,
        embedder_version: backend.identity(),
        input_policy_version: INPUT_POLICY_VERSION,
        unit_kind: input.unit_kind,
        unit_ordinal: input.unit_ordinal,
        split_part: input.split_part,
        split_total: input.split_total,
        truncated: input.truncated,
        vector: vec![0.5; backend.dim()],
        generated_at_unix: 0,
    }
}

fn present_stamp(mtime_ns: i128, size: u64, ctime_ns: i128, inode: u64) -> EmbeddingsFileStamp {
    EmbeddingsFileStamp::Present {
        device: 1,
        inode,
        size,
        mtime_ns,
        ctime_ns,
    }
}

#[test]
fn cache_racy_window_stamp_invalidation_and_lru_eviction() {
    let fixture = CacheFixture::new(&[]);
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let cache = VerifiedUnitsCache::new(VALID_UNITS_CACHE_CAPACITY);
    let base_key = VerifiedUnitsCacheKey::for_snapshot(&fixture.snap, &backend);
    let units = Arc::new(VerifiedSnapshotUnits::empty());
    let mtime = 10_000_000_000_i128;
    let settled = mtime + RACY_WINDOW_NS;
    let stamp = present_stamp(mtime, 100, mtime, 9);

    // 2-second racy-git guard rejects both insert and lookup before settlement.
    let put =
        |k: &VerifiedUnitsCacheKey, s, t| cache.insert_at(k.clone(), s, Arc::clone(&units), t);
    assert!(!put(&base_key, stamp, settled - 1));
    assert_eq!(cache.len(), 0);
    assert!(put(&base_key, stamp, settled));
    assert!(cache.get_at(&base_key, stamp, settled - 1).is_none());
    assert!(cache.get_at(&base_key, stamp, settled).is_some());

    // Any file-identity change invalidates and evicts; `invalidate_snapshot` evicts deterministically.
    for changed in [
        present_stamp(mtime, 101, mtime, 9),
        present_stamp(mtime + 1, 100, mtime, 9),
        present_stamp(mtime, 100, mtime + 1, 9),
        present_stamp(mtime, 100, mtime, 10),
        EmbeddingsFileStamp::Absent,
    ] {
        assert!(put(&base_key, stamp, settled));
        assert!(cache.get_at(&base_key, changed, settled + 10).is_none());
        assert_eq!(cache.len(), 0);
    }
    assert!(put(&base_key, stamp, settled));
    cache.invalidate_snapshot(&fixture.snap, &backend.identity());
    assert_eq!(cache.len(), 0);

    // Bounded LRU capacity = 4: touching g0 promotes it to MRU so g4 evicts g1.
    let absent = EmbeddingsFileStamp::Absent;
    let keys: Vec<_> = (0..5)
        .map(|i| VerifiedUnitsCacheKey {
            graph_id: format!("g{i}"),
            ..base_key.clone()
        })
        .collect();
    for key in &keys[..4] {
        assert!(put(key, absent, settled));
    }
    assert!(cache.get_at(&keys[0], absent, settled).is_some());
    assert!(put(&keys[4], absent, settled));
    assert_eq!(cache.len(), VALID_UNITS_CACHE_CAPACITY);
    assert!(cache.get_at(&keys[0], absent, settled).is_some());
    assert!(cache.get_at(&keys[1], absent, settled).is_none());
}

#[test]
fn verify_matches_prepare_across_splits_stale_invalid_and_settlement() {
    let long_body = format!(
        "pub fn big() {{\n{}}}\n",
        "    let x = 1 + 2;\n".repeat(120)
    );
    let fx = CacheFixture::new(&[
        ("src/a.rs", "pub fn ok() -> usize { 42 }"),
        ("src/b.rs", &long_body),
        ("src/c.rs", "pub fn stale() -> usize { 7 }"),
    ]);
    let mut backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    backend.max_len = 64;
    let rtxn = fx.snap.read_txn().unwrap();
    let ctx = EmbeddingRenderContext::from_snapshot(&fx.snap, &backend);
    let inputs_for = |nid| {
        let node = fx.snap.node_by_id(&rtxn, nid).unwrap().unwrap();
        ctx.embedding_inputs(&rtxn, &node).unwrap()
    };
    let ok_inputs = inputs_for(fx.node_ids[0]);
    let split_inputs = inputs_for(fx.node_ids[1]);
    let stale_inputs = inputs_for(fx.node_ids[2]);
    assert!(split_inputs.len() > 2, "expected split body + summary");

    let mut rows: Vec<_> = ok_inputs
        .iter()
        .map(|inp| (fx.node_ids[0], valid_record(&backend, inp)))
        .collect();
    let push_mut = |rows: &mut Vec<_>, nid, inp, edit: fn(&mut EmbeddingRecord)| {
        let mut rec = valid_record(&backend, inp);
        edit(&mut rec);
        rows.push((nid, rec));
    };

    // Partial split: part 0 valid, part 1 wrong dim, summary split_total=0.
    rows.push((fx.node_ids[1], valid_record(&backend, &split_inputs[0])));
    push_mut(&mut rows, fx.node_ids[1], &split_inputs[1], |r| {
        r.vector.push(0.1)
    });
    push_mut(
        &mut rows,
        fx.node_ids[1],
        split_inputs.last().unwrap(),
        |r| r.split_total = 0,
    );

    // Stale hash on body and wrong policy version on summary.
    push_mut(&mut rows, fx.node_ids[2], &stale_inputs[0], |r| {
        r.input_hash = [0xff; 16]
    });
    push_mut(&mut rows, fx.node_ids[2], &stale_inputs[1], |r| {
        r.input_policy_version += 1
    });
    drop(rtxn);
    fx.snap.write_embeddings(&rows).unwrap();

    let prepared = prepare_embeddings_for(&fx.snap, &fx.node_ids, &backend).unwrap();
    let full = verify_snapshot_units(&fx.snap, &backend).unwrap();
    let live = verify_nodes_live(&fx.snap, &fx.node_ids, &backend).unwrap();
    let expected = (
        prepared.total_requested,
        prepared.resolved.values().map(Vec::len).sum::<usize>(),
        prepared.missing_count,
    );
    for verified in [&full, &live] {
        let counts = fx.node_ids.iter().fold((0, 0, 0), |(t, c, m), &id| {
            (
                t + verified.total_requested_for(id),
                c + verified.cached_units_for(id).len(),
                m + verified.missing_units_for(id).len(),
            )
        });
        assert_eq!(counts, expected);
        assert_eq!(
            verified.cached_units_for(fx.node_ids[0]).len(),
            ok_inputs.len()
        );
        assert_eq!(verified.cached_units_for(fx.node_ids[1]).len(), 1);
        assert!(verified.cached_units_for(fx.node_ids[2]).is_empty());
    }

    // Backdate embeddings.redb > 2s so `verified_snapshot_units_cached` settles and caches, then
    // prove DB writes invalidate immediately and `verify_nodes_live` observes source edits.
    fx.settle_embeddings();
    let first = verified_snapshot_units_cached(&fx.snap, &backend).unwrap();
    let second = verified_snapshot_units_cached(&fx.snap, &backend).unwrap();
    assert!(Arc::ptr_eq(&first, &second));

    // Re-validating `read_verified_embedding` enforces all 12 invariants including `input_hash`.
    let unit = first.cached_units_for(fx.node_ids[0])[0];
    let rtxn_check = fx.snap.read_txn().unwrap();
    let (ver, dim) = (backend.identity(), backend.dim());
    let read = |u| read_verified_embedding(&rtxn_check, fx.node_ids[0], &ver, dim, u).unwrap();
    assert!(read(unit).is_some());
    assert!(
        read(VerifiedUnitMeta {
            input_hash: [unit.input_hash[0] ^ 0xff; 16],
            ..unit
        })
        .is_none()
    );
    drop(rtxn_check);

    // `write_embedding_cache` deterministically evicts the snapshot entry from VerifiedUnitsCache.
    let w = &stale_inputs[0];
    write_embedding_cache(
        &fx.snap,
        &ver,
        &[EmbeddingCacheWrite {
            nid: fx.node_ids[2],
            unit_kind: w.unit_kind,
            unit_ordinal: w.unit_ordinal,
            split_part: w.split_part,
            split_total: w.split_total,
            truncated: w.truncated,
            input_hash: w.input_hash,
            vector: vec![0.5; dim],
        }],
    )
    .unwrap();
    let after_write = verified_snapshot_units_cached(&fx.snap, &backend).unwrap();
    assert!(!Arc::ptr_eq(&first, &after_write));
    assert_eq!(after_write.cached_units_for(fx.node_ids[2]).len(), 1);

    fs::write(
        fx.workspace_root.join("src/a.rs"),
        "pub fn ok() -> u64 { 9999 }",
    )
    .unwrap();
    let live_after_edit = verify_nodes_live(&fx.snap, &[fx.node_ids[0]], &backend).unwrap();
    assert!(live_after_edit.cached_units_for(fx.node_ids[0]).is_empty());
}
