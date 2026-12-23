use super::*;

fn node_id() -> NodeId {
    NodeId::from_components(&["wh", "item", "crate_a", "mod_b", "fn", "c"])
}

#[test]
fn default_policy_is_overview_hidden_non_debug() {
    let policy = RenderPolicy::default();
    assert_eq!(policy.verbosity, Verbosity::Overview);
    assert_eq!(policy.id_style, IdStyle::Hidden);
    assert!(!policy.debug);
}

#[test]
fn hidden_renders_no_id() {
    let policy = RenderPolicy {
        id_style: IdStyle::Hidden,
        ..RenderPolicy::default()
    };
    assert_eq!(render_node_id(&node_id(), &policy), None);
}

#[test]
fn short_renders_hex_prefix() {
    let policy = RenderPolicy {
        id_style: IdStyle::Short,
        ..RenderPolicy::default()
    };
    let id = node_id();
    let rendered = render_node_id(&id, &policy).expect("short style must render");
    assert_eq!(rendered.len(), 8);
    assert!(id.to_hex().starts_with(&rendered));
}

#[test]
fn full_renders_complete_hex() {
    let policy = RenderPolicy {
        id_style: IdStyle::Full,
        ..RenderPolicy::default()
    };
    let id = node_id();
    let rendered = render_node_id(&id, &policy).expect("full style must render");
    assert_eq!(rendered, id.to_hex());
    assert_eq!(rendered.len(), 64);
}

#[test]
fn debug_forces_full_id_over_hidden_and_short() {
    let id = node_id();
    for id_style in [IdStyle::Hidden, IdStyle::Short] {
        let policy = RenderPolicy {
            id_style,
            debug: true,
            ..RenderPolicy::default()
        };
        assert_eq!(render_node_id(&id, &policy), Some(id.to_hex()));
    }
}

#[test]
fn verbosity_maps_from_detail_presets_order_preserving() {
    assert_eq!(
        Verbosity::from(ReadViewDetailParam::Minimal),
        Verbosity::Overview
    );
    assert_eq!(
        Verbosity::from(ReadViewDetailParam::Compact),
        Verbosity::Inspect
    );
    assert_eq!(Verbosity::from(ReadViewDetailParam::Full), Verbosity::Debug);
}

#[test]
fn verbosity_levels_are_ordered() {
    assert!(Verbosity::Overview < Verbosity::Inspect);
    assert!(Verbosity::Inspect < Verbosity::Debug);
}

#[test]
fn primary_and_legacy_detail_names_deserialize_and_map_identically() {
    for (primary, legacy, expected) in [
        ("\"overview\"", "\"minimal\"", Verbosity::Overview),
        ("\"inspect\"", "\"compact\"", Verbosity::Inspect),
        ("\"debug\"", "\"full\"", Verbosity::Debug),
    ] {
        let primary: ReadViewDetailParam =
            serde_json::from_str(primary).expect("primary detail name must deserialize");
        let legacy: ReadViewDetailParam =
            serde_json::from_str(legacy).expect("legacy detail alias must deserialize");
        assert_eq!(primary, legacy);
        assert_eq!(Verbosity::from(primary), expected);
        assert_eq!(Verbosity::from(legacy), expected);
    }
}

#[test]
fn policy_from_default_params_is_overview_and_hides_ids() {
    let policy = RenderPolicy::from_read_view_params(&ReadViewOptionsParams::default());
    // The PR-6 default flip: an omitted `detail` maps to the Overview
    // payload level (no more implicit `full` firehose); ids stay hidden
    // and debug stays off (the PR-5 hard cut).
    assert_eq!(policy.verbosity, Verbosity::Overview);
    assert_eq!(policy.id_style, IdStyle::Hidden);
    assert!(!policy.debug);
    assert_eq!(policy.effective_id_style(), IdStyle::Hidden);
}

#[test]
fn policy_from_params_maps_ids_and_debug_knobs() {
    for (param, expected) in [
        (ReadViewIdStyleParam::Hidden, IdStyle::Hidden),
        (ReadViewIdStyleParam::Short, IdStyle::Short),
        (ReadViewIdStyleParam::Full, IdStyle::Full),
    ] {
        let params = ReadViewOptionsParams {
            ids: Some(param),
            ..Default::default()
        };
        assert_eq!(
            RenderPolicy::from_read_view_params(&params).id_style,
            expected
        );
    }

    let params = ReadViewOptionsParams {
        debug: Some(true),
        ..Default::default()
    };
    let policy = RenderPolicy::from_read_view_params(&params);
    assert!(policy.debug);
    assert_eq!(policy.id_style, IdStyle::Hidden);
    assert_eq!(policy.effective_id_style(), IdStyle::Full);
}

#[test]
fn omitted_detail_is_overview_and_explicit_debug_keeps_the_expanded_payload() {
    // The PR-6 default flip: omitting `detail` yields Overview; the old
    // expanded payload stays reachable via an explicit `detail: "debug"`.
    let omitted = RenderPolicy::from_read_view_params(&ReadViewOptionsParams {
        detail: None,
        ..Default::default()
    });
    assert_eq!(omitted.verbosity, Verbosity::Overview);

    let full = RenderPolicy::from_read_view_params(&ReadViewOptionsParams {
        detail: Some(ReadViewDetailParam::Full),
        ..Default::default()
    });
    assert_eq!(full.verbosity, Verbosity::Debug);
}
