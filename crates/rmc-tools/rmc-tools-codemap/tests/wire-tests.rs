use rmc_graph_codemap::{CodemapEdge, CodemapNode, EdgeKind};
use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_runtime::ReadFreshness;
use rmc_tools_common::response::{
    ReadinessRefusal, with_session_freshness, workspace_busy_refusal_result,
    workspace_recovery_required_result,
};
use serde_json::json;

use super::*;
use crate::test_support::{assert_codemap_wire_blocks, sample_codemap};

fn render_final(fmt: CodemapFormat, cm: &Codemap) -> CallToolResult {
    finalize_codemap_result(format_codemap_result(fmt, cm).expect("format codemap"))
}

#[test]
fn mermaid_and_outline_emit_two_blocks_with_metadata_and_exact_token_cost() {
    for (fmt, key, prefix) in [
        (CodemapFormat::Mermaid, "mermaid_block", "flowchart LR\n"),
        (CodemapFormat::Outline, "outline_block", "* demo::entry"),
    ] {
        let (blocks, meta) =
            assert_codemap_wire_blocks(&render_final(fmt, &sample_codemap("trace")), 2);
        assert_eq!(meta["format"], fmt.as_str());
        assert_eq!(meta[key], 1);
        assert_eq!(meta["snapshot_id"], "snap-42");
        assert_eq!(meta["generated_at_unix"], 1_700_000_000);
        assert_eq!(meta["prompt"], "trace");
        assert_eq!(meta["stats"]["node_count"], 1);
        assert_eq!(
            meta["diagnostics"],
            json!(["unresolved seed `demo::missing`"])
        );
        assert!(blocks[1].starts_with(prefix), "{}", blocks[1]);

        let (_, no_prompt) =
            assert_codemap_wire_blocks(&render_final(fmt, &sample_codemap("  ")), 2);
        assert!(no_prompt.get("prompt").is_none());
    }
}

#[test]
fn json_all_freshness_and_refusals_converge_token_cost_idempotently() {
    let cm = sample_codemap("trace");
    let (_, json_val) = assert_codemap_wire_blocks(&render_final(CodemapFormat::Json, &cm), 1);
    assert!(json_val.get("hierarchy").is_none());
    assert!(json_val.get("seeds").is_none());
    assert_eq!(json_val["nodes"][0]["id"], "11111111");
    assert_eq!(json_val["nodes"][0]["kind"], "function");
    assert_eq!(json_val["nodes"][0]["is_seed"], true);
    assert!(json_val["nodes"][0].get("snippet").is_none());

    let (_, all_val) = assert_codemap_wire_blocks(&render_final(CodemapFormat::All, &cm), 1);
    let _: WireCodemap = serde_json::from_value(all_val["json"].clone()).expect("wire round-trip");
    let mermaid = all_val["mermaid"].as_str().expect("all.mermaid");
    assert!(mermaid.starts_with("flowchart LR\n"));
    assert!(
        all_val["outline"]
            .as_str()
            .expect("all.outline")
            .contains("demo::entry")
    );

    let with_caveat = with_session_freshness(
        ReadFreshness::PendingOrInterrupted,
        format_codemap_result(CodemapFormat::Mermaid, &cm).expect("format mermaid"),
    );
    let finalized = finalize_codemap_result(with_caveat);
    let (blocks, meta) = assert_codemap_wire_blocks(&finalized, 3);
    assert_eq!(meta["mermaid_block"], 1);
    assert!(blocks[2].contains("\"session_freshness\": \"pending_or_interrupted\""));
    let (rerun, _) = assert_codemap_wire_blocks(&finalize_codemap_result(finalized), 3);
    assert_eq!(rerun, blocks);

    let refusals = [
        ReadinessRefusal::requires_hypergraph("/ws").into_tool_result(),
        ReadinessRefusal::auto_prepare_timed_out("/ws", 25, "still building").into_tool_result(),
        workspace_busy_refusal_result("/ws", "busy"),
        workspace_recovery_required_result("/ws", "recover"),
    ];
    for refusal in refusals {
        assert_codemap_wire_blocks(&finalize_codemap_result(refusal.expect("refusal")), 1);
    }
}

fn build_xl_codemap(node_count: usize) -> Codemap {
    let mut cm = sample_codemap("command routing and sequence navigation");
    cm.nodes.clear();
    cm.seeds.clear();
    for i in 0..node_count {
        let b = u8::try_from(i).expect("node_count <= 255");
        let id = NodeId::from_raw_bytes([b.wrapping_mul(17).wrapping_add(1); 32]);
        let is_seed = i < 12;
        if is_seed {
            cm.seeds.push(id);
        }
        cm.nodes.push(CodemapNode {
            id,
            qualified_name: format!(
                "chart_runtime2_core::command::routing::CommandRouter::handle_sequence_step_{i:02}"
            ),
            kind: NodeKind::Item,
            item_kind: Some(if i % 3 == 0 {
                ItemKind::Struct
            } else {
                ItemKind::Method
            }),
            file: Some(format!(
                "crates/chart-runtime2-core/src/command/routing_{:02}.rs",
                i % 6
            )),
            span: Some((1_000 + (i as u32) * 180, 1_160 + (i as u32) * 180)),
            line: Some(40 + (i as u32) * 12),
            relevance: if is_seed { 0.85 } else { 0.25 },
            is_seed,
            snippet: None,
        });
    }
    for i in 0..node_count {
        for step in [1, 2, 3] {
            let to = (i + step) % node_count;
            cm.edges.push(CodemapEdge {
                from: cm.nodes[i].id,
                to: cm.nodes[to].id,
                kind: if step == 2 {
                    EdgeKind::Uses
                } else {
                    EdgeKind::Calls
                },
                weight: if i == 0 && step == 2 {
                    0
                } else if step == 3 {
                    2
                } else {
                    1
                },
            });
        }
    }
    cm.stats.seed_count = cm.seeds.len();
    cm.stats.node_count = cm.nodes.len();
    cm.stats.edge_count = cm.edges.len();
    cm
}

#[test]
fn issue_41_compact_json_escalates_colliding_ids_round_trips_edges_and_stays_under_4k_tokens() {
    let mut a = [0xab_u8; 32];
    let mut b = [0xab_u8; 32];
    b[4] = 0xcd;
    let id_a = NodeId::from_raw_bytes(a);
    let id_b = NodeId::from_raw_bytes(b);
    assert_eq!(min_unique_hex_prefix_len([&id_a, &id_b]), 12);
    a[5] = 0xee;
    assert_eq!(
        min_unique_hex_prefix_len([&NodeId::from_raw_bytes(a), &id_a]),
        12
    );

    let cm25 = build_xl_codemap(25);
    let (blocks, wire_val) =
        assert_codemap_wire_blocks(&render_final(CodemapFormat::Json, &cm25), 1);
    let tok25 = wire_val["token_cost"].as_u64().expect("token_cost");
    assert!(
        tok25 <= 3_600,
        "25-node 75-edge XL JSON codemap must stay <= 3,600 tokens, got {tok25} ({} B)",
        blocks[0].len()
    );
    assert_eq!(wire_val["edges"][0].as_array().unwrap().len(), 3);
    assert_eq!(wire_val["edges"][1].as_array().unwrap().len(), 4);
    assert_eq!(wire_val["edges"][2].as_array().unwrap().len(), 4);
    let parsed: WireCodemap = serde_json::from_value(wire_val).expect("WireCodemap round-trip");
    assert_eq!(parsed.nodes.len(), 25);
    assert_eq!(parsed.edges.len(), 75);
    assert_eq!(parsed.edges[0].weight, 1);
    assert_eq!(parsed.edges[1].weight, 0);
    assert_eq!(parsed.edges[2].weight, 2);

    let cm30 = build_xl_codemap(rmc_graph_codemap::DEFAULT_CODEMAP_MAX_NODES);
    let (b30, w30) = assert_codemap_wire_blocks(&render_final(CodemapFormat::Json, &cm30), 1);
    let tok30 = w30["token_cost"].as_u64().expect("token_cost 30");
    assert!(
        tok30 <= 4_000,
        "default 30-node 90-edge XL JSON codemap must stay <= 4,000 tokens, got {tok30} ({} B)",
        b30[0].len()
    );
}
