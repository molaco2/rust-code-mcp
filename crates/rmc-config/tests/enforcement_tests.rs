use super::*;
use anyhow::Context as _;
use std::path::Path;

/// The workspace-root file name whose bytes contain the `[enforcement]` table.
const CONFIG_FILE_NAME: &str = "rmc.toml";

/// The lightweight loader must accept every actual host-owned enforcement key. The exhaustive
/// literals deliberately avoid `..Default::default()`: a new field must update this contract.
#[test]
fn complete_enforcement_config_is_accepted_by_edit_policy_loader() {
    let config = EnforcementConfig {
        compile_required: true,
        test_required: true,
        quality: QualityThresholds {
            advisory: QualityLimits {
                max_cascade: Some("signature_or_vis".into()),
                max_visibility_deltas: Some(2),
                max_complexity_deltas: Some(3),
                max_call_edge_deltas: Some(4),
            },
            hard: QualityLimits {
                max_cascade: Some("module_tree".into()),
                max_visibility_deltas: Some(5),
                max_complexity_deltas: Some(6),
                max_call_edge_deltas: Some(7),
            },
        },
        body_preflight: BodyPreflightConfig {
            forbid_unsafe: true,
            forbid_panic: true,
            forbid_unwrap: true,
            max_nesting: Some(4),
            max_loc: Some(80),
            max_complexity: Some(12),
        },
        allowlist: BoundaryAllowlist {
            entries: vec![BoundaryAllowlistEntry {
                origin: Some("visibility".into()),
                boundary: Some("crate::legacy".into()),
                prefix: true,
            }],
        },
    };
    #[derive(serde::Serialize)]
    struct Project<'a> {
        enforcement: &'a EnforcementConfig,
    }
    let contents = toml::to_string(&Project {
        enforcement: &config,
    })
    .unwrap();
    assert_eq!(
        EnforcementConfig::from_optional_bytes(Some(contents.as_bytes())).unwrap(),
        config
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/config-policy-tests");
    std::fs::create_dir_all(&root).unwrap();
    let directory = tempfile::Builder::new()
        .prefix("case-")
        .tempdir_in(root)
        .unwrap();
    std::fs::write(directory.path().join(CONFIG_FILE_NAME), contents).unwrap();
    let workspace = rmc_workspace_fs::WorkspaceRoot::open(directory.path())
        .unwrap()
        .handle();
    assert_eq!(
        rmc_workspace_policy::load_workspace_policy(&workspace).unwrap(),
        config.body_preflight
    );
}

impl EnforcementConfig {
    pub fn load(workspace_root: &Path) -> anyhow::Result<Self> {
        let metadata = std::fs::metadata(workspace_root).with_context(|| {
            format!(
                "workspace root does not exist or cannot be read: {}",
                workspace_root.display()
            )
        })?;
        if !metadata.is_dir() {
            anyhow::bail!(
                "workspace root is not a directory: {}",
                workspace_root.display()
            );
        }

        let path = workspace_root.join(CONFIG_FILE_NAME);
        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("reading enforcement config at {}", path.display()));
            }
        };
        Self::from_optional_bytes(Some(contents.as_bytes()))
            .with_context(|| format!("parsing enforcement config at {}", path.display()))
    }
}

/// A fully-specified `[enforcement]` table parses every field, including nested per-limit caps.
#[test]
fn load_parses_fully_specified_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        r#"
[enforcement]
compile_required = true
test_required = true

[[enforcement.allowlist]]
origin = "visibility"
boundary = "crate::legacy"
prefix = true

[[enforcement.allowlist]]
boundary = "src/legacy.rs"

[enforcement.quality.advisory]
max_cascade = "signature_or_vis"
max_visibility_deltas = 2
max_complexity_deltas = 3
max_call_edge_deltas = 4

[enforcement.quality.hard]
max_cascade = "module_tree"
max_visibility_deltas = 5
"#,
    )
    .unwrap();

    let config = EnforcementConfig::load(dir.path()).unwrap();

    assert_eq!(
        config,
        EnforcementConfig {
            compile_required: true,
            test_required: true,
            quality: QualityThresholds {
                advisory: QualityLimits {
                    max_cascade: Some("signature_or_vis".to_string()),
                    max_visibility_deltas: Some(2),
                    max_complexity_deltas: Some(3),
                    max_call_edge_deltas: Some(4),
                },
                hard: QualityLimits {
                    max_cascade: Some("module_tree".to_string()),
                    max_visibility_deltas: Some(5),
                    max_complexity_deltas: None,
                    max_call_edge_deltas: None,
                },
            },
            body_preflight: BodyPreflightConfig::default(),
            allowlist: BoundaryAllowlist {
                entries: vec![
                    BoundaryAllowlistEntry {
                        origin: Some("visibility".to_string()),
                        boundary: Some("crate::legacy".to_string()),
                        prefix: true,
                    },
                    BoundaryAllowlistEntry {
                        origin: None,
                        boundary: Some("src/legacy.rs".to_string()),
                        prefix: false,
                    },
                ],
            },
        }
    );
}

/// A partial table is valid: omitted fields take their (all-off) defaults thanks to
/// `#[serde(default)]`, which is what makes the config default-compatible.
#[test]
fn load_partial_config_takes_defaults_for_omitted_fields() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        "[enforcement]\ncompile_required = true\n",
    )
    .unwrap();

    let config = EnforcementConfig::load(dir.path()).unwrap();

    assert!(config.compile_required);
    assert!(!config.test_required, "omitted field takes its default");
    assert_eq!(config.quality, QualityThresholds::default());
    assert!(config.allowlist.is_empty());
}

/// A missing `rmc.toml` is not an error — it yields the all-off default policy, so a workspace with
/// no config file behaves exactly as before this PR.
#[test]
fn load_missing_file_yields_default() {
    let dir = tempfile::tempdir().unwrap();
    let config = EnforcementConfig::load(dir.path()).unwrap();
    assert_eq!(config, EnforcementConfig::default());
}

/// A missing WORKSPACE path is an error, distinct from an existing workspace with no `rmc.toml`.
#[test]
fn load_nonexistent_workspace_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing_workspace = dir.path().join("missing-workspace");

    let error = EnforcementConfig::load(&missing_workspace)
        .expect_err("nonexistent workspace paths must not silently default");

    assert!(
        format!("{error:#}").contains("workspace root does not exist"),
        "{error:#}"
    );
}

/// The workspace root must be a directory; a path to a file is not a workspace with missing config.
#[test]
fn load_workspace_file_path_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-workspace");
    std::fs::write(&file, "").unwrap();

    let error = EnforcementConfig::load(&file).expect_err("workspace root must be a directory");

    assert!(
        format!("{error:#}").contains("workspace root is not a directory"),
        "{error:#}"
    );
}

/// A file that exists but is not valid TOML is a hard error (distinct from an absent file).
#[test]
fn load_malformed_file_is_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        "this is not = = valid toml [[[",
    )
    .unwrap();
    assert!(EnforcementConfig::load(dir.path()).is_err());
}

/// A field with the wrong type is also a hard error, not silently defaulted.
#[test]
fn load_mistyped_field_is_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        "[enforcement]\ncompile_required = \"yes\"\n",
    )
    .unwrap();
    assert!(EnforcementConfig::load(dir.path()).is_err());
}

/// A misspelled enforcement key is a config error, not a silently ignored default.
#[test]
fn load_misspelled_compile_required_is_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        "[enforcement]\ncompile_requred = true\n",
    )
    .unwrap();
    assert!(EnforcementConfig::load(dir.path()).is_err());
}

/// Unknown threshold keys are rejected at the nested limit table where policy typos matter.
#[test]
fn load_unknown_quality_threshold_key_is_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        "[enforcement.quality.advisory]\nmax_complexity_delta = 1\n",
    )
    .unwrap();
    assert!(EnforcementConfig::load(dir.path()).is_err());
}

/// Unknown top-level tables remain explicitly allowed so `rmc.toml` can host unrelated config.
#[test]
fn load_ignores_unknown_top_level_tables() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        r#"
[indexer]
enabled = true

[enforcement]
compile_required = true
"#,
    )
    .unwrap();

    let config = EnforcementConfig::load(dir.path()).unwrap();
    assert!(config.compile_required);
}

// ---- PR-21: BoundaryAllowlist parsing + matching -----------------------------------------

/// The allowlist parses from an array-of-tables (`[[enforcement.allowlist]]`); each entry's
/// omitted fields take their defaults (`origin`/`boundary` → `None`, `prefix` → `false`).
#[test]
fn allowlist_parses_from_array_of_tables_with_field_defaults() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        r#"
[[enforcement.allowlist]]
origin = "visibility"
boundary = "crate::legacy"
prefix = true

[[enforcement.allowlist]]
origin = "unsafe"
"#,
    )
    .unwrap();

    let config = EnforcementConfig::load(dir.path()).unwrap();
    assert_eq!(
        config.allowlist.entries,
        vec![
            BoundaryAllowlistEntry {
                origin: Some("visibility".to_string()),
                boundary: Some("crate::legacy".to_string()),
                prefix: true,
            },
            // Boundary omitted → None; prefix omitted → false (an origin-only exception).
            BoundaryAllowlistEntry {
                origin: Some("unsafe".to_string()),
                boundary: None,
                prefix: false,
            },
        ]
    );
}

/// A missing `allowlist` key yields the default empty allowlist (excuses nothing).
#[test]
fn allowlist_defaults_to_empty() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(CONFIG_FILE_NAME), "[enforcement]\n").unwrap();
    let config = EnforcementConfig::load(dir.path()).unwrap();
    assert!(config.allowlist.is_empty());
    assert!(
        config
            .allowlist
            .matches("visibility", Some("anything"))
            .is_none()
    );
}

fn allowlist(entries: Vec<BoundaryAllowlistEntry>) -> BoundaryAllowlist {
    BoundaryAllowlist { entries }
}

fn entry(origin: Option<&str>, boundary: Option<&str>, prefix: bool) -> BoundaryAllowlistEntry {
    BoundaryAllowlistEntry {
        origin: origin.map(str::to_string),
        boundary: boundary.map(str::to_string),
        prefix,
    }
}

#[test]
fn matches_exact_origin_and_boundary() {
    let al = allowlist(vec![entry(
        Some("visibility"),
        Some("crate::a::item"),
        false,
    )]);
    let hit = al
        .matches("visibility", Some("crate::a::item"))
        .expect("exact origin+boundary must hit");
    assert_eq!(hit.entry_index, 0);
    assert_eq!(hit.match_kind, BoundaryMatch::Exact);
    assert_eq!(hit.origin.as_deref(), Some("visibility"));
    assert_eq!(hit.boundary.as_deref(), Some("crate::a::item"));

    // A different boundary under the same origin does NOT match an exact entry.
    assert!(al.matches("visibility", Some("crate::a::other")).is_none());
    // A different origin at the same boundary does NOT match.
    assert!(al.matches("complexity", Some("crate::a::item")).is_none());
}

#[test]
fn matches_intentionally_requires_exact_emitted_spelling() {
    // Boundary allowlists match the exact public identifiers emitted by gate producers. There is
    // deliberately no trimming, case-folding, or separator normalization here: a configured entry
    // must copy the `reason.origin` and `reason.boundary` spelling it intends to sanction.
    let al = allowlist(vec![entry(
        Some("visibility"),
        Some("crate::legacy::item"),
        false,
    )]);

    assert!(
        al.matches("visibility", Some("crate::legacy::item"))
            .is_some()
    );
    assert!(
        al.matches("Visibility", Some("crate::legacy::item"))
            .is_none()
    );
    assert!(
        al.matches(" visibility", Some("crate::legacy::item"))
            .is_none()
    );
    assert!(
        al.matches("visibility", Some("crate::legacy::item "))
            .is_none()
    );
    assert!(
        al.matches("visibility", Some("crate/legacy/item"))
            .is_none()
    );
}

#[test]
fn matches_boundary_prefix_only_when_prefix_is_set() {
    let prefixed = allowlist(vec![entry(Some("visibility"), Some("crate::legacy"), true)]);
    let hit = prefixed
        .matches("visibility", Some("crate::legacy::deep::item"))
        .expect("a path under the prefix must hit");
    assert_eq!(hit.match_kind, BoundaryMatch::Prefix);
    // A boundary NOT under the prefix misses.
    assert!(
        prefixed
            .matches("visibility", Some("crate::other"))
            .is_none()
    );

    // The SAME entry without `prefix` would only match the exact string, not a descendant.
    let exact = allowlist(vec![entry(
        Some("visibility"),
        Some("crate::legacy"),
        false,
    )]);
    assert!(
        exact
            .matches("visibility", Some("crate::legacy::deep::item"))
            .is_none()
    );
    assert!(exact.matches("visibility", Some("crate::legacy")).is_some());
}

#[test]
fn prefix_matches_only_at_a_path_component_boundary() {
    // PR-21 review fix: a prefix entry must match only at a `::`/`/` component boundary — never a
    // sibling whose name merely starts with the pattern TEXT (that was an over-broad bypass).
    let prefixed = allowlist(vec![entry(Some("visibility"), Some("crate::legacy"), true)]);
    assert!(
        prefixed
            .matches("visibility", Some("crate::legacy"))
            .is_some()
    );
    assert!(
        prefixed
            .matches("visibility", Some("crate::legacy::a"))
            .is_some()
    );
    // Substring siblings MISS.
    assert!(
        prefixed
            .matches("visibility", Some("crate::legacy_secret"))
            .is_none()
    );
    assert!(
        prefixed
            .matches("visibility", Some("crate::legacyish"))
            .is_none()
    );
    // File-path boundaries match only at a `/` component too.
    let files = allowlist(vec![entry(Some("visibility"), Some("src/legacy"), true)]);
    assert!(
        files
            .matches("visibility", Some("src/legacy/mod.rs"))
            .is_some()
    );
    assert!(
        files
            .matches("visibility", Some("src/legacy_v2.rs"))
            .is_none()
    );
    // An empty prefix pattern excuses NOTHING (never a blanket bypass).
    let empty = allowlist(vec![entry(Some("visibility"), Some(""), true)]);
    assert!(empty.matches("visibility", Some("anything")).is_none());
}

#[test]
fn origin_only_entry_matches_any_boundary_including_none() {
    // An entry with an origin but no boundary excuses every finding of that origin — e.g. an
    // `unsafe` finding, which carries no boundary at all.
    let al = allowlist(vec![entry(Some("unsafe"), None, false)]);
    let hit = al
        .matches("unsafe", None)
        .expect("origin-only matches a boundaryless finding");
    assert_eq!(hit.match_kind, BoundaryMatch::OriginOnly);
    assert!(hit.boundary.is_none());
    assert!(al.matches("unsafe", Some("anything")).is_some());
    // But not a different origin.
    assert!(al.matches("visibility", None).is_none());
}

#[test]
fn boundary_required_but_finding_has_none_misses() {
    // An entry demanding a specific boundary cannot excuse a finding that carries no boundary.
    let al = allowlist(vec![entry(Some("unsafe"), Some("crate::x"), false)]);
    assert!(al.matches("unsafe", None).is_none());
}

#[test]
fn boundary_only_entry_matches_across_origins() {
    // No origin constraint → the entry excuses that boundary regardless of which gate produced it.
    let al = allowlist(vec![entry(None, Some("crate::a::item"), false)]);
    assert_eq!(
        al.matches("visibility", Some("crate::a::item"))
            .map(|h| h.match_kind),
        Some(BoundaryMatch::Exact)
    );
    assert_eq!(
        al.matches("complexity", Some("crate::a::item"))
            .map(|h| h.match_kind),
        Some(BoundaryMatch::Exact)
    );
}

#[test]
fn empty_entry_excuses_nothing_failsafe() {
    // A constraint-less entry (origin + boundary both absent) is fail-safe: it never matches, so
    // a typoed/blank entry can't become a blanket bypass.
    let al = allowlist(vec![entry(None, None, false)]);
    assert!(al.matches("visibility", Some("crate::a")).is_none());
    assert!(al.matches("unsafe", None).is_none());
}

#[test]
fn matches_returns_the_first_matching_entry_index() {
    // Two entries both match; the FIRST (index 0) wins, so the recorded provenance is stable.
    let al = allowlist(vec![
        entry(Some("visibility"), Some("crate::a"), true),
        entry(None, Some("crate::a::item"), false),
    ]);
    let hit = al
        .matches("visibility", Some("crate::a::item"))
        .expect("both entries match");
    assert_eq!(hit.entry_index, 0, "first matching entry wins");
    assert_eq!(hit.match_kind, BoundaryMatch::Prefix);
}

#[test]
fn load_parses_body_preflight_policy() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
            dir.path().join(CONFIG_FILE_NAME),
            "[enforcement.body_preflight]\nforbid_unsafe = true\nforbid_panic = true\nforbid_unwrap = true\nmax_nesting = 4\nmax_loc = 80\nmax_complexity = 12\n",
        )
        .unwrap();

    let policy = EnforcementConfig::load(dir.path()).unwrap().body_preflight;
    assert!(policy.forbid_unsafe && policy.forbid_panic && policy.forbid_unwrap);
    assert_eq!(policy.max_nesting, Some(4));
    assert_eq!(policy.max_loc, Some(80));
    assert_eq!(policy.max_complexity, Some(12));
}
