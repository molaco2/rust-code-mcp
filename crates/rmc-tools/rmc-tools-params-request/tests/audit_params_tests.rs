use super::*;

#[test]
fn local_source_scope_drops_vendor_paths() {
    let scope = AuditSourceScope::Local;
    assert!(scope.admits_path("crates/rmc-tools/src/lib.rs"));
    assert!(!scope.admits_path("vendor/fastembed/src/lib.rs"));
    assert!(!scope.admits_path("./vendor/x.rs"));
    assert!(AuditSourceScope::Workspace.admits_path("vendor/x.rs"));
}
