use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use super::{build_record, redact_value, write_record};

fn test_dir() -> TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-data");
    fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::tempdir_in(&base).expect("tempdir")
}

#[test]
fn redact_masks_nested_secret_keys_and_preserves_other_fields() {
    let val = json!({
        "workspace": ".",
        "api_key": "sk-123",
        "token_cost": 42,
        "nested": { "auth_token": "abc", "count": 3, "max_tokens": 256 }
    });
    let red = redact_value(&val);
    assert_eq!(red["api_key"], "[REDACTED]");
    assert_eq!(red["token_cost"], 42);
    assert_eq!(red["nested"]["auth_token"], "[REDACTED]");
    assert_eq!(red["nested"]["count"], 3);
    assert_eq!(red["nested"]["max_tokens"], 256);
}

#[test]
fn write_record_persists_redacted_json_atomically() {
    let tmp = test_dir();
    let dst = tmp.path().join("runs/001-workspace.json");
    let rec = build_record(
        "workspace",
        &json!({ "token": "xyz" }),
        &json!({ "ok": true }),
        Duration::from_millis(12),
        false,
    );
    write_record(&dst, &rec).expect("write");
    let body = fs::read_to_string(&dst).expect("read");
    assert!(body.contains("[REDACTED]"));
    assert!(!body.contains("xyz"));
}
