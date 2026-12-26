use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;

use super::{ConfigError, ValueSource, load_and_resolve, resolve_profile_alias};
use crate::cli::GlobalOpts;

fn test_root() -> TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-data");
    fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::tempdir_in(&base).expect("create temp dir")
}

fn write_cfg(dir: &Path, body: &str) {
    let cfg_dir = dir.join("rmc-cli");
    fs::create_dir_all(&cfg_dir).expect("create config dir");
    fs::write(cfg_dir.join("config.json"), body).expect("write config.json");
}

#[test]
fn absent_config_uses_defaults_and_profile_aliases() {
    let tmp = test_root();
    let xdg = tmp.path().to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_CONFIG_HOME").then(|| xdg.clone());
    let def = load_and_resolve(&GlobalOpts::default(), tmp.path(), &env).expect("defaults");
    assert_eq!(def.timeout, Duration::from_secs(300));
    assert_eq!(def.profile, None);
    assert_eq!(def.profile_source, ValueSource::Default);
    let global = GlobalOpts {
        embedding_profile: Some("local-cpu".to_owned()),
        ..GlobalOpts::default()
    };
    let res = load_and_resolve(&global, tmp.path(), &env).expect("resolve alias");
    assert_eq!(res.profile.as_deref(), Some("local-cpu-small"));
}

#[test]
fn nearest_ancestor_override_anchors_relative_paths() {
    let tmp = test_root();
    let ws = tmp.path().join("repo");
    let sub = ws.join("crates/app");
    fs::create_dir_all(&sub).expect("create sub");
    let body = format!(
        r#"{{"artifact_root":"user-art","timeout":400,"workspaces":{{"{}":{{"artifact_root":"ws-art","timeout":600,"profile":null,"search_kind":"hybrid"}}}}}}"#,
        ws.display()
    );
    write_cfg(tmp.path(), &body);
    let xdg = tmp.path().to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_CONFIG_HOME").then(|| xdg.clone());
    let res = load_and_resolve(&GlobalOpts::default(), &sub, &env).expect("resolve ancestor");
    assert_eq!(res.artifact_source, ValueSource::WorkspaceConfig);
    assert_eq!(
        res.artifact_root.as_deref(),
        Some(tmp.path().join("rmc-cli/ws-art").as_path())
    );
    assert_eq!(res.timeout, Duration::from_secs(600));
    assert_eq!(res.profile, None);
    assert_eq!(res.search_kind, "hybrid");
}

#[test]
fn flag_overrides_config_and_anchors_to_cwd() {
    let tmp = test_root();
    write_cfg(tmp.path(), r#"{"artifact_root":"cfg-art","timeout":400}"#);
    let xdg = tmp.path().to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_CONFIG_HOME").then(|| xdg.clone());
    let global = GlobalOpts {
        artifact_root: Some(PathBuf::from("rel-art")),
        timeout: Some(90),
        ..GlobalOpts::default()
    };
    let res = load_and_resolve(&global, tmp.path(), &env).expect("flag wins");
    assert_eq!(res.artifact_source, ValueSource::FlagOrEnv);
    assert_eq!(
        res.artifact_root.as_deref(),
        Some(tmp.path().join("rel-art").as_path())
    );
    assert_eq!(res.timeout, Duration::from_secs(90));
}

#[test]
fn unknown_and_trust_keys_are_rejected() {
    let tmp = test_root();
    write_cfg(tmp.path(), r#"{"server":"/bin/sh","allow_mutations":true}"#);
    let xdg = tmp.path().to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_CONFIG_HOME").then(|| xdg.clone());
    let err = load_and_resolve(&GlobalOpts::default(), tmp.path(), &env).unwrap_err();
    assert!(matches!(err, ConfigError::Parse { .. }));
}

#[test]
fn all_profile_aliases_and_no_embedding_profile_override_work() {
    let pairs = [
        ("local-cpu", "local-cpu-small"),
        ("cpu", "local-cpu-small"),
        ("local-gpu", "local-gpu-small"),
        ("gpu", "local-gpu-small"),
        ("qwen4", "local-qwen3-4b"),
        ("qwen8", "local-qwen3-8b"),
    ];
    for (alias, want) in pairs {
        assert_eq!(resolve_profile_alias(alias), want);
    }
    for custom in ["voyage", "openrouter-qwen8", "oai", "openai", "custom-prof"] {
        assert_eq!(resolve_profile_alias(custom), custom);
    }
    let tmp = test_root();
    write_cfg(tmp.path(), r#"{"profile":"custom","persist_queries":true}"#);
    let xdg = tmp.path().to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_CONFIG_HOME").then(|| xdg.clone());
    let global = GlobalOpts {
        no_embedding_profile: true,
        no_state: true,
        ..GlobalOpts::default()
    };
    let res = load_and_resolve(&global, tmp.path(), &env).expect("override");
    assert_eq!(res.profile, None);
    assert_eq!(res.profile_source, ValueSource::FlagOrEnv);
    assert!(res.no_state);
    assert!(!res.persist_queries);
}

#[test]
fn invalid_timeout_and_search_kind_are_rejected_and_tilde_expands() {
    let tmp = test_root();
    let home = tmp.path().to_string_lossy().into_owned();
    write_cfg(
        &tmp.path().join(".config"),
        r#"{"artifact_root":"~/cache/art"}"#,
    );
    let env = |k: &str| (k == "HOME").then(|| home.clone());
    let res = load_and_resolve(&GlobalOpts::default(), tmp.path(), &env).expect("tilde");
    assert_eq!(res.artifact_root, Some(tmp.path().join("cache/art")));
    assert_eq!(res.artifact_source, ValueSource::UserConfig);

    let bad_t = GlobalOpts {
        timeout: Some(0),
        ..GlobalOpts::default()
    };
    assert!(matches!(
        load_and_resolve(&bad_t, tmp.path(), &|_| None),
        Err(ConfigError::InvalidTimeout(0))
    ));

    let bad_cfg = test_root();
    write_cfg(bad_cfg.path(), r#"{"search_kind":"bogus"}"#);
    let xdg = bad_cfg.path().to_string_lossy().into_owned();
    let err = load_and_resolve(&GlobalOpts::default(), bad_cfg.path(), &|k| {
        (k == "XDG_CONFIG_HOME").then(|| xdg.clone())
    })
    .unwrap_err();
    assert!(matches!(err, ConfigError::InvalidSearchKind(_)));
}
