// rmc-boundary: test-tooling
//! The real standalone executable and MCP share one admitted writer profile.
//! Set RUST_EDIT_CLI_TEST_BIN to a rust-edit binary built with process-test-support.
//! These tests are ignored in the ordinary crate run. The interop gate runs them with --ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rmc_edit_driver::{EditError, EditVerb, VerbTarget};
use rmc_graph_build::native::CompilationDomain;
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceDiscovery, SourceOwnership,
    SourceRootInput, UnitInputSet, UnitInputs,
};
use rmc_runtime::{ActEdit, BuildInputPolicy, RuntimeState, WORKSPACE_SESSION_BUSY};
use rmc_workspace_fs::{ArtifactRoot, WorkspaceFs, WorkspaceRoot};
use serde_json::Value;
use sha2::{Digest, Sha256};

const ORIGINAL: &str = "pub fn value() -> u32 { 1 }\n";

struct Fixture {
    directory: tempfile::TempDir,
    binary: PathBuf,
    workspace_path: PathBuf,
    workspace: WorkspaceFs,
    artifacts: PathBuf,
    inputs_directory: PathBuf,
    inputs_file: PathBuf,
    request_file: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let binary = std::env::var_os("RUST_EDIT_CLI_TEST_BIN")
            .map(PathBuf::from)
            .context(
                "set RUST_EDIT_CLI_TEST_BIN to the process-test-support rust-edit executable",
            )?;
        anyhow::ensure!(
            binary.is_file(),
            "CLI test binary does not exist: {}",
            binary.display()
        );
        let target =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/edit-cli-coexistence");
        std::fs::create_dir_all(&target)?;
        let target = std::fs::canonicalize(target)?;
        let directory = tempfile::tempdir_in(target)?;
        let workspace_path = directory.path().join("workspace");
        let artifacts = directory.path().join("artifacts");
        let inputs_directory = directory.path().join("inputs");
        std::fs::create_dir_all(workspace_path.join("src"))?;
        std::fs::create_dir(&artifacts)?;
        std::fs::create_dir(&inputs_directory)?;
        std::fs::write(workspace_path.join("src/lib.rs"), ORIGINAL)?;
        let workspace_path = std::fs::canonicalize(workspace_path)?;
        let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
        let inputs_file = inputs_directory.join(format!(
            "{}.json",
            rmc_graph_store::workspace_layout_key(workspace.identity())
        ));
        let inputs = UnitInputSet {
            schema: 1,
            producer: ProducerIdentity {
                producer: "edit-cli-coexistence".into(),
                compiler: "supplied-compiler-v1".into(),
                bridge: "supplied-bridge-v1".into(),
            },
            host_triple: "x86_64-unknown-linux-gnu".into(),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            source_roots: vec![SourceRootInput {
                id: "workspace".into(),
                path: workspace_path.display().to_string(),
                ownership: SourceOwnership::Workspace,
            }],
            units: vec![UnitInputs {
                external_aliases: Default::default(),
                cfg_profile: None,
                external_names: Default::default(),
                id: "fixture-lib".into(),
                package_id: "fixture@1".into(),
                package_name: "fixture".into(),
                crate_name: "fixture".into(),
                target_name: "fixture".into(),
                target_kind: "lib".into(),
                source_root: "workspace".into(),
                root: "src/lib.rs".into(),
                edition: "2021".into(),
                target_triple: "x86_64-unknown-linux-gnu".into(),
                domain: CompilationDomain::Target,
                cfg: BTreeSet::new(),
                cfg_completeness: InputCompleteness::Complete,
                features: BTreeSet::new(),
                check_cfg: BTreeSet::new(),
                semantic_options: BTreeMap::new(),
                dependency_aliases: BTreeMap::new(),
                sources: BTreeMap::from([(
                    "src/lib.rs".into(),
                    Sha256::digest(ORIGINAL.as_bytes()).into(),
                )]),
                discovery: vec![
                    SourceDiscovery::Absent {
                        path: "src/fresh.rs".into(),
                    },
                    SourceDiscovery::Absent {
                        path: "src/fresh/mod.rs".into(),
                    },
                ],
                generated: GeneratedInputs {
                    completeness: InputCompleteness::Complete,
                    ..Default::default()
                },
            }],
            declared_digest: None,
            cfg_profiles: Default::default(),
            external_packages: Default::default(),
        };
        std::fs::write(&inputs_file, serde_json::to_vec(&inputs)?)?;
        let request_file = directory.path().join("request.json");
        std::fs::write(
            &request_file,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "operation": Self::operation(2),
            }))?,
        )?;
        Ok(Self {
            directory,
            binary,
            workspace_path,
            workspace,
            artifacts,
            inputs_directory,
            inputs_file,
            request_file,
        })
    }

    fn operation(value: u32) -> EditVerb {
        EditVerb::ModifyBody {
            target: VerbTarget::Qualified("fixture::value".into()),
            replacement_body: format!("{{ {value} }}"),
        }
    }

    fn runtime(&self) -> Result<RuntimeState> {
        RuntimeState::standalone_with_input_policy(
            ArtifactRoot::open(&self.artifacts)?,
            BuildInputPolicy::UnitInputs(Some(self.inputs_directory.clone())),
        )
    }

    fn command(&self, command: &str) -> Command {
        let mut child = Command::new(&self.binary);
        child
            .arg(command)
            .arg("--workspace")
            .arg(&self.workspace_path)
            .arg("--artifact-root")
            .arg(&self.artifacts)
            .env_remove("RMC_EDIT_CLI_TEST_READY")
            .env_remove("RMC_EDIT_CLI_TEST_RELEASE");
        if command != "recover" {
            child.arg("--inputs").arg(&self.inputs_file);
        }
        if matches!(command, "check" | "apply") {
            child.arg("--request").arg(&self.request_file);
        }
        child
    }

    fn run(&self, command: &str, expected_exit: i32) -> Result<Value> {
        let output = self.command(command).output()?;
        assert_eq!(
            output.status.code(),
            Some(expected_exit),
            "{command}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn write_request(&self, operation: &EditVerb) -> Result<()> {
        std::fs::write(
            &self.request_file,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1, "operation": operation,
            }))?,
        )?;
        Ok(())
    }

    fn graph_id(&self) -> Result<Option<String>> {
        let artifacts = ArtifactRoot::open(&self.artifacts)?.handle();
        let store =
            rmc_graph_store::GraphStoreRoot::new(artifacts)?.for_workspace(&self.workspace)?;
        Ok(rmc_graph_store::open_current(&store)?.map(|snapshot| snapshot.graph_id().to_owned()))
    }

    fn source(&self) -> Result<String> {
        Ok(std::fs::read_to_string(
            self.workspace_path.join("src/lib.rs"),
        )?)
    }

    fn staged_apply(&self) -> Result<HeldCli> {
        let ready = self.directory.path().join("cli-ready");
        let release = self.directory.path().join("cli-release");
        let stdout = self.directory.path().join("cli-stdout");
        let stderr = self.directory.path().join("cli-stderr");
        let child = self
            .command("apply")
            .env("RMC_EDIT_CLI_TEST_READY", &ready)
            .env("RMC_EDIT_CLI_TEST_RELEASE", &release)
            .stdout(Stdio::from(std::fs::File::create(&stdout)?))
            .stderr(Stdio::from(std::fs::File::create(&stderr)?))
            .spawn()?;
        let mut held = HeldCli {
            child,
            ready,
            release,
            stdout,
            stderr,
        };
        held.wait_ready()?;
        Ok(held)
    }
}

struct HeldCli {
    child: Child,
    ready: PathBuf,
    release: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl HeldCli {
    fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.ready.is_file() {
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!(
                    "CLI exited before its apply hook: {status}; stdout={}; stderr={}",
                    std::fs::read_to_string(&self.stdout)?,
                    std::fs::read_to_string(&self.stderr)?
                );
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "CLI did not reach the staged apply hook"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn wait(&mut self) -> Result<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "CLI did not finish after release"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(mut self) -> Result<Value> {
        std::fs::write(&self.release, b"release")?;
        let status = self.wait()?;
        assert!(
            status.success(),
            "CLI apply failed: stdout={}; stderr={}",
            std::fs::read_to_string(&self.stdout)?,
            std::fs::read_to_string(&self.stderr)?
        );
        Ok(serde_json::from_slice(&std::fs::read(&self.stdout)?)?)
    }

    fn interrupt(mut self) -> Result<()> {
        self.child.kill()?;
        let status = self.child.wait()?;
        assert!(!status.success());
        Ok(())
    }
}

impl Drop for HeldCli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn tree_files(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn visit(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                visit(root, &path, files)?;
            } else {
                files.insert(path.strip_prefix(root)?.to_path_buf(), std::fs::read(path)?);
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files)?;
    Ok(files)
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn idle_mcp_does_not_block_cli_and_active_writer_holds_lease() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.run("prepare", 0)?;
    let runtime = fixture.runtime()?;
    // MCP `check_edit` and `simulate_edit` release their per-call leases immediately on return.
    runtime
        .check_edit(&fixture.workspace_path, &Fixture::operation(2))
        .await?;
    runtime
        .simulate_edit(&fixture.workspace_path, &Fixture::operation(2))
        .await?;

    // Idle MCP holds zero OS writer leases: CLI commands succeed without clearing MCP state.
    fixture.run("prepare", 0)?;
    fixture.run("check", 0)?;
    fixture.run("recover", 0)?;
    let applied = fixture.run("apply", 0)?;
    assert_eq!(applied["source_state"], "committed");
    assert_eq!(applied["freshness"], "current");
    assert_eq!(fixture.source()?, "pub fn value() -> u32 { 2 }\n");

    // While an active MCP writer holds the per-call lease, CLI commands refuse busy with zero writes.
    let guard = runtime
        .workspace_locks()
        .lock_exclusive_root(&fixture.workspace, &fixture.workspace_path)
        .await;
    let active_lease = runtime
        .edit_sessions()
        .lease_under(&guard, runtime.artifact_root())?;
    let before = tree_files(&fixture.workspace_path)?;
    for command in ["prepare", "check", "apply", "recover"] {
        let report = fixture.run(command, 3)?;
        assert_eq!(report["error"]["code"], "workspace_session_busy");
        assert_eq!(report["source_state"], "unchanged");
        assert_eq!(tree_files(&fixture.workspace_path)?, before);
    }
    drop(active_lease);
    drop(guard);

    // Immediately after the active writer finishes, both CLI and MCP proceed cleanly.
    fixture.run("check", 0)?;
    runtime
        .check_edit(&fixture.workspace_path, &Fixture::operation(3))
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn cli_staged_apply_blocks_mcp_before_recovery_and_commits_once() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.run("prepare", 0)?;
    let runtime = fixture.runtime()?;
    let held = fixture.staged_apply()?;
    let source_before = tree_files(&fixture.workspace_path)?;
    let artifacts_before = tree_files(&fixture.artifacts)?;
    let error = runtime
        .act_edit(&fixture.workspace_path, &Fixture::operation(99), None)
        .await
        .expect_err("MCP must refuse before recovery touches the CLI's staged transaction");
    assert!(
        format!("{error:#}").contains(WORKSPACE_SESSION_BUSY),
        "{error:#}"
    );
    let error = runtime
        .simulate_edit(&fixture.workspace_path, &Fixture::operation(99))
        .await
        .expect_err("cold simulate must refuse before graph construction");
    assert!(
        format!("{error:#}").contains(WORKSPACE_SESSION_BUSY),
        "{error:#}"
    );
    let error = runtime
        .check_edit(&fixture.workspace_path, &Fixture::operation(99))
        .await
        .expect_err("cold check must refuse before session admission");
    assert!(
        format!("{error:#}").contains(WORKSPACE_SESSION_BUSY),
        "{error:#}"
    );
    assert_eq!(tree_files(&fixture.workspace_path)?, source_before);
    assert_eq!(tree_files(&fixture.artifacts)?, artifacts_before);
    assert_eq!(fixture.source()?, ORIGINAL);
    let applied = held.finish()?;
    assert_eq!(applied["source_state"], "committed");
    assert_eq!(applied["freshness"], "current");
    assert_eq!(fixture.source()?, "pub fn value() -> u32 { 2 }\n");
    runtime
        .check_edit(&fixture.workspace_path, &Fixture::operation(3))
        .await?;
    Ok(())
}

#[test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
fn interrupted_cli_stage_recovers_without_replaying_the_request() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.run("prepare", 0)?;
    let held = fixture.staged_apply()?;
    let busy = fixture.run("recover", 3)?;
    assert_eq!(busy["error"]["code"], "workspace_session_busy");
    held.interrupt()?;
    assert_eq!(fixture.source()?, ORIGINAL);
    fixture.run("check", 3)?;
    let recovered = fixture.run("recover", 0)?;
    assert_eq!(recovered["recovery_performed"], true);
    assert_eq!(
        fixture.source()?,
        ORIGINAL,
        "recovery must not replay the interrupted CLI request"
    );
    assert_eq!(
        tree_files(&fixture.workspace_path)?.len(),
        1,
        "recovery removes the staged sibling"
    );
    let repeated = fixture.run("recover", 0)?;
    assert_eq!(repeated["recovery_performed"], false);
    fixture.run("check", 0)?;
    assert_eq!(fixture.source()?, ORIGINAL);
    Ok(())
}

// Compare only shared semantics. MCP additionally reports tokens, environment policy, search,
// and host-specific setup instructions; root identities and graph IDs also differ between fixtures.
#[derive(Debug, PartialEq, Eq)]
struct SharedApplyOutcome {
    applied: bool,
    graph_current: bool,
    recovered: bool,
}

impl SharedApplyOutcome {
    fn cli(report: &Value) -> Self {
        assert!(
            matches!(
                report["status"].as_str(),
                Some("applied" | "applied_needs_refresh")
            ),
            "{report}"
        );
        Self {
            applied: report["source_state"] == "committed",
            graph_current: report["freshness"] == "current",
            recovered: report["recovery_performed"]
                .as_bool()
                .expect("CLI recovery result"),
        }
    }

    fn mcp(report: &ActEdit) -> Self {
        let ActEdit::Applied {
            applied,
            freshness,
            recovered_prior_transaction,
            ..
        } = report
        else {
            panic!("expected an applied MCP result: {report:?}");
        };
        Self {
            applied: *applied,
            graph_current: !freshness.graph.needed || freshness.graph.succeeded,
            recovered: *recovered_prior_transaction,
        }
    }
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn mcp_and_cli_apply_same_request_with_equal_source_and_freshness() -> Result<()> {
    let cli = Fixture::new()?;
    let mcp = Fixture::new()?;
    cli.run("prepare", 0)?;
    mcp.run("prepare", 0)?;
    assert_eq!(
        tree_files(&cli.workspace_path)?,
        tree_files(&mcp.workspace_path)?
    );
    let runtime = mcp.runtime()?;
    let cli_report = cli.run("apply", 0)?;
    let mcp_report = runtime
        .act_edit(&mcp.workspace_path, &Fixture::operation(2), None)
        .await?;
    let expected = SharedApplyOutcome {
        applied: true,
        graph_current: true,
        recovered: false,
    };
    assert_eq!(SharedApplyOutcome::cli(&cli_report), expected);
    assert_eq!(SharedApplyOutcome::mcp(&mcp_report), expected);
    assert_eq!(
        tree_files(&cli.workspace_path)?,
        tree_files(&mcp.workspace_path)?
    );
    assert_eq!(cli.source()?, "pub fn value() -> u32 { 2 }\n");
    Ok(())
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn mcp_and_cli_enforce_project_policy_and_reject_invalid_configuration() -> Result<()> {
    let cli = Fixture::new()?;
    let mcp = Fixture::new()?;
    cli.run("prepare", 0)?;
    mcp.run("prepare", 0)?;
    let cli_graph = cli.graph_id()?;
    let mcp_graph = mcp.graph_id()?;
    let runtime = mcp.runtime()?;
    let operation = EditVerb::ModifyBody {
        target: VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ unsafe { 2 } }".into(),
    };
    cli.write_request(&operation)?;
    let config = "[enforcement.body_preflight]\nforbid_unsafe = true\n";
    for fixture in [&cli, &mcp] {
        std::fs::write(fixture.workspace_path.join("rmc.toml"), config)?;
    }
    let before = tree_files(&cli.workspace_path)?;
    for command in ["check", "apply"] {
        let cli_report = cli.run(command, 3)?;
        assert_eq!(cli_report["source_state"], "unchanged");
        let cli_findings = cli_report["error"]["refusal"]["requirements"]
            .as_array()
            .context("CLI body policy requirements")?
            .iter()
            .map(|requirement| requirement["kind"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let error = if command == "check" {
            runtime
                .check_edit(&mcp.workspace_path, &operation)
                .await
                .expect_err("MCP check must enforce project policy")
        } else {
            runtime
                .act_edit(&mcp.workspace_path, &operation, None)
                .await
                .expect_err("MCP apply must enforce project policy")
        };
        let Some(EditError::BodyPreflight { findings }) = error.downcast_ref::<EditError>() else {
            anyhow::bail!("MCP did not return a body policy refusal: {error:#}");
        };
        let mcp_findings = findings
            .iter()
            .map(|finding| finding.code.clone())
            .collect::<Vec<_>>();
        assert_eq!(cli_findings, vec!["unsafe_forbidden".to_owned()]);
        assert_eq!(cli_findings, mcp_findings);
        assert_eq!(tree_files(&cli.workspace_path)?, before);
        assert_eq!(tree_files(&mcp.workspace_path)?, before);
    }
    for invalid in [
        "[enforcement.body_preflight]\nforbid_unsafe = 'true'\n",
        "[enforcement.body_prefligth]\nforbid_unsafe = true\n",
        "[body_preflight]\nforbid_unsafe = true\n",
    ] {
        for fixture in [&cli, &mcp] {
            std::fs::write(fixture.workspace_path.join("rmc.toml"), invalid)?;
        }
        let before = tree_files(&cli.workspace_path)?;
        let output = cli.command("apply").output()?;
        assert!(
            !output.status.success(),
            "invalid project configuration must stop CLI apply: {invalid}"
        );
        let cli_report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(cli_report["source_state"], "unchanged");
        runtime
            .act_edit(&mcp.workspace_path, &operation, None)
            .await
            .expect_err("invalid project configuration must stop MCP apply");
        assert_eq!(tree_files(&cli.workspace_path)?, before);
        assert_eq!(tree_files(&mcp.workspace_path)?, before);
        assert_eq!(cli.graph_id()?, cli_graph);
        assert_eq!(mcp.graph_id()?, mcp_graph);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn stale_snapshot_modes_preserve_cli_prepare_and_mcp_token_refusal() -> Result<()> {
    let cli = Fixture::new()?;
    let mcp = Fixture::new()?;
    cli.run("prepare", 0)?;
    mcp.run("prepare", 0)?;
    let cli_graph = cli.graph_id()?;
    let mcp_graph = mcp.graph_id()?;
    let runtime = mcp.runtime()?;
    let operation = Fixture::operation(2);
    let token = runtime
        .simulate_edit(&mcp.workspace_path, &operation)
        .await?
        .token;
    for fixture in [&cli, &mcp] {
        std::fs::write(
            fixture.workspace_path.join("src/lib.rs"),
            "pub fn value() -> u32 { 9 }\n",
        )?;
    }
    let before = tree_files(&cli.workspace_path)?;
    let refused = cli.run("apply", 3)?;
    assert_eq!(refused["source_state"], "unchanged");
    assert_eq!(refused["freshness"], "preparation_required");
    let tokened = runtime
        .act_edit(&mcp.workspace_path, &operation, Some(token))
        .await?;
    assert!(
        matches!(&tokened, ActEdit::Refused { reason, .. } if reason.contains("re-simulate")),
        "a stale token must not rebuild or apply: {tokened:?}"
    );
    assert_eq!(tree_files(&cli.workspace_path)?, before);
    assert_eq!(tree_files(&mcp.workspace_path)?, before);
    assert_eq!(cli.graph_id()?, cli_graph);
    assert_eq!(mcp.graph_id()?, mcp_graph);
    // Immediate MCP edits can prepare stale snapshots. The CLI requires an explicit prepare first.
    let mcp_report = runtime
        .act_edit(&mcp.workspace_path, &operation, None)
        .await?;
    assert_eq!(
        SharedApplyOutcome::mcp(&mcp_report),
        SharedApplyOutcome {
            applied: true,
            graph_current: true,
            recovered: false,
        }
    );
    assert_eq!(tree_files(&cli.workspace_path)?, before);
    cli.run("prepare", 0)?;
    let cli_report = cli.run("apply", 0)?;
    assert_eq!(
        SharedApplyOutcome::cli(&cli_report),
        SharedApplyOutcome::mcp(&mcp_report)
    );
    assert_eq!(
        tree_files(&cli.workspace_path)?,
        tree_files(&mcp.workspace_path)?
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn mcp_and_cli_keep_structural_edit_when_refresh_requires_capture() -> Result<()> {
    let cli = Fixture::new()?;
    let mcp = Fixture::new()?;
    cli.run("prepare", 0)?;
    mcp.run("prepare", 0)?;
    let operation = EditVerb::CreateModule {
        parent_module: VerbTarget::Qualified("fixture".into()),
        module_name: "fresh".into(),
    };
    cli.write_request(&operation)?;
    let runtime = mcp.runtime()?;
    let cli_report = cli.run("apply", 4)?;
    let mcp_report = runtime
        .act_edit(&mcp.workspace_path, &operation, None)
        .await?;
    let expected = SharedApplyOutcome {
        applied: true,
        graph_current: false,
        recovered: false,
    };
    assert_eq!(SharedApplyOutcome::cli(&cli_report), expected);
    assert_eq!(SharedApplyOutcome::mcp(&mcp_report), expected);
    let ActEdit::Applied {
        freshness,
        refresh_setup: Some(setup),
        ..
    } = &mcp_report
    else {
        anyhow::bail!("MCP must keep its typed postcommit setup result: {mcp_report:?}");
    };
    assert!(freshness.graph.needed && freshness.graph.attempted && !freshness.graph.succeeded);
    assert_eq!(setup.reason, "sources_changed");
    assert_eq!(cli_report["status"], "applied_needs_refresh");
    assert_eq!(
        tree_files(&cli.workspace_path)?,
        tree_files(&mcp.workspace_path)?
    );
    assert!(cli.workspace_path.join("src/fresh.rs").is_file());
    assert_eq!(cli.source()?.matches("mod fresh;").count(), 1);
    Ok(())
}

#[tokio::test]
#[ignore = "needs RUST_EDIT_CLI_TEST_BIN"]
async fn mcp_and_cli_recover_interrupted_stage_before_the_next_request() -> Result<()> {
    let cli = Fixture::new()?;
    let mcp = Fixture::new()?;
    cli.run("prepare", 0)?;
    mcp.run("prepare", 0)?;
    // Leave identical precommit journal states. Neither path may replay the interrupted { 2 } edit.
    cli.staged_apply()?.interrupt()?;
    mcp.staged_apply()?.interrupt()?;
    assert_eq!(cli.source()?, ORIGINAL);
    assert_eq!(mcp.source()?, ORIGINAL);
    let operation = Fixture::operation(3);
    cli.write_request(&operation)?;
    let runtime = mcp.runtime()?;
    let cli_report = cli.run("apply", 0)?;
    let mcp_report = runtime
        .act_edit(&mcp.workspace_path, &operation, None)
        .await?;
    let expected = SharedApplyOutcome {
        applied: true,
        graph_current: true,
        recovered: true,
    };
    assert_eq!(SharedApplyOutcome::cli(&cli_report), expected);
    assert_eq!(SharedApplyOutcome::mcp(&mcp_report), expected);
    assert_eq!(
        tree_files(&cli.workspace_path)?,
        tree_files(&mcp.workspace_path)?
    );
    assert_eq!(cli.source()?, "pub fn value() -> u32 { 3 }\n");
    assert_eq!(
        tree_files(&cli.workspace_path)?.len(),
        1,
        "recovery removes transaction stage files"
    );
    Ok(())
}
