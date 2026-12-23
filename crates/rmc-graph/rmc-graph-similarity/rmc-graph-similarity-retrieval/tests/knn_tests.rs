use super::*;
use crate::cache::{PendingEmbedding, ResolvedEmbedding};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{
    EMBEDDING_UNIT_ORDINAL_V1, ExtractionModel, ItemKind, Node, NodeId, NodeKind, workspace_hash,
};
use rmc_graph_store::{open_current, persist_complete_synthetic_model, test_graph_store};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, path::PathBuf};

static KNN_TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct KnnFixture {
    workspace_root: PathBuf,
    data_root: PathBuf,
    snap: OpenedSnapshot,
    node_ids: Vec<NodeId>,
}

impl Drop for KnnFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data_root);
        let _ = fs::remove_dir_all(&self.workspace_root);
    }
}

impl KnnFixture {
    fn new() -> Self {
        Self::with_item_qnames(&["crate::0", "crate::1", "crate::2"])
    }

    /// Two NodeIds share the seed qname; a third is a distinct neighbor.
    fn with_shared_seed_qname() -> Self {
        Self::with_item_qnames(&["crate::shared", "crate::shared", "crate::other"])
    }

    fn with_item_qnames(qnames: &[&str]) -> Self {
        assert_eq!(qnames.len(), 3, "fixture expects three item nodes");
        let workspace_root = temp_dir("rmc-graph-knn");
        let data_root = workspace_root.join("graphs");
        let source_path = workspace_root.join("src/lib.rs");
        fs::create_dir_all(source_path.parent().expect("source parent exists")).unwrap();
        let source = "fn a() { 1 }\nfn b() { 2 }\nfn c() { 3 }\n";
        fs::write(&source_path, source).unwrap();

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
                span: Some((0, source.len() as u32)),
                module_source_file: Some("src/lib.rs".to_string()),
                module_child_dir: Some("src".to_string()),
                visibility: Some("pub".to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        );
        let node_ids = vec![
            NodeId::from_components(&["workspace", "crate", "a"]),
            NodeId::from_components(&["workspace", "crate", "b"]),
            NodeId::from_components(&["workspace", "crate", "c"]),
        ];
        for (index, node_id) in node_ids.iter().copied().enumerate() {
            let span_start = index as u32 * 10;
            let span_end = span_start + 8;
            nodes.insert(
                node_id,
                Node {
                    id: node_id,
                    kind: NodeKind::Item,
                    display_name: format!("item_{index}"),
                    qualified_name: qnames[index].to_string(),
                    crate_id: Some(crate_id),
                    parent_id: Some(module_id),
                    item_kind: Some(ItemKind::Function),
                    file: Some("src/lib.rs".to_string()),
                    span: Some((span_start, span_end)),
                    module_source_file: None,
                    module_child_dir: None,
                    visibility: Some("pub".to_string()),
                    attributes: Vec::new(),
                    crate_target_kind: None,
                },
            );
        }

        let model = ExtractionModel {
            workspace_root: workspace_root.clone(),
            workspace_hash: workspace_hash(&workspace_root),
            workspace_id,
            nodes,
            bindings: Vec::new(),
            usages: Vec::new(),
            contains: std::iter::once((workspace_id, crate_id))
                .chain(std::iter::once((crate_id, module_id)))
                .chain(node_ids.iter().copied().map(|node_id| (module_id, node_id)))
                .collect(),
            signatures: Vec::new(),
            statics: Vec::new(),
            trait_implementation_sets: Vec::new(),
            semantic_facts: Default::default(),
        };
        let store = test_graph_store(&data_root, &workspace_root).unwrap();
        persist_complete_synthetic_model(&store, "graph-sim-knn-test", &model).unwrap();
        let snap = open_current(&store).unwrap().unwrap();

        Self {
            workspace_root,
            data_root,
            snap,
            node_ids,
        }
    }
}

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|instant| instant.as_nanos())
        .unwrap_or(0);
    let unique = KNN_TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut path = std::env::temp_dir();
    path.push(format!("{prefix}-{}-{}-{}", process::id(), nanos, unique));
    fs::create_dir_all(&path).unwrap();
    path
}

fn nid(byte: u8) -> NodeId {
    let mut data = [0u8; 32];
    data[0] = byte;
    NodeId::from_raw_bytes(data)
}

fn next_component(seed: &mut u64) -> f32 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let unit = ((*seed >> 32) as u32) as f32 / u32::MAX as f32;
    unit * 2.0 - 1.0
}

fn resolved_body(vector: Vec<f32>, input_hash: [u8; 16]) -> ResolvedEmbedding {
    ResolvedEmbedding {
        vector,
        input_hash,
        unit_kind: EmbeddingUnitKind::Body,
        unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
        split_part: 0,
        split_total: 1,
        truncated: false,
    }
}

fn pending_body(nid: NodeId, source: &str, input_hash: [u8; 16]) -> PendingEmbedding {
    PendingEmbedding {
        nid,
        unit_kind: EmbeddingUnitKind::Body,
        unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
        split_part: 0,
        split_total: 1,
        truncated: false,
        input_hash,
        source: source.to_string(),
    }
}

#[derive(Clone)]
struct OwnedScoringRow {
    node_id: NodeId,
    qualified_name: String,
    item_kind: Option<ItemKind>,
    file: String,
    span: (u32, u32),
    unit_key: ScoringUnitKey,
    vector: Vec<f32>,
    role: CodeRole,
}

impl OwnedScoringRow {
    fn as_borrowed(&self) -> CandidateForScoring<'_> {
        CandidateForScoring {
            node_id: self.node_id,
            qualified_name: self.qualified_name.as_str(),
            item_kind: self.item_kind,
            file: self.file.as_str(),
            span: self.span,
            unit_key: self.unit_key,
            vector: self.vector.as_slice(),
            role: self.role,
        }
    }
}

async fn score_rows(
    query_vector: Vec<f32>,
    top_k: usize,
    rows: Vec<OwnedScoringRow>,
) -> Result<Vec<NodeHit>, KnnError> {
    let borrowed: Vec<CandidateForScoring<'_>> =
        rows.iter().map(OwnedScoringRow::as_borrowed).collect();
    Ok(score_rows_for_query_borrowed(
        &query_vector,
        top_k,
        &borrowed,
    ))
}

async fn score_rows_against_query_vectors(
    query_vectors: Vec<Vec<f32>>,
    top_k: usize,
    rows: Vec<OwnedScoringRow>,
) -> Result<Vec<NodeHit>, KnnError> {
    let borrowed: Vec<CandidateForScoring<'_>> =
        rows.iter().map(OwnedScoringRow::as_borrowed).collect();
    Ok(score_rows_against_query_vectors_borrowed(
        &query_vectors,
        top_k,
        &borrowed,
    ))
}

fn scoring_row(node_id: NodeId, qualified_name: String, vector: Vec<f32>) -> OwnedScoringRow {
    scoring_row_with_unit(
        node_id,
        qualified_name,
        EmbeddingUnitKind::Body,
        EMBEDDING_UNIT_ORDINAL_V1,
        0,
        1,
        vector,
    )
}

fn scoring_row_with_unit(
    node_id: NodeId,
    qualified_name: String,
    unit_kind: EmbeddingUnitKind,
    unit_ordinal: u16,
    split_part: u16,
    split_total: u16,
    vector: Vec<f32>,
) -> OwnedScoringRow {
    OwnedScoringRow {
        node_id,
        qualified_name,
        item_kind: Some(ItemKind::Function),
        file: "src/lib.rs".to_string(),
        span: (0, 1),
        unit_key: ScoringUnitKey {
            unit_ordinal,
            unit_kind,
            split_part,
            split_total,
            truncated: false,
        },
        vector,
        role: CodeRole::Production,
    }
}

#[test]
fn collect_seed_nodes_applies_exclude_set() {
    let fixture = KnnFixture::new();
    let exclude: HashSet<NodeId> = [fixture.node_ids[1]].into_iter().collect();
    let opts = KnnOptions {
        top_k: 10,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: RoleFilter::ALL,
        snapshot_fresh: false,
    };
    let seeds = collect_seed_nodes(&fixture.snap, &opts, &exclude).unwrap();
    assert_eq!(seeds.len(), 2);
    assert!(seeds.iter().all(|(id, _)| *id != fixture.node_ids[1]));
}

#[test]
fn similar_to_candidate_list_drops_seed_qname() {
    // M-071: production helper drops multi-instance self after NodeId exclude.
    let fixture = KnnFixture::with_shared_seed_qname();
    let seed = fixture.node_ids[0];
    let twin = fixture.node_ids[1];
    let mut exclude: HashSet<NodeId> = HashSet::new();
    exclude.insert(seed);
    let opts = KnnOptions {
        top_k: 10,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: RoleFilter::ALL,
        snapshot_fresh: false,
    };
    let mut seeds = collect_seed_nodes(&fixture.snap, &opts, &exclude).unwrap();
    assert!(
        seeds.iter().any(|(id, _)| *id == twin),
        "fixture must surface a same-qname twin before self-qname filter"
    );
    exclude_self_qname_candidates(&fixture.snap, seed, &mut seeds).unwrap();
    assert!(
        seeds
            .iter()
            .all(|(id, n)| *id != seed && *id != twin && n.qualified_name != "crate::shared"),
        "seed qname and twin NodeId must not remain as neighbor candidates"
    );
}

fn cache_body_embeddings(
    fixture: &KnnFixture,
    backend: &EmbeddingBackend,
    vectors: &[(NodeId, Vec<f32>)],
) {
    cache_body_embeddings_on(&fixture.snap, backend, vectors);
}

pub(crate) fn cache_body_embeddings_on(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    vectors: &[(NodeId, Vec<f32>)],
) {
    let pairs: Vec<(NodeId, Vec<f32>, Vec<f32>)> = vectors
        .iter()
        .map(|(nid, vec)| (*nid, vec.clone(), vec.clone()))
        .collect();
    cache_callable_embeddings_on(snap, backend, &pairs);
}

fn cache_callable_embeddings(
    fixture: &KnnFixture,
    backend: &EmbeddingBackend,
    vectors: &[(NodeId, Vec<f32>, Vec<f32>)],
) {
    cache_callable_embeddings_on(&fixture.snap, backend, vectors);
}

fn cache_callable_embeddings_on(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    vectors: &[(NodeId, Vec<f32>, Vec<f32>)],
) {
    use crate::input::{CALLABLE_SUMMARY_UNIT_ORDINAL, EmbeddingRenderContext};
    use rmc_graph_model::{EmbeddingRecord, INPUT_POLICY_VERSION};

    let ctx = EmbeddingRenderContext::from_snapshot(snap, backend);
    let rtxn = snap.read_txn().unwrap();
    let version = backend.identity();
    let mut records = Vec::with_capacity(vectors.len() * 2);
    for (nid, body_vec, summary_vec) in vectors {
        let node = snap
            .node_by_id(&rtxn, *nid)
            .unwrap()
            .expect("node for embedding cache");
        let inputs = ctx.embedding_inputs(&rtxn, &node).unwrap();
        assert_eq!(
            inputs.len(),
            2,
            "expected body + summary units for fixture callable"
        );
        for input in &inputs {
            let vector = if input.unit_ordinal == CALLABLE_SUMMARY_UNIT_ORDINAL {
                summary_vec.clone()
            } else {
                body_vec.clone()
            };
            records.push((
                *nid,
                EmbeddingRecord {
                    input_hash: input.input_hash,
                    embedder_version: version.clone(),
                    input_policy_version: INPUT_POLICY_VERSION,
                    unit_kind: input.unit_kind,
                    unit_ordinal: input.unit_ordinal,
                    split_part: input.split_part,
                    split_total: input.split_total,
                    truncated: input.truncated,
                    vector,
                    generated_at_unix: 0,
                },
            ));
        }
    }
    drop(rtxn);
    snap.write_embeddings(&records).unwrap();
}

pub(crate) fn hotspot_vector(dim: usize, hotspot: usize) -> Vec<f32> {
    let mut vector = vec![0.0; dim];
    vector[hotspot] = 1.0;
    vector
}

#[tokio::test]
async fn similar_to_node_excludes_other_instances_of_seed_qname() {
    // E2E M-071: two NodeIds share seed qname; twin must not appear as a neighbor.
    let fixture = KnnFixture::with_shared_seed_qname();
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let dim = backend.dim();
    let seed = fixture.node_ids[0];
    let twin = fixture.node_ids[1];
    let other = fixture.node_ids[2];
    cache_body_embeddings(
        &fixture,
        &backend,
        &[
            (seed, hotspot_vector(dim, 0)),
            // Near-identical to seed so twin would rank first without self-qname filter.
            (twin, {
                let mut v = hotspot_vector(dim, 0);
                v[1] = 0.01;
                v
            }),
            (other, hotspot_vector(dim, 1)),
        ],
    );

    let opts = KnnOptions {
        top_k: 10,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: RoleFilter::ALL,
        snapshot_fresh: false,
    };
    let output = similar_to_node(&fixture.snap, &backend, None, seed, &opts)
        .await
        .unwrap();

    assert!(
        output.hits.iter().all(|hit| hit.node_id != seed),
        "seed NodeId must be excluded"
    );
    assert!(
        output.hits.iter().all(|hit| hit.node_id != twin),
        "same-qname twin must be excluded by production self-qname filter"
    );
    assert!(
        output.hits.iter().any(|hit| hit.node_id == other),
        "distinct-qname neighbor should remain"
    );
    assert!(
        output
            .hits
            .iter()
            .all(|hit| hit.qualified_name != "crate::shared"),
        "seed qname must not appear among hits"
    );
}

#[tokio::test]
async fn semantic_search_cached_only_with_top_k_zero_does_not_construct_embedder() {
    let fixture = KnnFixture::new();
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let opts = KnnOptions {
        top_k: 0,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: RoleFilter::ALL,
        snapshot_fresh: false,
    };

    let output = semantic_search(&fixture.snap, &backend, None, "query text", &opts)
        .await
        .unwrap();
    assert_eq!(output.hits.len(), 0);
}

#[tokio::test]
async fn resolve_embeddings_cached_only_never_requires_generator() {
    let fixture = KnnFixture::new();
    let mut resolved = HashMap::new();
    resolved.insert(
        fixture.node_ids[0],
        vec![resolved_body(vec![1.0, 0.0, 0.0], [1u8; 16])],
    );
    let prepared = PreparedEmbeddings {
        resolved,
        pending: vec![pending_body(fixture.node_ids[1], "fn b() { 2 }", [2u8; 16])],
        embedder_version: "test-embedder".to_string(),
        total_requested: 2,
        missing_count: 1,
        carried_over: 0,
    };

    let (embeddings, embedded_candidates, gated_to_cached_only) =
        resolve_embeddings(&fixture.snap, prepared, None, &MissingPolicy::CachedOnly)
            .await
            .unwrap();

    assert_eq!(embedded_candidates, 0);
    assert!(!gated_to_cached_only);
    assert_eq!(embeddings.len(), 1);
    assert!(embeddings.contains_key(&fixture.node_ids[0]));
}

#[tokio::test]
async fn score_rows_orders_hits_by_score_and_node_id_tie_break() {
    let rows = vec![
        scoring_row(nid(1), "one".to_string(), vec![1.0, 0.0, 0.0]),
        scoring_row(nid(3), "three".to_string(), vec![0.5, 0.5, 0.0]),
        scoring_row(nid(2), "two".to_string(), vec![1.0, 0.0, 0.0]),
    ];
    let hits = score_rows(vec![1.0, 0.0, 0.0], 2, rows).await.unwrap();

    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].node_id, nid(2));
    assert_eq!(hits[1].node_id, nid(1));
}

#[tokio::test]
async fn score_rows_dedupes_duplicate_qualified_names_before_top_k() {
    // Two node ids share qname "dup"; a third distinct qname must fill top_k
    // rather than the second "dup" instance consuming a slot.
    let rows = vec![
        scoring_row(nid(1), "dup".to_string(), vec![1.0, 0.0, 0.0]),
        scoring_row(nid(2), "dup".to_string(), vec![0.99, 0.01, 0.0]),
        scoring_row(nid(3), "other".to_string(), vec![0.5, 0.5, 0.0]),
    ];
    let hits = score_rows(vec![1.0, 0.0, 0.0], 2, rows).await.unwrap();

    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].qualified_name, "dup");
    assert_eq!(hits[0].node_id, nid(1), "keeps best-scoring instance");
    assert_eq!(hits[1].qualified_name, "other");
    assert!(
        hits.iter().filter(|h| h.qualified_name == "dup").count() == 1,
        "duplicate qname must not occupy two neighbor slots"
    );
}

#[tokio::test]
async fn score_rows_aggregates_multiple_units_per_node_with_maxp() {
    let rows = vec![
        scoring_row_with_unit(
            nid(1),
            "one".to_string(),
            EmbeddingUnitKind::SplitBody,
            0,
            0,
            2,
            vec![0.0, 1.0, 0.0],
        ),
        scoring_row_with_unit(
            nid(1),
            "one".to_string(),
            EmbeddingUnitKind::SplitBody,
            1,
            1,
            2,
            vec![1.0, 0.0, 0.0],
        ),
        scoring_row(nid(2), "two".to_string(), vec![0.8, 0.2, 0.0]),
    ];

    let hits = score_rows(vec![1.0, 0.0, 0.0], 10, rows).await.unwrap();

    assert_eq!(hits.len(), 2, "split units collapse to one NodeHit");
    assert_eq!(hits[0].node_id, nid(1));
    assert_eq!(hits[0].score, 1.0);
    assert_eq!(hits[1].node_id, nid(2));
}

/// A NaN component gives no finite cosine; the row is dropped, not ranked
/// first. Equal scores keep a stable order.
#[tokio::test]
async fn score_rows_drop_non_finite_scores_and_keep_ties_stable() {
    let rows = vec![
        scoring_row(nid(1), "nan".to_string(), vec![f32::NAN, 0.0, 0.0]),
        scoring_row(nid(2), "tie_a".to_string(), vec![1.0, 0.0, 0.0]),
        scoring_row(nid(3), "tie_b".to_string(), vec![1.0, 0.0, 0.0]),
        scoring_row(nid(4), "inf".to_string(), vec![f32::INFINITY, 1.0, 0.0]),
    ];

    let first = score_rows(vec![1.0, 0.0, 0.0], 10, rows.clone())
        .await
        .unwrap();
    let second = score_rows(vec![1.0, 0.0, 0.0], 10, rows).await.unwrap();

    let names: Vec<&str> = first
        .iter()
        .map(|hit| hit.qualified_name.as_str())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(
        names.iter().all(|name| name.starts_with("tie_")),
        "{names:?}"
    );
    assert!(first.iter().all(|hit| hit.score.is_finite()));
    let again: Vec<&str> = second
        .iter()
        .map(|hit| hit.qualified_name.as_str())
        .collect();
    assert_eq!(names, again, "equal scores give the same order every run");
}

#[tokio::test]
async fn score_rows_against_query_vectors_uses_all_seed_units() {
    let rows = vec![
        scoring_row(nid(1), "one".to_string(), vec![0.0, 1.0, 0.0]),
        scoring_row(nid(2), "two".to_string(), vec![0.7, 0.3, 0.0]),
    ];
    let query_vectors = vec![vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]];

    let hits = score_rows_against_query_vectors(query_vectors, 10, rows)
        .await
        .unwrap();

    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].node_id, nid(1));
    assert_eq!(hits[0].score, 1.0);
}

#[tokio::test]
async fn score_rows_matches_naive_full_sort_for_many_vectors() {
    let top_k = 17;
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let query: Vec<f32> = (0..8).map(|_| next_component(&mut seed)).collect();
    let rows: Vec<OwnedScoringRow> = (0..64)
        .map(|index| {
            scoring_row(
                nid(index as u8),
                format!("node::{index}"),
                (0..8).map(|_| next_component(&mut seed)).collect(),
            )
        })
        .collect();

    let mut expected: Vec<(f32, NodeId)> = rows
        .iter()
        .map(|row| (cosine(&query, &row.vector), row.node_id))
        .collect();
    expected.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.as_bytes().cmp(a.1.as_bytes()))
    });
    expected.truncate(top_k);

    let hits = score_rows(query, top_k, rows).await.unwrap();

    assert_eq!(hits.len(), top_k);
    for (hit, (expected_score, expected_id)) in hits.iter().zip(expected) {
        assert_eq!(hit.node_id, expected_id);
        assert!((hit.score - expected_score).abs() < 1e-6);
    }
}

use crate::role_fixture;

fn candidate_names(candidates: &SimilaritySeedEnumeration) -> Vec<String> {
    let mut names: Vec<String> = candidates
        .seeds
        .iter()
        .map(|(_, node)| node.qualified_name.clone())
        .collect();
    names.sort();
    names
}

fn role_options(roles: RoleFilter) -> KnnOptions {
    KnnOptions {
        top_k: 10,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles,
        snapshot_fresh: false,
    }
}

#[test]
fn knn_candidates_follow_the_role_filter_and_count_what_it_removes() {
    use role_fixture::*;
    let fixture = RoleFixture::new();
    let snap = &fixture.snapshot;
    let candidates =
        collect_candidates(snap, &role_options(RoleFilter::PRODUCTION), &HashSet::new()).unwrap();
    assert_eq!(candidate_names(&candidates), names(&[PRODUCTION_ITEMS]));
    assert_eq!(
        candidates.excluded_by_role.total(),
        TEST_ITEMS.len() + TEST_SUPPORT_ITEMS.len() + EXAMPLE_BENCH_ITEMS.len()
    );
    assert_eq!(candidates.unknown_role_items, 1);
    let all = collect_candidates(snap, &role_options(RoleFilter::ALL), &HashSet::new()).unwrap();
    assert_eq!(
        candidate_names(&all),
        names(&[
            PRODUCTION_ITEMS,
            TEST_ITEMS,
            TEST_SUPPORT_ITEMS,
            EXAMPLE_BENCH_ITEMS
        ])
    );
    assert_eq!(all.excluded_by_role.total(), 0);
}

#[test]
fn excluding_the_representative_removes_every_copy_of_the_seed_item() {
    let fixture = role_fixture::RoleFixture::new();
    let snap = &fixture.snapshot;
    let rtxn = snap.read_txn().unwrap();
    let copies: Vec<NodeId> = snap
        .lookup_all_by_qualified_name("app::prod")
        .unwrap()
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Item)
        .map(|(id, _)| id)
        .collect();
    assert!(
        copies.len() >= 2,
        "app::prod needs a lib and a lib-test copy"
    );
    // A seed given by its lib-test copy: `similar_to_node` excludes the representative too.
    let test_copy = copies
        .iter()
        .copied()
        .find(|id| {
            snap.node_by_id(&rtxn, *id)
                .unwrap()
                .and_then(|node| node.crate_id)
                .and_then(|krate| snap.node_by_id(&rtxn, krate).unwrap())
                .and_then(|krate| krate.crate_target_kind)
                .as_deref()
                == Some("test")
        })
        .expect("a lib-test copy of app::prod");
    let map = RoleMap::for_snapshot(snap).unwrap();
    let exclude: HashSet<NodeId> = [test_copy, map.representative(test_copy)].into();
    let candidates = collect_candidates(snap, &role_options(RoleFilter::ALL), &exclude).unwrap();
    assert!(
        !candidate_names(&candidates).contains(&"app::prod".to_owned()),
        "a copy of the seed item stayed a candidate"
    );
}

/// An in-memory [`QueryVectorCache`] keyed exactly like the artifact one.
#[derive(Default)]
pub(crate) struct MemoryQueryVectors(std::sync::Mutex<HashMap<(String, String), Vec<f32>>>);

impl QueryVectorCache for MemoryQueryVectors {
    fn load(&self, embedder_identity: &str, query: &str) -> Option<Vec<f32>> {
        let key = (embedder_identity.to_owned(), query.to_owned());
        self.0.lock().unwrap().get(&key).cloned()
    }
    fn store(&self, embedder_identity: &str, query: &str, vector: &[f32]) {
        let key = (embedder_identity.to_owned(), query.to_owned());
        self.0.lock().unwrap().insert(key, vector.to_vec());
    }
}

/// Three items with orthogonal vectors; item `b` matches hotspot 1.
fn fixture_with_three_vectors(backend: &EmbeddingBackend) -> KnnFixture {
    let fixture = KnnFixture::new();
    let dim = backend.dim();
    let ids = fixture.node_ids.clone();
    let vectors: Vec<_> = (0..3).map(|i| (ids[i], hotspot_vector(dim, i))).collect();
    cache_body_embeddings(&fixture, backend, &vectors);
    fixture
}

#[tokio::test]
async fn a_cached_query_vector_answers_with_no_generator_and_no_provider_call() {
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let fixture = fixture_with_three_vectors(&backend);
    let cache = MemoryQueryVectors::default();
    cache.store(
        &backend.identity(),
        "query text",
        &hotspot_vector(backend.dim(), 1),
    );
    // No generator at all: a hit cannot reach a provider.
    let output = semantic_search_cached(
        &fixture.snap,
        &backend,
        None,
        "query text",
        &role_options(RoleFilter::ALL),
        Some(&cache),
    )
    .await
    .unwrap();
    assert_eq!(output.stats.query_vector, QueryVectorSource::Cached);
    assert_eq!(
        output.hits.first().map(|hit| hit.node_id),
        Some(fixture.node_ids[1])
    );
}

#[tokio::test]
async fn a_vector_of_another_embedder_or_dimension_misses() {
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let other = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    assert_ne!(backend.identity(), other.identity());
    let fixture = fixture_with_three_vectors(&backend);
    let wrong_model = MemoryQueryVectors::default();
    wrong_model.store(
        &other.identity(),
        "query text",
        &hotspot_vector(backend.dim(), 1),
    );
    let wrong_dim = MemoryQueryVectors::default();
    wrong_dim.store(&backend.identity(), "query text", &[1.0, 0.0]);
    for cache in [&wrong_model, &wrong_dim] {
        // A miss needs the embedder, and none is given: the search must ask for one.
        let error = semantic_search_cached(
            &fixture.snap,
            &backend,
            None,
            "query text",
            &role_options(RoleFilter::ALL),
            Some(cache as &dyn QueryVectorCache),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, KnnError::EmbeddingGeneratorRequired { .. }),
            "{error}"
        );
    }
}

#[tokio::test]
async fn semantic_search_uses_callable_summary_unit_to_lift_short_helper_above_long_body() {
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let dim = backend.dim();
    let fixture = KnnFixture::new();
    let short_helper = fixture.node_ids[0];
    let long_handler = fixture.node_ids[1];
    let unrelated = fixture.node_ids[2];

    let query = hotspot_vector(dim, 0);
    // Long handler has moderate body match (0.6) and orthogonal summary.
    let mut long_body = vec![0.0; dim];
    long_body[0] = 0.6;
    long_body[1] = 0.8;
    // Short helper has weak body match (0.2) but exact summary match (1.0).
    let mut weak_body = vec![0.0; dim];
    weak_body[0] = 0.2;
    weak_body[2] = 0.98;

    cache_callable_embeddings(
        &fixture,
        &backend,
        &[
            (short_helper, weak_body, query.clone()),
            (long_handler, long_body, hotspot_vector(dim, 3)),
            (unrelated, hotspot_vector(dim, 4), hotspot_vector(dim, 5)),
        ],
    );

    let cache = MemoryQueryVectors::default();
    cache.store(&backend.identity(), "find short helper", &query);

    let output = semantic_search_cached(
        &fixture.snap,
        &backend,
        None,
        "find short helper",
        &role_options(RoleFilter::ALL),
        Some(&cache),
    )
    .await
    .unwrap();

    assert_eq!(output.stats.scored_items, 3);
    assert_eq!(output.hits[0].node_id, short_helper);
    assert_eq!(output.hits[1].node_id, long_handler);
    assert!(output.hits[0].score > output.hits[1].score);
}

#[tokio::test]
async fn similar_to_node_scores_callables_by_body_units_not_summary_boilerplate() {
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let dim = backend.dim();
    let fixture = KnnFixture::new();
    let anchor = fixture.node_ids[0];
    let same_body = fixture.node_ids[1];
    let same_signature_only = fixture.node_ids[2];

    let body_match = {
        let mut v = hotspot_vector(dim, 0);
        v[1] = 0.1;
        v
    };

    cache_callable_embeddings(
        &fixture,
        &backend,
        &[
            // Anchor: body on dim 0, summary on dim 5.
            (anchor, hotspot_vector(dim, 0), hotspot_vector(dim, 5)),
            // Real copy: near-identical body (dim 0), unrelated summary (dim 6).
            (same_body, body_match, hotspot_vector(dim, 6)),
            // Boilerplate trap: unrelated body (dim 2), IDENTICAL summary (dim 5).
            (
                same_signature_only,
                hotspot_vector(dim, 2),
                hotspot_vector(dim, 5),
            ),
        ],
    );

    let output = similar_to_node(
        &fixture.snap,
        &backend,
        None,
        anchor,
        &role_options(RoleFilter::ALL),
    )
    .await
    .unwrap();

    assert_eq!(output.stats.scored_items, 2);
    assert_eq!(output.hits[0].node_id, same_body);
    assert_eq!(output.hits[1].node_id, same_signature_only);
    assert!(
        output.hits[0].score > 0.99 && output.hits[1].score < 0.01,
        "identical signature unit must not inflate code-to-code similarity: {:?}",
        output.hits
    );
}

#[tokio::test]
async fn score_rows_aligns_shifted_summary_scale_and_keeps_non_callables_raw() {
    use crate::input::CALLABLE_SUMMARY_UNIT_ORDINAL;

    // Construct 10 dual-unit callables where summary cosines sit systematically below body
    // cosines with narrower variance (modeling asymmetric query-to-summary vs query-to-body
    // score distributions), plus one non-callable `Signature` item.
    // Query vector is [1, 0]. A unit vector [c, sqrt(1 - c^2)] has exact cosine `c`.
    let vec_for_cos = |c: f32| vec![c, (1.0 - c * c).max(0.0).sqrt()];

    // (id_byte, name, body_cos, summary_cos)
    let callables: &[(u8, &str, f32, f32)] = &[
        (1, "crate::long_handler", 0.25, -0.18),
        (2, "crate::short_helper", 0.14, 0.04),
        (3, "crate::bg_0", -0.15, -0.16),
        (4, "crate::bg_1", -0.18, -0.17),
        (5, "crate::bg_2", -0.14, -0.15),
        (6, "crate::bg_3", -0.20, -0.18),
        (7, "crate::bg_4", -0.16, -0.16),
        (8, "crate::bg_5", -0.12, -0.14),
        (9, "crate::bg_6", -0.17, -0.17),
        (10, "crate::bg_7", -0.19, -0.18),
    ];

    let mut rows = Vec::new();
    for &(id, name, body_cos, summary_cos) in callables {
        rows.push(scoring_row(
            nid(id),
            name.to_string(),
            vec_for_cos(body_cos),
        ));
        rows.push(scoring_row_with_unit(
            nid(id),
            name.to_string(),
            EmbeddingUnitKind::Signature,
            CALLABLE_SUMMARY_UNIT_ORDINAL,
            0,
            1,
            vec_for_cos(summary_cos),
        ));
    }
    // Non-callable item with only a Signature unit: keeps its raw cosine (0.05) without
    // receiving callable summary scale amplification.
    let mut non_callable = scoring_row_with_unit(
        nid(20),
        "crate::SOME_CONST".to_string(),
        EmbeddingUnitKind::Signature,
        EMBEDDING_UNIT_ORDINAL_V1,
        0,
        1,
        vec_for_cos(0.05),
    );
    non_callable.item_kind = Some(ItemKind::Const);
    rows.push(non_callable);

    let hits = score_rows(vec![1.0, 0.0], 10, rows).await.unwrap();
    assert_eq!(hits[0].qualified_name, "crate::short_helper");
    assert!(
        hits[0].score > 0.15,
        "aligned summary lifts short_helper cleanly into the positive body cosine scale: {:?}",
        hits[0]
    );
    let const_hit = hits
        .iter()
        .find(|hit| hit.qualified_name == "crate::SOME_CONST")
        .expect("non-callable hit present");
    assert!(
        (const_hit.score - 0.05).abs() < 1e-5,
        "non-callable must retain its raw cosine score: {}",
        const_hit.score
    );
}

#[test]
fn validate_and_cache_query_vector_rejects_wrong_dim_and_non_finite_before_store() {
    let backend = EmbeddingBackend::from_profile_name("openrouter-voyage-code-4").unwrap();
    let cache = MemoizedQueryVectorCache::new(MemoryQueryVectors::default());

    let bad_dim = validate_and_cache_query_vector(&backend, "q", vec![1.0, 0.0], Some(&cache));
    assert!(matches!(
        bad_dim,
        Err(KnnError::InvalidQueryEmbeddingDimension {
            expected,
            actual: 2
        }) if expected == backend.dim()
    ));

    for bad_value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut vector = hotspot_vector(backend.dim(), 0);
        vector[0] = bad_value;
        let err = validate_and_cache_query_vector(&backend, "q", vector, Some(&cache));
        assert!(matches!(err, Err(KnnError::NonFiniteQueryEmbedding)));
    }
    assert!(
        cache.load(&backend.identity(), "q").is_none(),
        "invalid provider vectors must never be stored in QueryVectorCache"
    );

    let good = hotspot_vector(backend.dim(), 1);
    let stored = validate_and_cache_query_vector(&backend, "q", good.clone(), Some(&cache))
        .expect("valid query vector passes validation");
    assert_eq!(stored, good);
    assert_eq!(cache.load(&backend.identity(), "q"), Some(good));
}

struct StreamingParityFixture {
    workspace_root: PathBuf,
    embeddings_db_path: PathBuf,
    snap: OpenedSnapshot,
    items: Vec<(NodeId, &'static str)>,
}

impl Drop for StreamingParityFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.workspace_root);
    }
}

impl StreamingParityFixture {
    fn new(spec: &[(&'static str, &'static str, ItemKind, String)]) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = KNN_TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|dir| dir.join("Cargo.lock").is_file())
            .unwrap()
            .join("target/test-data");
        let workspace_root = base.join(format!("rmc-knn-stream-{}-{nanos}-{seq}", process::id()));
        let data_root = workspace_root.join("graphs");
        fs::create_dir_all(workspace_root.join("src")).unwrap();

        let ws_id = NodeId::from_components(&["ws"]);
        let crate_id = NodeId::from_components(&["ws", "crate"]);
        let mod_id = NodeId::from_components(&["ws", "crate", "mod"]);
        let make = |id, kind, name: &str, parent| Node {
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
            visibility: Some("pub".into()),
            attributes: Vec::new(),
            crate_target_kind: None,
        };
        let mut krate = make(crate_id, NodeKind::Crate, "crate", Some(ws_id));
        krate.crate_target_kind = Some("lib".into());
        fs::write(workspace_root.join("src/lib.rs"), "").unwrap();
        let mut module = make(mod_id, NodeKind::Module, "crate", Some(crate_id));
        module.file = Some("src/lib.rs".into());
        module.span = Some((0, 0));
        module.module_source_file = Some("src/lib.rs".into());
        module.module_child_dir = Some("src".into());
        let mut nodes = BTreeMap::from([
            (ws_id, make(ws_id, NodeKind::Workspace, "ws", None)),
            (crate_id, krate),
            (mod_id, module),
        ]);
        let mut contains = vec![(ws_id, crate_id), (crate_id, mod_id)];
        let mut items = Vec::with_capacity(spec.len());

        for (index, (file, qname, item_kind, content)) in spec.iter().enumerate() {
            let path = workspace_root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            let parent_mod = if *file == "src/lib.rs" {
                mod_id
            } else {
                let mid = NodeId::from_components(&["ws", "crate", &format!("m_{index}")]);
                let mut m = make(
                    mid,
                    NodeKind::Module,
                    &format!("crate::m_{index}"),
                    Some(mod_id),
                );
                m.file = Some((*file).to_owned());
                m.span = Some((0, content.len() as u32));
                m.module_source_file = Some((*file).to_owned());
                m.module_child_dir = Some("src".into());
                nodes.insert(mid, m);
                contains.push((mod_id, mid));
                mid
            };
            let id = NodeId::from_components(&["ws", "crate", &format!("n_{index}")]);
            let mut item = make(id, NodeKind::Item, qname, Some(parent_mod));
            item.item_kind = Some(*item_kind);
            item.file = Some((*file).to_owned());
            item.span = Some((0, content.len() as u32));
            nodes.insert(id, item);
            contains.push((parent_mod, id));
            items.push((id, *qname));
        }

        let model = ExtractionModel {
            workspace_root: workspace_root.clone(),
            workspace_hash: workspace_hash(&workspace_root),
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
        let store = test_graph_store(&data_root, &workspace_root).unwrap();
        persist_complete_synthetic_model(&store, "knn-stream-parity-fp", &model).unwrap();
        let snap = open_current(&store).unwrap().unwrap();
        let embeddings_db_path = data_root.join(
            store
                .embeddings_database(snap.graph_id())
                .unwrap()
                .to_path_buf(),
        );
        Self {
            workspace_root,
            embeddings_db_path,
            snap,
            items,
        }
    }

    fn settle_embeddings_db(&self) {
        let settled = SystemTime::now() - std::time::Duration::from_secs(10);
        fs::OpenOptions::new()
            .write(true)
            .open(&self.embeddings_db_path)
            .unwrap()
            .set_modified(settled)
            .unwrap();
    }
}

fn assert_hits_bit_exact(actual: &[NodeHit], expected: &[NodeHit], label: &str) {
    assert_eq!(actual.len(), expected.len(), "{label}: hit len mismatch");
    for (i, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(a.node_id, e.node_id, "{label}[{i}]: node_id");
        assert_eq!(a.qualified_name, e.qualified_name, "{label}[{i}]: qname");
        assert_eq!(a.item_kind, e.item_kind, "{label}[{i}]: item_kind");
        assert_eq!(a.file, e.file, "{label}[{i}]: file");
        assert_eq!(a.span, e.span, "{label}[{i}]: span");
        assert_eq!(a.role, e.role, "{label}[{i}]: role");
        assert_eq!(
            a.score.to_bits(),
            e.score.to_bits(),
            "{label}[{i}]: score bit mismatch ({} vs {})",
            a.score,
            e.score
        );
    }
}

#[tokio::test]
async fn streaming_knn_matches_materialized_scoring_across_splits_stale_nan_and_ties() {
    use crate::cache::prepare_embeddings_for;
    use crate::input::{CALLABLE_SUMMARY_UNIT_ORDINAL, EmbeddingRenderContext};
    use rmc_graph_model::{EmbeddingRecord, INPUT_POLICY_VERSION};

    let long_fn = format!(
        "pub fn split_fn() {{\n{}}}\n",
        "    let v = 1 + 2;\n".repeat(120)
    );
    let mut spec: Vec<(&'static str, &'static str, ItemKind, String)> = vec![
        (
            "src/c0.rs",
            "crate::c0",
            ItemKind::Function,
            "pub fn c0() { 0 }".into(),
        ),
        (
            "src/c1.rs",
            "crate::c1",
            ItemKind::Function,
            "pub fn c1() { 1 }".into(),
        ),
        (
            "src/c2.rs",
            "crate::c2",
            ItemKind::Function,
            "pub fn c2() { 2 }".into(),
        ),
        (
            "src/c3.rs",
            "crate::c3",
            ItemKind::Function,
            "pub fn c3() { 3 }".into(),
        ),
        (
            "src/c4.rs",
            "crate::c4",
            ItemKind::Function,
            "pub fn c4() { 4 }".into(),
        ),
        (
            "src/c5.rs",
            "crate::c5",
            ItemKind::Function,
            "pub fn c5() { 5 }".into(),
        ),
        (
            "src/c6.rs",
            "crate::c6",
            ItemKind::Function,
            "pub fn c6() { 6 }".into(),
        ),
        (
            "src/c7.rs",
            "crate::c7",
            ItemKind::Function,
            "pub fn c7() { 7 }".into(),
        ),
        (
            "src/tie_a.rs",
            "crate::tie_a",
            ItemKind::Function,
            "pub fn tie_a() { 8 }".into(),
        ),
        (
            "src/tie_b.rs",
            "crate::tie_b",
            ItemKind::Function,
            "pub fn tie_b() { 9 }".into(),
        ),
        (
            "src/dup_1.rs",
            "crate::dup",
            ItemKind::Function,
            "pub fn dup1() { 10 }".into(),
        ),
        (
            "src/dup_2.rs",
            "crate::dup",
            ItemKind::Function,
            "pub fn dup2() { 11 }".into(),
        ),
        (
            "src/split.rs",
            "crate::split_fn",
            ItemKind::Function,
            long_fn,
        ),
        (
            "src/stale.rs",
            "crate::stale_fn",
            ItemKind::Function,
            "pub fn stale_fn() { 13 }".into(),
        ),
        (
            "src/nan.rs",
            "crate::nan_fn",
            ItemKind::Function,
            "pub fn nan_fn() { 14 }".into(),
        ),
        (
            "src/konst.rs",
            "crate::KONST",
            ItemKind::Const,
            "pub const KONST: u32 = 15;".into(),
        ),
    ];
    let fx = StreamingParityFixture::new(&spec);
    spec.clear();

    let mut backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    backend.max_len = 64;
    let dim = backend.dim();
    let vec_cos = |c: f32| {
        let mut v = vec![0.0_f32; dim];
        v[0] = c;
        v[1] = (1.0 - c * c).max(0.0).sqrt();
        v
    };

    let rtxn = fx.snap.read_txn().unwrap();
    let ctx = EmbeddingRenderContext::from_snapshot(&fx.snap, &backend);
    let mut records = Vec::new();
    for (idx, &(nid, _)) in fx.items.iter().enumerate() {
        let node = fx.snap.node_by_id(&rtxn, nid).unwrap().unwrap();
        let inputs = ctx.embedding_inputs(&rtxn, &node).unwrap();
        for inp in &inputs {
            let (hash, policy, vec) = match idx {
                0..=7 => {
                    let body_c = 0.20 + idx as f32 * 0.05;
                    let sum_c = -0.15 + idx as f32 * 0.04;
                    let c = if inp.unit_ordinal == CALLABLE_SUMMARY_UNIT_ORDINAL {
                        sum_c
                    } else {
                        body_c
                    };
                    (inp.input_hash, INPUT_POLICY_VERSION, vec_cos(c))
                }
                8 | 9 => (inp.input_hash, INPUT_POLICY_VERSION, vec_cos(0.75)),
                10 => (inp.input_hash, INPUT_POLICY_VERSION, vec_cos(0.92)),
                11 => (inp.input_hash, INPUT_POLICY_VERSION, vec_cos(0.90)),
                // Partial split: keep only split_part 0 and 1, leave later parts & summary missing.
                12 => {
                    if inp.unit_kind == EmbeddingUnitKind::SplitBody && inp.split_part < 2 {
                        let c = if inp.split_part == 0 { 0.30 } else { 0.85 };
                        (inp.input_hash, INPUT_POLICY_VERSION, vec_cos(c))
                    } else {
                        continue;
                    }
                }
                // Stale hash on body, wrong policy version on summary.
                13 => {
                    if inp.unit_ordinal == CALLABLE_SUMMARY_UNIT_ORDINAL {
                        (inp.input_hash, INPUT_POLICY_VERSION + 1, vec_cos(0.99))
                    } else {
                        ([0xee; 16], INPUT_POLICY_VERSION, vec_cos(0.99))
                    }
                }
                // NaN component in body vector.
                14 => {
                    let mut v = vec_cos(0.95);
                    v[0] = f32::NAN;
                    (inp.input_hash, INPUT_POLICY_VERSION, v)
                }
                // Non-callable const.
                _ => (inp.input_hash, INPUT_POLICY_VERSION, vec_cos(0.60)),
            };
            records.push((
                nid,
                EmbeddingRecord {
                    input_hash: hash,
                    embedder_version: backend.identity(),
                    input_policy_version: policy,
                    unit_kind: inp.unit_kind,
                    unit_ordinal: inp.unit_ordinal,
                    split_part: inp.split_part,
                    split_total: inp.split_total,
                    truncated: inp.truncated,
                    vector: vec,
                    generated_at_unix: 0,
                },
            ));
        }
    }
    drop(rtxn);
    fx.snap.write_embeddings(&records).unwrap();
    fx.settle_embeddings_db();

    let query_vec = hotspot_vector(dim, 0);
    let qcache = MemoryQueryVectors::default();
    qcache.store(&backend.identity(), "parity query", &query_vec);

    // Reference materialized semantic_search scoring via `prepare_embeddings_for` + borrowed rows.
    let base_opts = KnnOptions {
        top_k: 9,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: RoleFilter::ALL,
        snapshot_fresh: false,
    };
    let cands = collect_candidates(&fx.snap, &base_opts, &HashSet::new()).unwrap();
    let seed_ids: Vec<NodeId> = cands.seeds.iter().map(|(id, _)| *id).collect();
    let prepared = prepare_embeddings_for(&fx.snap, &seed_ids, &backend).unwrap();
    let (rows, expected_scored_items) =
        make_scoring_rows(&cands.seeds, &prepared.resolved, &cands.roles, false);
    let expected_hits = score_rows_for_query_borrowed(&query_vec, base_opts.top_k, &rows);
    let expected_cached: usize = prepared.resolved.values().map(Vec::len).sum();

    for snapshot_fresh in [false, true, true] {
        let opts = KnnOptions {
            top_k: base_opts.top_k,
            missing_policy: MissingPolicy::CachedOnly,
            exclude: Vec::new(),
            crate_filter: None,
            kind_filter: None,
            roles: RoleFilter::ALL,
            snapshot_fresh,
        };
        let out = semantic_search_cached(
            &fx.snap,
            &backend,
            None,
            "parity query",
            &opts,
            Some(&qcache),
        )
        .await
        .unwrap();
        assert_hits_bit_exact(&out.hits, &expected_hits, "semantic_search_cached");
        assert_eq!(out.stats.total_candidates, prepared.total_requested);
        assert_eq!(out.stats.cached_candidates, expected_cached);
        assert_eq!(out.stats.missing_candidates, prepared.missing_count);
        assert_eq!(out.stats.embedded_candidates, 0);
        assert_eq!(out.stats.scored_items, expected_scored_items);
        assert!(!out.stats.gated_to_cached_only);
        assert_eq!(out.stats.query_vector, QueryVectorSource::Cached);
    }

    // Reference materialized `similar_to_node` scoring for anchor item 0.
    let anchor = fx.items[0].0;
    let role_map = RoleMap::for_snapshot(&fx.snap).unwrap();
    let mut excl = HashSet::from([anchor, role_map.representative(anchor)]);
    let mut sim_cands = collect_candidates(&fx.snap, &base_opts, &excl).unwrap();
    excl.clear();
    exclude_self_qname_candidates(&fx.snap, anchor, &mut sim_cands.seeds).unwrap();
    let mut sim_ids: Vec<NodeId> = sim_cands.seeds.iter().map(|(id, _)| *id).collect();
    if !sim_ids.contains(&anchor) {
        sim_ids.push(anchor);
    }
    let sim_prep = prepare_embeddings_for(&fx.snap, &sim_ids, &backend).unwrap();
    let (sim_rows, sim_expected_scored) =
        make_scoring_rows(&sim_cands.seeds, &sim_prep.resolved, &sim_cands.roles, true);
    let anchor_vecs: Vec<Vec<f32>> = code_similarity_units(&sim_prep.resolved[&anchor])
        .into_iter()
        .map(|u| u.vector.clone())
        .collect();
    let sim_expected_hits =
        score_rows_against_query_vectors_borrowed(&anchor_vecs, base_opts.top_k, &sim_rows);
    let sim_expected_cached: usize = sim_prep.resolved.values().map(Vec::len).sum();

    for snapshot_fresh in [false, true, true] {
        let opts = KnnOptions {
            top_k: base_opts.top_k,
            missing_policy: MissingPolicy::CachedOnly,
            exclude: Vec::new(),
            crate_filter: None,
            kind_filter: None,
            roles: RoleFilter::ALL,
            snapshot_fresh,
        };
        let out = similar_to_node(&fx.snap, &backend, None, anchor, &opts)
            .await
            .unwrap();
        assert_hits_bit_exact(&out.hits, &sim_expected_hits, "similar_to_node");
        assert_eq!(out.stats.total_candidates, sim_prep.total_requested);
        assert_eq!(out.stats.cached_candidates, sim_expected_cached);
        assert_eq!(out.stats.missing_candidates, sim_prep.missing_count);
        assert_eq!(out.stats.scored_items, sim_expected_scored);
    }
}

#[tokio::test]
async fn streaming_cached_fast_path_invalidates_on_db_write_racy_window_and_stale_snapshot() {
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let dim = backend.dim();
    let fx = StreamingParityFixture::new(&[
        (
            "src/a.rs",
            "crate::a",
            ItemKind::Function,
            "pub fn a() { 1 }".into(),
        ),
        (
            "src/b.rs",
            "crate::b",
            ItemKind::Function,
            "pub fn b() { 2 }".into(),
        ),
    ]);
    let a = fx.items[0].0;
    let b = fx.items[1].0;
    cache_body_embeddings_on(
        &fx.snap,
        &backend,
        &[(a, hotspot_vector(dim, 0)), (b, hotspot_vector(dim, 1))],
    );
    fx.settle_embeddings_db();

    let qcache = MemoryQueryVectors::default();
    qcache.store(&backend.identity(), "q", &hotspot_vector(dim, 0));
    let fresh_opts = KnnOptions {
        top_k: 5,
        missing_policy: MissingPolicy::CachedOnly,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: RoleFilter::ALL,
        snapshot_fresh: true,
    };

    // Call 1 populates VerifiedUnitsCache; Call 2 hits settled cache cleanly.
    let first = semantic_search_cached(&fx.snap, &backend, None, "q", &fresh_opts, Some(&qcache))
        .await
        .unwrap();
    let second = semantic_search_cached(&fx.snap, &backend, None, "q", &fresh_opts, Some(&qcache))
        .await
        .unwrap();
    assert_eq!(first.hits[0].node_id, a);
    assert_hits_bit_exact(&first.hits, &second.hits, "settled warm hit");

    // Rewriting embeddings.redb swaps the top match and puts mtime inside the 2s racy window.
    cache_body_embeddings_on(
        &fx.snap,
        &backend,
        &[(a, hotspot_vector(dim, 1)), (b, hotspot_vector(dim, 0))],
    );
    let after_db_write =
        semantic_search_cached(&fx.snap, &backend, None, "q", &fresh_opts, Some(&qcache))
            .await
            .unwrap();
    assert_eq!(
        after_db_write.hits[0].node_id, b,
        "embeddings.redb write must immediately invalidate cached fast path"
    );

    // Mutate source file on disk and query with `snapshot_fresh: false`: must re-hash live and
    // drop item `b`'s now-stale cached vectors.
    fx.settle_embeddings_db();
    let _warm = semantic_search_cached(&fx.snap, &backend, None, "q", &fresh_opts, Some(&qcache))
        .await
        .unwrap();
    fs::write(fx.workspace_root.join("src/b.rs"), "pub fn c() { 9 }").unwrap();
    let stale_opts = KnnOptions {
        snapshot_fresh: false,
        ..fresh_opts
    };
    let after_source_edit =
        semantic_search_cached(&fx.snap, &backend, None, "q", &stale_opts, Some(&qcache))
            .await
            .unwrap();
    assert_eq!(after_source_edit.stats.scored_items, 1);
    assert_eq!(after_source_edit.stats.missing_candidates, 2);
    assert_eq!(after_source_edit.hits.len(), 1);
    assert_eq!(after_source_edit.hits[0].node_id, a);
}
