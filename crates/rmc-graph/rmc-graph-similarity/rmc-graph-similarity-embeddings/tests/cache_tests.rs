use super::*;
use crate::input::{CALLABLE_SUMMARY_UNIT_ORDINAL, EmbeddingRenderContext, input_hash};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{
    EMBEDDING_UNIT_ORDINAL_V1, EmbeddingRecord, EmbeddingUnitKind, ExtractionModel, ItemKind, Node,
    NodeId, NodeKind, workspace_hash,
};
use rmc_graph_store::{
    WorkspaceGraphStore, open_current, persist_complete_synthetic_model, test_graph_store,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::future::ready;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEST_FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct CacheFixture {
    workspace_root: PathBuf,
    data_root: PathBuf,
    store: WorkspaceGraphStore,
    pub snap: OpenedSnapshot,
    pub node_id: NodeId,
}

impl Drop for CacheFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data_root);
        let _ = fs::remove_dir_all(&self.workspace_root);
    }
}

impl CacheFixture {
    fn new(source: &str) -> Self {
        let workspace_root = temp_dir("graph-sim-cache");
        let data_root = workspace_root.join("graphs");
        let source_path = workspace_root.join("src/lib.rs");
        fs::create_dir_all(source_path.parent().expect("source parent exists")).unwrap();
        fs::write(&source_path, source).unwrap();

        let node_id = NodeId::from_components(&["workspace", "crate", "item"]);
        let model = cache_model(&workspace_root, source.len() as u32, node_id);
        let store = test_graph_store(&data_root, &workspace_root).unwrap();
        persist_complete_synthetic_model(&store, "graph-sim-cache-test", &model).unwrap();
        let snap = open_current(&store).unwrap().unwrap();

        Self {
            workspace_root,
            data_root,
            store,
            snap,
            node_id,
        }
    }

    /// Publish the workspace again under `fingerprint`, with `item_id` for the item over the
    /// current `src/lib.rs`, and return the new current snapshot: the same workspace store and a
    /// new graph id.
    fn republish(&self, fingerprint: &str, item_id: NodeId) -> OpenedSnapshot {
        let source_len = fs::read(self.workspace_root.join("src/lib.rs"))
            .unwrap()
            .len();
        let model = cache_model(&self.workspace_root, source_len as u32, item_id);
        persist_complete_synthetic_model(&self.store, fingerprint, &model).unwrap();
        let snap = open_current(&self.store).unwrap().unwrap();
        assert_ne!(snap.graph_id(), self.snap.graph_id(), "a new graph id");
        snap
    }

    fn put_embedding(
        &self,
        embedder_version: &str,
        unit_ordinal: u16,
        vector: Vec<f32>,
        input_hash: [u8; 16],
        input_policy_version: u16,
    ) {
        self.snap
            .write_embeddings(&[(
                self.node_id,
                EmbeddingRecord {
                    input_hash,
                    embedder_version: embedder_version.to_string(),
                    input_policy_version,
                    unit_kind: EmbeddingUnitKind::Body,
                    unit_ordinal,
                    split_part: 0,
                    split_total: 1,
                    truncated: false,
                    vector,
                    generated_at_unix: 0,
                },
            )])
            .unwrap();
    }

    fn cached_for(
        &self,
        embedder_version: &str,
        backend_dim: usize,
    ) -> HashMap<u16, ResolvedEmbedding> {
        let rtxn = self.snap.read_txn().unwrap();
        cached_embeddings_for_node(
            &rtxn,
            &self.node_id,
            &embedder_key(embedder_version),
            embedder_version,
            backend_dim,
        )
        .unwrap()
    }
}

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|instant| instant.as_nanos())
        .unwrap_or(0);
    let unique = TEST_FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut path = std::env::temp_dir();
    path.push(format!("{prefix}-{}-{}-{}", process::id(), nanos, unique));
    fs::create_dir_all(&path).unwrap();
    path
}

/// The synthetic model of the fixture workspace: one item, `node_id`, over `src/lib.rs`.
fn cache_model(workspace_root: &Path, source_len: u32, node_id: NodeId) -> ExtractionModel {
    let workspace_hash = workspace_hash(workspace_root);
    let workspace_id = NodeId::from_components(&["workspace"]);
    let crate_id = NodeId::from_components(&["workspace", "crate"]);
    let module_id = NodeId::from_components(&["workspace", "crate", "module"]);
    let mut nodes = BTreeMap::new();
    nodes.insert(
        workspace_id,
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "workspace".to_string(),
            qualified_name: "workspace".to_string(),
            crate_id: None,
            parent_id: None,
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: None,
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );
    nodes.insert(
        crate_id,
        Node {
            id: crate_id,
            kind: NodeKind::Crate,
            display_name: "crate".to_string(),
            qualified_name: "crate".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(workspace_id),
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: Some("lib".to_string()),
        },
    );
    nodes.insert(
        module_id,
        Node {
            id: module_id,
            kind: NodeKind::Module,
            display_name: "crate".to_string(),
            qualified_name: "crate".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(crate_id),
            item_kind: None,
            file: Some("src/lib.rs".to_string()),
            span: Some((0, source_len)),
            module_source_file: Some("src/lib.rs".to_string()),
            module_child_dir: Some("src".to_string()),
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );
    nodes.insert(
        node_id,
        Node {
            id: node_id,
            kind: NodeKind::Item,
            display_name: "item".to_string(),
            qualified_name: "ws::crate::item".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((0, source_len)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );

    ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash,
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, node_id),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    }
}

fn trimmed_hash(source: &str) -> [u8; 16] {
    input_hash(source.trim())
}

fn rendered_inputs(fixture: &CacheFixture, backend: &EmbeddingBackend) -> Vec<EmbeddingInput> {
    let ctx = EmbeddingRenderContext::from_snapshot(&fixture.snap, backend);
    let rtxn = fixture.snap.read_txn().unwrap();
    let node = fixture
        .snap
        .node_by_id(&rtxn, fixture.node_id)
        .unwrap()
        .unwrap();
    ctx.embedding_inputs(&rtxn, &node).unwrap()
}

fn rendered_input_hash(fixture: &CacheFixture, backend: &EmbeddingBackend) -> [u8; 16] {
    let inputs = rendered_inputs(fixture, backend);
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].unit_kind, EmbeddingUnitKind::Body);
    assert_eq!(inputs[1].unit_kind, EmbeddingUnitKind::Signature);
    inputs[0].input_hash
}

fn put_rendered_embeddings(fixture: &CacheFixture, backend: &EmbeddingBackend, fill: f32) {
    let inputs = rendered_inputs(fixture, backend);
    let records: Vec<_> = inputs
        .into_iter()
        .map(|input| {
            (
                fixture.node_id,
                EmbeddingRecord {
                    input_hash: input.input_hash,
                    embedder_version: backend.identity(),
                    input_policy_version: INPUT_POLICY_VERSION,
                    unit_kind: input.unit_kind,
                    unit_ordinal: input.unit_ordinal,
                    split_part: input.split_part,
                    split_total: input.split_total,
                    truncated: input.truncated,
                    vector: vec![fill; backend.dim()],
                    generated_at_unix: 0,
                },
            )
        })
        .collect();
    fixture.snap.write_embeddings(&records).unwrap();
}

fn test_node_id(index: usize) -> NodeId {
    let item = format!("item{index}");
    NodeId::from_components(&["workspace", "crate", item.as_str()])
}

fn pending_body(nid: NodeId, source: String) -> PendingEmbedding {
    PendingEmbedding {
        nid,
        unit_kind: EmbeddingUnitKind::Body,
        unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
        split_part: 0,
        split_total: 1,
        truncated: false,
        input_hash: input_hash(&source),
        source,
    }
}

const CALL_SIZE: NonZeroUsize = NonZeroUsize::new(4).unwrap();
const CALL_LIMIT: DocumentCallLimit = DocumentCallLimit::PerCall(CALL_SIZE);

#[tokio::test(flavor = "current_thread")]
async fn embed_prepared_embeddings_deduplicates_pending_hashes_before_embedding() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let distinct_count = CALL_SIZE.get() + 1;
    let mut pending = Vec::new();
    let mut node_ids = Vec::new();

    for index in 0..distinct_count {
        let source = format!("source-{index}");
        let nid = test_node_id(index);
        node_ids.push(nid);
        pending.push(pending_body(nid, source));
    }

    let duplicate_nid = test_node_id(distinct_count);
    node_ids.push(duplicate_nid);
    pending.push(pending_body(duplicate_nid, "source-0".to_string()));

    let prepared = PreparedEmbeddings {
        resolved: HashMap::new(),
        pending,
        embedder_version: backend.identity(),
        total_requested: distinct_count + 1,
        missing_count: distinct_count + 1,
        carried_over: 0,
    };
    let calls = RefCell::new(Vec::new());

    let batch = embed_prepared_embeddings_with(prepared, &backend, CALL_LIMIT, |texts| {
        calls.borrow_mut().push(texts.clone());
        let vectors = texts
            .into_iter()
            .map(|text| {
                let index = text
                    .strip_prefix("source-")
                    .expect("test source prefix")
                    .parse::<f32>()
                    .expect("test source index");
                vec![index, index + 0.25]
            })
            .collect::<Vec<_>>();
        ready(Ok(EmbeddingRun::local(vectors)))
    })
    .await
    .unwrap();

    let calls = calls.into_inner();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].len(), CALL_SIZE.get());
    assert_eq!(calls[1].len(), 1);
    assert_eq!(
        calls.iter().map(Vec::len).sum::<usize>(),
        distinct_count,
        "embedding input count should be distinct hashes only"
    );
    assert_eq!(batch.writes.len(), distinct_count + 1);
    assert_eq!(batch.embeddings.len(), distinct_count + 1);
    assert_eq!(batch.writes[0].nid, node_ids[0]);
    assert_eq!(batch.writes.last().unwrap().nid, duplicate_nid);
    assert_eq!(batch.writes[0].vector, batch.writes.last().unwrap().vector);
    assert_eq!(
        batch.embeddings.get(&node_ids[0]).unwrap()[0].vector,
        batch.embeddings.get(&duplicate_nid).unwrap()[0].vector
    );
}

#[tokio::test(flavor = "current_thread")]
async fn embed_prepared_embeddings_sums_provider_usage_across_chunks() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let distinct_count = CALL_SIZE.get() + 1;
    let pending = (0..distinct_count)
        .map(|index| pending_body(test_node_id(index), format!("source-{index}")))
        .collect::<Vec<_>>();
    let prepared = PreparedEmbeddings {
        resolved: HashMap::new(),
        pending,
        embedder_version: backend.identity(),
        total_requested: distinct_count,
        missing_count: distinct_count,
        carried_over: 0,
    };

    // Recorded provider usage: the first response reports cost, the
    // second reports tokens only.
    let call = RefCell::new(0usize);
    let batch = embed_prepared_embeddings_with(prepared, &backend, CALL_LIMIT, |texts| {
        let index = {
            let mut call = call.borrow_mut();
            *call += 1;
            *call
        };
        let input_count = texts.len() as u64;
        let vectors = texts.iter().map(|_| vec![0.0, 1.0]).collect::<Vec<_>>();
        ready(Ok(EmbeddingRun {
            embeddings: vectors,
            provider_usage: Some(EmbeddingProviderUsage {
                request_count: 1,
                input_count,
                estimated_tokens: input_count * 10,
                usage_sample_count: 1,
                prompt_tokens: Some(input_count * 9),
                total_tokens: Some(input_count * 9),
                cost: if index == 1 { Some(0.0025) } else { None },
                cost_sample_count: if index == 1 { 1 } else { 0 },
            }),
        }))
    })
    .await
    .unwrap();

    let usage = batch.provider_usage.expect("provider usage is aggregated");
    assert_eq!(usage.request_count, 2);
    assert_eq!(usage.input_count, distinct_count as u64);
    assert_eq!(usage.estimated_tokens, distinct_count as u64 * 10);
    assert_eq!(usage.usage_sample_count, 2);
    assert_eq!(usage.prompt_tokens, Some(distinct_count as u64 * 9));
    assert_eq!(usage.total_tokens, Some(distinct_count as u64 * 9));
    assert_eq!(usage.cost_sample_count, 1);
    assert!((usage.cost.unwrap() - 0.0025).abs() < 1e-9);
}

#[tokio::test(flavor = "current_thread")]
async fn embed_prepared_embeddings_reports_no_usage_for_a_local_backend() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let prepared = PreparedEmbeddings {
        resolved: HashMap::new(),
        pending: vec![pending_body(test_node_id(0), "source-0".to_string())],
        embedder_version: backend.identity(),
        total_requested: 1,
        missing_count: 1,
        carried_over: 0,
    };

    let batch = embed_prepared_embeddings_with(prepared, &backend, CALL_LIMIT, |texts| {
        ready(Ok(EmbeddingRun::local(
            texts.iter().map(|_| vec![0.0, 1.0]).collect(),
        )))
    })
    .await
    .unwrap();

    assert_eq!(batch.writes.len(), 1);
    assert!(
        batch.provider_usage.is_none(),
        "a local backend must not claim provider usage"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn embed_prepared_embeddings_reports_no_usage_when_everything_is_cached() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let prepared = PreparedEmbeddings {
        resolved: HashMap::new(),
        pending: Vec::new(),
        embedder_version: backend.identity(),
        total_requested: 0,
        missing_count: 0,
        carried_over: 0,
    };

    let batch = embed_prepared_embeddings_with(prepared, &backend, CALL_LIMIT, |_texts| {
        ready(Err(anyhow::anyhow!("no embedding call should be made")))
    })
    .await
    .unwrap();

    assert!(batch.writes.is_empty());
    assert!(batch.provider_usage.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn embed_prepared_embeddings_rejects_embedder_version_mismatch_before_embedding() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let other_backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let prepared = PreparedEmbeddings {
        resolved: HashMap::new(),
        pending: vec![pending_body(test_node_id(0), "source-0".to_string())],
        embedder_version: other_backend.identity(),
        total_requested: 1,
        missing_count: 1,
        carried_over: 0,
    };
    let calls = RefCell::new(0usize);

    let err = embed_prepared_embeddings_with(prepared, &backend, CALL_LIMIT, |texts| {
        *calls.borrow_mut() += texts.len();
        ready(Ok(EmbeddingRun::default()))
    })
    .await
    .unwrap_err();

    assert_eq!(*calls.borrow(), 0);
    assert!(err.to_string().contains("prepared embeddings use embedder"));
}

#[tokio::test(flavor = "current_thread")]
async fn embed_prepared_embeddings_rejects_duplicate_unit_ordinal_for_node() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let nid = test_node_id(0);
    let prepared = PreparedEmbeddings {
        resolved: HashMap::new(),
        pending: vec![
            pending_body(nid, "source-0".to_string()),
            pending_body(nid, "source-1".to_string()),
        ],
        embedder_version: backend.identity(),
        total_requested: 2,
        missing_count: 2,
        carried_over: 0,
    };
    let calls = RefCell::new(0usize);

    let err = embed_prepared_embeddings_with(prepared, &backend, CALL_LIMIT, |texts| {
        *calls.borrow_mut() += texts.len();
        ready(Ok(EmbeddingRun::default()))
    })
    .await
    .unwrap_err();

    assert_eq!(*calls.borrow(), 0);
    assert!(
        err.to_string()
            .contains("duplicate pending embedding unit_ordinal=0")
    );
}

#[test]
fn prepare_embeddings_for_accepts_default_split_units() {
    let source = format!(
        "pub fn big() {{\n{}\n}}",
        (0..80)
            .map(|idx| format!("let value_{idx} = {idx};"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let fixture = CacheFixture::new(&source);
    let mut backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    backend.max_len = 24;

    let prepared = prepare_embeddings_for(&fixture.snap, &[fixture.node_id], &backend)
        .expect("split units are valid cache inputs");

    assert!(prepared.pending.len() > 2);
    assert_eq!(prepared.total_requested, prepared.pending.len());
    assert_eq!(prepared.missing_count, prepared.pending.len());
    let summary = prepared.pending.last().expect("callable summary unit");
    assert_eq!(summary.unit_kind, EmbeddingUnitKind::Signature);
    assert_eq!(summary.unit_ordinal, CALLABLE_SUMMARY_UNIT_ORDINAL);
    let body_pending = &prepared.pending[..prepared.pending.len() - 1];
    assert!(body_pending.len() > 1);
    for (index, pending) in body_pending.iter().enumerate() {
        assert_eq!(pending.unit_kind, EmbeddingUnitKind::SplitBody);
        assert_eq!(pending.unit_ordinal, index as u16);
        assert_eq!(pending.split_part, index as u16);
        assert_eq!(pending.split_total, body_pending.len() as u16);
        assert!(!pending.truncated);
    }
}

#[test]
fn cached_embeddings_for_node_supports_node_prefix_iteration() {
    let source = "pub fn answer() -> i32 { 42 }";
    let fixture = CacheFixture::new(source);
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let hash = trimmed_hash(source);

    fixture.put_embedding(
        &backend.identity(),
        0,
        vec![0.1; backend.dim()],
        hash,
        INPUT_POLICY_VERSION,
    );
    fixture.put_embedding(
        &backend.identity(),
        1,
        vec![0.9; backend.dim()],
        hash,
        INPUT_POLICY_VERSION,
    );

    let cached = fixture.cached_for(&backend.identity(), backend.dim());
    assert_eq!(cached.len(), 2);
    assert!(cached.contains_key(&0));
    assert!(cached.contains_key(&1));
}

#[test]
fn cached_embeddings_for_node_ignores_stale_input_policy_version() {
    let source = "pub fn stale() { 1 }";
    let fixture = CacheFixture::new(source);
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let hash = trimmed_hash(source);
    fixture.put_embedding(
        &backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.5, 0.5, 0.5, 0.5],
        hash,
        INPUT_POLICY_VERSION + 1,
    );

    let cached = fixture.cached_for(&backend.identity(), backend.dim());
    assert!(cached.is_empty());
}

#[test]
fn cached_embeddings_for_node_requires_matching_embedder_version() {
    let source = "pub fn profile_mix() -> i32 { 7 }";
    let fixture = CacheFixture::new(source);
    let active_backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let other_backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let hash = trimmed_hash(source);
    fixture.put_embedding(
        &active_backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.0; active_backend.dim()],
        hash,
        INPUT_POLICY_VERSION,
    );
    fixture.put_embedding(
        &other_backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![1.0; other_backend.dim()],
        hash,
        INPUT_POLICY_VERSION,
    );

    let active_cached = fixture.cached_for(&active_backend.identity(), active_backend.dim());
    let other_cached = fixture.cached_for(&other_backend.identity(), other_backend.dim());

    let active_vec = &active_cached
        .get(&EMBEDDING_UNIT_ORDINAL_V1)
        .expect("active profile should be visible")
        .vector;
    let other_vec = &other_cached
        .get(&EMBEDDING_UNIT_ORDINAL_V1)
        .expect("other profile should be visible")
        .vector;
    assert_eq!(active_vec.len(), active_backend.dim());
    assert!(active_vec.iter().all(|x| *x == 0.0));
    assert_eq!(other_vec.len(), other_backend.dim());
    assert!(other_vec.iter().all(|x| *x == 1.0));
}

#[test]
fn cached_embeddings_for_node_rejects_vector_dimension_mismatch() {
    let source = "pub fn dim() -> i32 { 1 }";
    let fixture = CacheFixture::new(source);
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let hash = trimmed_hash(source);
    let wrong_dim = if backend.dim() > 0 {
        backend.dim() - 1
    } else {
        0
    };

    fixture.put_embedding(
        &backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.9; wrong_dim],
        hash,
        INPUT_POLICY_VERSION,
    );
    let cached = fixture.cached_for(&backend.identity(), backend.dim());
    assert!(cached.is_empty());

    // Sanity: a correctly-sized vector is accepted.
    fixture.put_embedding(
        &backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.9; backend.dim()],
        hash,
        INPUT_POLICY_VERSION,
    );
    let cached = fixture.cached_for(&backend.identity(), backend.dim());
    assert_eq!(cached.len(), 1);
}

/// P10 governance (8): `write_embedding_cache` is insert-if-absent by content: a second
/// reader's vector for the same content never replaces the stored row, and a row of other
/// content (a stale input hash) is replaced.
#[test]
fn write_embedding_cache_keeps_same_content_rows_and_replaces_stale_ones() {
    let fixture = CacheFixture::new("pub fn once() -> i32 { 1 }");
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let hash = rendered_input_hash(&fixture, &backend);
    let write = |input_hash, value: f32| EmbeddingCacheWrite {
        nid: fixture.node_id,
        unit_kind: EmbeddingUnitKind::Body,
        unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
        split_part: 0,
        split_total: 1,
        truncated: false,
        input_hash,
        vector: vec![value; backend.dim()],
    };
    write_embedding_cache(&fixture.snap, &backend.identity(), &[write([9; 16], 0.9)]).unwrap();
    write_embedding_cache(&fixture.snap, &backend.identity(), &[write(hash, 0.1)]).unwrap();
    write_embedding_cache(&fixture.snap, &backend.identity(), &[write(hash, 0.2)]).unwrap();
    let cached = fixture.cached_for(&backend.identity(), backend.dim());
    let row = &cached[&EMBEDDING_UNIT_ORDINAL_V1];
    assert_eq!(row.input_hash, hash, "the stale row was replaced");
    assert!(
        row.vector.iter().all(|x| *x == 0.1),
        "the first row of this content stays"
    );
}

#[test]
fn changed_source_keeps_cached_row_but_recomputes_on_prepare() {
    let source = "pub fn answer() -> i32 { 1 }";
    let changed_source = "pub fn answer() -> i32 { 2 }";
    let fixture = CacheFixture::new(source);
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    put_rendered_embeddings(&fixture, &backend, 0.1);

    let prepared_before =
        prepare_embeddings_for(&fixture.snap, &[fixture.node_id], &backend).unwrap();
    assert_eq!(prepared_before.resolved.len(), 1);
    assert_eq!(prepared_before.resolved[&fixture.node_id].len(), 2);
    assert_eq!(prepared_before.pending.len(), 0);

    fs::write(fixture.workspace_root.join("src/lib.rs"), changed_source).unwrap();

    let prepared_after =
        prepare_embeddings_for(&fixture.snap, &[fixture.node_id], &backend).unwrap();

    let expected_hash = rendered_input_hash(&fixture, &backend);
    // Body changed so Body is pending; signature did not change so Signature stays cached.
    assert_eq!(prepared_after.resolved.len(), 1);
    assert_eq!(prepared_after.resolved[&fixture.node_id].len(), 1);
    assert_eq!(
        prepared_after.resolved[&fixture.node_id][0].unit_kind,
        EmbeddingUnitKind::Signature
    );
    assert_eq!(prepared_after.pending.len(), 1);
    assert_eq!(prepared_after.missing_count, 1);
    assert_eq!(prepared_after.pending[0].input_hash, expected_hash);
    assert_eq!(prepared_after.pending[0].unit_kind, EmbeddingUnitKind::Body);
    assert_eq!(
        prepared_after.pending[0].unit_ordinal,
        EMBEDDING_UNIT_ORDINAL_V1
    );

    let cached = fixture.cached_for(&backend.identity(), backend.dim());
    assert_eq!(
        cached.len(),
        2,
        "cached rows should remain until recomputed"
    );
    assert!(cached.contains_key(&EMBEDDING_UNIT_ORDINAL_V1));
    assert!(cached.contains_key(&CALLABLE_SUMMARY_UNIT_ORDINAL));
}

/// Step 0a of `.plans/test-role-filter.md`: after a new graph id, an item whose embedded text did
/// not change gets its vector from the earlier snapshot, also under a new node id. The copy is
/// written into the new snapshot's own cache, so the next prepare is a plain cache hit.
#[test]
fn prepare_embeddings_for_carries_unchanged_items_over_a_new_graph_id() {
    let fixture = CacheFixture::new("pub fn carried() -> i32 { 3 }");
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let inputs = rendered_inputs(&fixture, &backend);
    let body_hash = inputs[0].input_hash;
    put_rendered_embeddings(&fixture, &backend, 0.25);

    let moved_id = test_node_id(7);
    let later = fixture.republish("graph-sim-cache-later", moved_id);
    let prepared = prepare_embeddings_for(&later, &[moved_id], &backend).unwrap();
    assert_eq!(prepared.carried_over, 2);
    assert_eq!(prepared.missing_count, 0);
    assert!(prepared.pending.is_empty());
    let units = &prepared.resolved[&moved_id];
    assert_eq!(units.len(), 2);
    assert!(units.iter().any(|unit| unit.input_hash == body_hash));
    assert!(
        units
            .iter()
            .all(|unit| unit.vector.iter().all(|value| *value == 0.25))
    );

    let again = prepare_embeddings_for(&later, &[moved_id], &backend).unwrap();
    assert_eq!(
        again.carried_over, 0,
        "the copy is now in the new snapshot's own cache"
    );
    assert_eq!(again.missing_count, 0);
    assert_eq!(again.resolved[&moved_id].len(), 2);
}

/// kNN fix 5.3 upgrade path: when an earlier snapshot cached only the callable's `Body` unit,
/// `prepare_embeddings_for` carries over `Body` untouched and marks only the new `Signature`
/// summary unit as pending.
#[test]
fn prepare_embeddings_for_carries_existing_body_and_queues_only_new_summary() {
    let fixture = CacheFixture::new("pub fn upgrade_target() -> i32 { 9 }");
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let body_hash = rendered_input_hash(&fixture, &backend);
    fixture.put_embedding(
        &backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.4; backend.dim()],
        body_hash,
        INPUT_POLICY_VERSION,
    );

    let later = fixture.republish("graph-sim-cache-53-upgrade", fixture.node_id);
    let prepared = prepare_embeddings_for(&later, &[fixture.node_id], &backend).unwrap();
    assert_eq!(prepared.total_requested, 2);
    assert_eq!(prepared.carried_over, 1);
    assert_eq!(prepared.missing_count, 1);
    assert_eq!(prepared.pending.len(), 1);
    assert_eq!(prepared.pending[0].unit_kind, EmbeddingUnitKind::Signature);
    assert_eq!(
        prepared.pending[0].unit_ordinal,
        CALLABLE_SUMMARY_UNIT_ORDINAL
    );
    assert_eq!(prepared.resolved[&fixture.node_id].len(), 1);
    assert_eq!(
        prepared.resolved[&fixture.node_id][0].unit_kind,
        EmbeddingUnitKind::Body
    );
    assert_eq!(prepared.resolved[&fixture.node_id][0].input_hash, body_hash);
}

/// A stored vector of another embedder version, or of another dimension, is never carried over.
#[test]
fn prepare_embeddings_for_never_carries_another_embedder_or_dimension() {
    let fixture = CacheFixture::new("pub fn guarded() -> i32 { 4 }");
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let hash = rendered_input_hash(&fixture, &backend);
    fixture.put_embedding(
        "emb;v=2;rt=other;model=other;dim=384",
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.5; backend.dim()],
        hash,
        INPUT_POLICY_VERSION,
    );
    fixture.put_embedding(
        &backend.identity(),
        EMBEDDING_UNIT_ORDINAL_V1,
        vec![0.5; backend.dim() + 1],
        hash,
        INPUT_POLICY_VERSION,
    );

    let item_id = test_node_id(8);
    let later = fixture.republish("graph-sim-cache-guarded", item_id);
    let prepared = prepare_embeddings_for(&later, &[item_id], &backend).unwrap();
    assert_eq!(prepared.carried_over, 0);
    assert_eq!(prepared.missing_count, 2);
    assert_eq!(prepared.pending.len(), 2);
}

/// An item whose text changed is embedded again: its new text hash has no stored vector.
#[test]
fn prepare_embeddings_for_embeds_a_changed_item_again_after_a_new_graph_id() {
    let fixture = CacheFixture::new("pub fn changed() -> i32 { 5 }");
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let old_hash = rendered_input_hash(&fixture, &backend);
    put_rendered_embeddings(&fixture, &backend, 0.5);

    fs::write(
        fixture.workspace_root.join("src/lib.rs"),
        "pub fn changed() -> i32 { 6 }",
    )
    .unwrap();
    let later = fixture.republish("graph-sim-cache-changed", fixture.node_id);
    let prepared = prepare_embeddings_for(&later, &[fixture.node_id], &backend).unwrap();
    // Signature did not change so it carries over; only the edited body is pending.
    assert_eq!(prepared.carried_over, 1);
    assert_eq!(prepared.missing_count, 1);
    assert_eq!(prepared.pending[0].unit_kind, EmbeddingUnitKind::Body);
    assert_ne!(prepared.pending[0].input_hash, old_hash);
}

/// Another workspace's store is never a source, also for the same text.
#[test]
fn prepare_embeddings_for_never_carries_from_another_workspace() {
    let source = "pub fn shared_text() -> i32 { 7 }";
    let first = CacheFixture::new(source);
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let hash = rendered_input_hash(&first, &backend);
    put_rendered_embeddings(&first, &backend, 0.5);

    let second = CacheFixture::new(source);
    assert_eq!(
        rendered_input_hash(&second, &backend),
        hash,
        "both workspaces embed the same text"
    );
    let prepared = prepare_embeddings_for(&second.snap, &[second.node_id], &backend).unwrap();
    assert_eq!(prepared.carried_over, 0);
    assert_eq!(prepared.missing_count, 2);
}
