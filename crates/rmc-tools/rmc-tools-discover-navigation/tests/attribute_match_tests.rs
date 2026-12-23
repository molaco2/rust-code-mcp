use super::*;

fn matches(attr: &str, pattern: &str) -> bool {
    DeriveQuery::parse(pattern).is_some_and(|query| attribute_matches_derive(attr, &query))
}

#[test]
fn derive_query_parse_accepts_paths_and_closed_derives_only() {
    for (pattern, expected) in [
        ("Resource", vec!["Resource"]),
        ("bevy::prelude::Resource", vec!["bevy::prelude::Resource"]),
        ("derive(Resource)", vec!["Resource"]),
        (
            "#[derive(Debug, bevy::prelude::Resource)]",
            vec!["Debug", "bevy::prelude::Resource"],
        ),
    ] {
        assert_eq!(DeriveQuery::parse(pattern), Some(DeriveQuery(expected)));
    }
    for rejected in [
        "",
        "#[Resource]",
        "#[test]",
        "derive(Resource",
        "cfg(test)",
        "allow(dead_code)",
        "dropped under backpressure",
    ] {
        assert_eq!(DeriveQuery::parse(rejected), None, "pattern `{rejected}`");
    }
}

#[test]
fn attribute_matches_derive_respects_segments_paths_and_boundaries() {
    for (attr, pattern) in [
        ("#[derive(Resource)]", "Resource"),
        ("#[derive(Debug, Resource, Clone)]", "Resource"),
        ("#[derive(bevy::prelude::Resource)]", "Resource"),
        ("#[derive(\n    Debug,\n    Resource,\n)]", "Resource"),
        ("#[core::prelude::v1::derive(Debug, Resource)]", "Resource"),
        (
            "#[derive(Debug, ::bevy::prelude::Resource)]",
            "bevy::prelude::Resource",
        ),
        (
            "#[derive(Resource, Debug, Clone)]",
            "derive(Clone, Resource)",
        ),
    ] {
        assert!(matches(attr, pattern), "`{attr}` vs `{pattern}`");
    }
    for (attr, pattern) in [
        ("#[derive(ResourceManager)]", "Resource"),
        ("#[derive(MyResource)]", "Resource"),
        ("#[derive(Component)]", "Resource"),
        ("#[derive_more(Resource)]", "Resource"),
        ("#[tool(description = \"#[derive(Resource)]\")]", "Resource"),
        ("/// #[derive(Resource)]", "Resource"),
        ("#[derive(Resource)]", "bevy::prelude::Resource"),
        ("#[derive(other::Resource)]", "bevy::prelude::Resource"),
        ("#[derive(Debug, Resource)]", "derive(Clone, Resource)"),
        ("#[cfg(test)]", "test"),
        ("#[allow(dead_code)]", "dead_code"),
    ] {
        assert!(!matches(attr, pattern), "`{attr}` vs `{pattern}`");
    }
}
