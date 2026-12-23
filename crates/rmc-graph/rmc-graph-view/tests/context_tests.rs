use super::*;
use crate::test_support::id;

#[test]
fn map_scope_key_is_order_independent_and_tracks_target_kind_scope() {
    let mut pane = MapPane {
        crates: vec![
            CratePin {
                id: id(1),
                name: "first".into(),
                efferent: 1,
                afferent: 0,
            },
            CratePin {
                id: id(2),
                name: "second".into(),
                efferent: 0,
                afferent: 1,
            },
        ],
        modules: Vec::new(),
        clusters: Vec::new(),
        current_path: vec![id(1)],
        target_kinds: vec!["lib".into(), "bin".into()],
        crates_hidden_by_target_kind: 0,
        crates_over_cap: 0,
    };
    let options = ViewOptions::new(Some(vec!["lib".into(), "bin".into()]), None);
    let expected = map_pane_scope_key(&pane, &options);

    pane.crates.reverse();
    pane.current_path = vec![id(2)];
    let reordered = ViewOptions::new(
        Some(vec!["bin".into(), "lib".into()]),
        Some("already-known-key".into()),
    );
    assert_eq!(map_pane_scope_key(&pane, &reordered), expected);
    let narrowed = ViewOptions::new(Some(vec!["lib".into()]), None);
    assert_ne!(map_pane_scope_key(&pane, &narrowed), expected);
    let with_tests = options.with_roles(true, false);
    assert_ne!(map_pane_scope_key(&pane, &with_tests), expected);
}
