use super::CrateTargetKind;

#[test]
fn crate_target_kind_rejects_unknown_spellings_with_the_allow_list() {
    let error = CrateTargetKind::parse("library").expect_err("library is not a target kind");
    assert!(error.contains("unknown target kind `library`"), "{error}");
    assert!(
        error.contains("lib, bin, example, test, bench, build, or unknown"),
        "{error}"
    );
    assert_eq!(CrateTargetKind::parse(" Lib "), Ok(CrateTargetKind::Lib));
    assert_eq!(
        CrateTargetKind::from_graph_kind(Some("cdylib")),
        CrateTargetKind::Unknown
    );
    assert_eq!(
        CrateTargetKind::from_graph_kind(None),
        CrateTargetKind::Unknown
    );
    for kind in CrateTargetKind::ALL {
        assert_eq!(CrateTargetKind::parse(kind.as_str()), Ok(kind));
    }
}
