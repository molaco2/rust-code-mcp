use super::super::tests::test_node;
use super::super::{CALLABLE_SUMMARY_UNIT_ORDINAL, EmbeddingRenderContext};
use super::*;
use rmc_graph_model::{EMBEDDING_UNIT_ORDINAL_V1, EmbeddingUnitKind};

#[test]
fn split_identifier_words_handles_snake_camel_paths_lifetimes_and_acronyms() {
    assert_eq!(
        split_identifier_words("maxp_score_for_row"),
        "maxp score for row"
    );
    assert_eq!(split_identifier_words("render_callable"), "render callable");
    assert_eq!(split_identifier_words("page_list"), "page list");
    assert_eq!(split_identifier_words("ensure_budget"), "ensure budget");
    assert_eq!(
        split_identifier_words("BM25Search::index"),
        "bm25 search index"
    );
    assert_eq!(
        split_identifier_words("HTMLParser::parseURL"),
        "html parser parse url"
    );
    assert_eq!(
        split_identifier_words(
            "rmc_graph_similarity_embeddings::input::EmbeddingRenderContext<'snap>::render_callable"
        ),
        "rmc graph similarity embeddings input embedding render context render callable"
    );
    assert_eq!(
        split_identifier_words("<Arc<Store> as SessionStore>::append_record"),
        "arc store as session store append record"
    );
}

#[test]
fn default_renderer_emits_split_units_for_oversized_body() {
    let (_, mut node) = test_node(
        "big",
        NodeKind::Item,
        Some(ItemKind::Function),
        "big",
        "demo::big",
        None,
        Some("src/lib.rs"),
        Some((0, 0)),
    );
    let source = format!(
        "pub fn big() {{\n{}\n}}",
        (0..80)
            .map(|idx| format!("let value_{idx} = {idx};"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let ctx = EmbeddingRenderContext::detached(24);
    let inputs = ctx.render_for_test(&node, &source);

    assert!(inputs.len() > 2);
    let summary = inputs.last().expect("callable summary unit");
    assert_eq!(summary.unit_kind, EmbeddingUnitKind::Signature);
    assert_eq!(summary.unit_ordinal, CALLABLE_SUMMARY_UNIT_ORDINAL);
    assert!(estimate_tokens(&summary.text) <= 24);

    let body_units = &inputs[..inputs.len() - 1];
    assert!(body_units.len() > 1);
    let split_total = body_units.len() as u16;
    for (index, input) in body_units.iter().enumerate() {
        assert_eq!(input.unit_kind, EmbeddingUnitKind::SplitBody);
        assert_eq!(input.unit_ordinal, index as u16);
        assert_eq!(input.split_part, index as u16);
        assert_eq!(input.split_total, split_total);
        assert!(!input.truncated);
        assert!(estimate_tokens(&input.text) <= 24);
    }

    node.item_kind = Some(ItemKind::Struct);
    let struct_inputs = ctx.render_for_test(&node, "pub struct Big { field: [u8; 4096] }");
    assert_eq!(struct_inputs.len(), 1);
    assert_eq!(struct_inputs[0].unit_kind, EmbeddingUnitKind::Signature);
}

#[test]
fn split_output_can_be_disabled_for_single_unit_legacy_fixture() {
    let (_, node) = test_node(
        "big",
        NodeKind::Item,
        Some(ItemKind::Function),
        "big",
        "demo::big",
        None,
        Some("src/lib.rs"),
        Some((0, 0)),
    );
    let source = format!(
        "pub fn big() {{\n{}\n}}",
        (0..80)
            .map(|idx| format!("let value_{idx} = {idx};"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let ctx = EmbeddingRenderContext::detached(24).with_staged_split_units(false);
    let inputs = ctx.render_for_test(&node, &source);

    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].unit_kind, EmbeddingUnitKind::Body);
    assert_eq!(inputs[0].unit_ordinal, EMBEDDING_UNIT_ORDINAL_V1);
    assert!(inputs[0].truncated);
    assert!(inputs[0].split_total > 1);
    assert!(estimate_tokens(&inputs[0].text) <= 24);
    assert_eq!(inputs[1].unit_kind, EmbeddingUnitKind::Signature);
    assert_eq!(inputs[1].unit_ordinal, CALLABLE_SUMMARY_UNIT_ORDINAL);
}
