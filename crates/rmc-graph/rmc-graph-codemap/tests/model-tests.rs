use rmc_graph_model::{NodeId, NodeIdPrefix};
use rmc_graph_roles::CodeRole;
use serde_json::{Value, json};

use super::*;
use crate::test_support::hand_built_codemap;

fn seq_id(start: u8) -> NodeId {
    NodeId::from_raw_bytes(std::array::from_fn(|i| start.wrapping_add(i as u8)))
}

fn fixture_with_ordered_ids() -> Codemap {
    let mut cm = hand_built_codemap();
    let caller = seq_id(0x01);
    let callee = seq_id(0xa0);
    cm.seeds = vec![caller, callee];
    cm.nodes[0].id = caller;
    cm.nodes[1].id = callee;
    cm.edges[0].from = caller;
    cm.edges[0].to = callee;
    cm
}

fn assert_hex_node_id(value: &Value, expected: NodeId) {
    let hex = value
        .as_str()
        .unwrap_or_else(|| panic!("expected hex string, got {value}"));
    assert_eq!(hex.len(), 64, "hex length must be 64: {hex}");
    assert_eq!(hex, expected.to_hex());
    assert_eq!(
        NodeIdPrefix::parse(hex).expect("valid NodeIdPrefix").full(),
        Some(expected)
    );
}

fn assert_ids_match(decoded: &Codemap, expected: &Codemap) {
    assert_eq!(decoded.seeds, expected.seeds);
    assert_eq!(decoded.nodes[0].id, expected.nodes[0].id);
    assert_eq!(decoded.nodes[1].id, expected.nodes[1].id);
    assert_eq!(decoded.edges[0].from, expected.edges[0].from);
    assert_eq!(decoded.edges[0].to, expected.edges[0].to);
}

#[test]
fn codemap_json_uses_64_char_lowercase_hex_and_round_trips() {
    let cm = fixture_with_ordered_ids();
    let encoded = serde_json::to_string(&cm).expect("serialize codemap");
    let value: Value = serde_json::from_str(&encoded).expect("parse codemap json");

    let seeds = value["seeds"].as_array().expect("seeds array");
    assert_eq!(seeds.len(), 2);
    assert_hex_node_id(&seeds[0], cm.seeds[0]);
    assert_hex_node_id(&seeds[1], cm.seeds[1]);
    assert_hex_node_id(&value["nodes"][0]["id"], cm.nodes[0].id);
    assert_hex_node_id(&value["nodes"][1]["id"], cm.nodes[1].id);
    assert_hex_node_id(&value["edges"][0]["from"], cm.edges[0].from);
    assert_hex_node_id(&value["edges"][0]["to"], cm.edges[0].to);

    let decoded: Codemap = serde_json::from_str(&encoded).expect("deserialize codemap");
    assert_ids_match(&decoded, &cm);

    let mut empty_seeds = cm;
    empty_seeds.seeds.clear();
    let empty_json = serde_json::to_string(&empty_seeds).expect("serialize empty seeds");
    let decoded_empty: Codemap = serde_json::from_str(&empty_json).expect("deserialize empty");
    assert!(decoded_empty.seeds.is_empty());
}

#[test]
fn codemap_json_rejects_malformed_hex_and_byte_arrays() {
    let base = serde_json::to_value(fixture_with_ordered_ids()).expect("to_value");
    let legacy_array = Value::Array(vec![json!(0); 32]);
    let pointers = ["/nodes/0/id", "/edges/0/from", "/edges/0/to", "/seeds/1"];
    let bad_strings = [
        ("", "got length 0"),
        ("abcd", "got length 4"),
        (&"0".repeat(63), "got length 63"),
        (&"0".repeat(65), "got length 65"),
        (&format!("g{}", "0".repeat(63)), "lowercase hex digits"),
        (&"A".repeat(64), "lowercase hex digits"),
    ];

    for (bad, expected_err) in bad_strings {
        for pointer in pointers {
            let mut doc = base.clone();
            *doc.pointer_mut(pointer).expect("field exists") = Value::String(bad.to_owned());
            let err = serde_json::from_value::<Codemap>(doc)
                .expect_err("malformed hex must fail")
                .to_string();
            assert!(
                err.contains(expected_err),
                "{pointer} with `{bad}` gave unexpected error: {err}"
            );
        }
    }

    for pointer in pointers {
        let mut doc = base.clone();
        *doc.pointer_mut(pointer).expect("field exists") = legacy_array.clone();
        let err = serde_json::from_value::<Codemap>(doc)
            .expect_err("legacy 32-byte array must fail in JSON")
            .to_string();
        assert!(err.contains("expected a string"), "{pointer}: {err}");
    }
}

#[test]
fn codemap_bincode_round_trips_native_binary_node_ids() {
    let cm = fixture_with_ordered_ids();
    let bytes = bincode::serialize(&cm).expect("bincode serialize");
    let decoded: Codemap = bincode::deserialize(&bytes).expect("bincode deserialize");
    assert_ids_match(&decoded, &cm);
    assert!(
        !bytes
            .windows(64)
            .any(|w| w == cm.nodes[0].id.to_hex().as_bytes()),
        "bincode must keep native 32-byte encoding instead of 64-byte hex"
    );
}

#[test]
fn codemap_options_role_filter_gates_only_test_roles() {
    let default_opts = CodemapOptions::default();
    assert!(!default_opts.include_tests);
    let default_filter = default_opts.role_filter();
    for (role, expected) in [
        (CodeRole::Production, true),
        (CodeRole::Unknown, true),
        (CodeRole::ExampleBench, true),
        (CodeRole::Test, false),
        (CodeRole::TestSupport, false),
    ] {
        assert_eq!(default_filter.admits(role), expected, "{role:?}");
    }
    let with_tests = CodemapOptions {
        include_tests: true,
        ..default_opts
    };
    assert_eq!(with_tests.role_filter(), RoleFilter::ALL);
}
