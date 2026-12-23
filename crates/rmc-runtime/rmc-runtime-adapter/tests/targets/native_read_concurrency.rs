//! P10 R-c: real native snapshot responses stay under their guard through rendering.
//! Supplied inputs keep these fixtures process-free; ordering uses signals, never sleeps.
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rmc_graph_build::native::{CompilationDomain, PlanningProcessObserver};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceOwnership, SourceRootInput,
    UnitInputSet, UnitInputs,
};
use rmc_graph_build::{BuildOptions, UnitPlanSource};
use rmc_graph_query::calls::CallConfidence;
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_query::{SnapshotCallsExt, SnapshotSemanticFactsExt};
#[cfg(feature = "rust-edit")]
use rmc_runtime::ActEdit;
use rmc_runtime::readiness::{ReadinessEvidence, SessionSource, SnapshotRead, SnapshotState};
use rmc_runtime::{
    ArtifactRoot, ReadFreshness, RuntimeState, WORKSPACE_READ_LIMIT, WorkspaceFs,
    WorkspaceLockGuard,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

const HANG: Duration = Duration::from_secs(60);
const MAX_READERS: usize = 12;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const OLD: &str = "#![no_implicit_prelude]\npub fn leaf() -> u32 { 1 }\npub fn caller() -> u32 { leaf() }\npub fn target() -> u32 { 7 }\n";
const NEW: &str = "#![no_implicit_prelude]\npub fn leaf() -> u32 { 1 }\npub fn replacement() -> u32 { 2 }\npub fn caller() -> u32 { replacement() }\npub fn target() -> u32 { 7 }\n";

#[derive(Clone)]
struct NativeWorkspace {
    root: WorkspaceFs,
    label: PathBuf,
    source: PathBuf,
    graph_id: String,
}
struct Fixture {
    _directory: tempfile::TempDir,
    runtime: RuntimeState,
    a: NativeWorkspace,
    b: NativeWorkspace,
}

fn inputs(label: &std::path::Path, source: &str) -> UnitInputSet {
    UnitInputSet {
        schema: 1,
        producer: ProducerIdentity {
            producer: "native-read-concurrency-v1".into(),
            compiler: "supplied-compiler-v1".into(),
            bridge: "supplied-bridge-v1".into(),
        },
        host_triple: "fixture-target".into(),
        target_triple: "fixture-target".into(),
        source_roots: vec![SourceRootInput {
            id: "workspace".into(),
            path: label.display().to_string(),
            ownership: SourceOwnership::Workspace,
        }],
        units: vec![UnitInputs {
            external_aliases: Default::default(),
            cfg_profile: None,
            external_names: Default::default(),
            id: "fixture".into(),
            package_id: "fixture@1".into(),
            package_name: "fixture".into(),
            crate_name: "fixture".into(),
            target_name: "fixture".into(),
            target_kind: "lib".into(),
            source_root: "workspace".into(),
            root: "src/lib.rs".into(),
            edition: "2021".into(),
            target_triple: "fixture-target".into(),
            domain: CompilationDomain::Target,
            cfg: BTreeSet::new(),
            cfg_completeness: InputCompleteness::Complete,
            features: BTreeSet::new(),
            check_cfg: BTreeSet::new(),
            semantic_options: BTreeMap::new(),
            dependency_aliases: BTreeMap::new(),
            sources: BTreeMap::from([(
                "src/lib.rs".into(),
                Sha256::digest(source.as_bytes()).into(),
            )]),
            discovery: Vec::new(),
            generated: GeneratedInputs {
                completeness: InputCompleteness::Complete,
                ..Default::default()
            },
        }],
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
    }
}

/// Install thread-local probes only around one synchronous section, never across an await.
fn without_processes<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    let planning = PlanningProcessObserver::install(true);
    let fingerprint = rmc_graph_store::fingerprint::deny_processes_for_test();
    let result = work();
    ensure!(
        planning.attempts() == 0 && fingerprint.attempts() == 0,
        "the explicit read fixture attempted a process"
    );
    result
}

impl Fixture {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let artifacts = directory.path().join("artifacts");
        std::fs::create_dir(&artifacts)?;
        let runtime = RuntimeState::standalone_with_build_options(
            ArtifactRoot::open(&artifacts)?,
            BuildOptions::default(),
        )?;
        let add = |name: &str| -> Result<NativeWorkspace> {
            let label = directory.path().join(name);
            std::fs::create_dir_all(label.join("src"))?;
            let source = label.join("src/lib.rs");
            // There is no Cargo.toml: all units and source hashes are supplied.
            std::fs::write(&source, OLD)?;
            let root = runtime.admit_workspace(&label)?;
            let options = BuildOptions {
                plan_source: UnitPlanSource::Explicit(inputs(&label, OLD)),
                ..Default::default()
            };
            runtime.set_build_options(&root, options.clone());
            let built = without_processes(|| runtime.build_graph_snapshot(&root, options))?;
            ensure!(!built.reused, "a new fixture must extract a native graph");
            Ok(NativeWorkspace {
                root,
                label,
                source,
                graph_id: built.graph_id,
            })
        };
        let (a, b) = (add("a")?, add("b")?);
        Ok(Self {
            _directory: directory,
            runtime,
            a,
            b,
        })
    }
}

fn on_runtime<T>(workers: usize, work: impl Future<Output = Result<T>>) -> Result<T> {
    ensure!(
        (1..=MAX_READERS).contains(&workers),
        "bounded test worker count"
    );
    // The main thread is the async driver; only this bounded pool performs blocking work.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(workers)
        .enable_time()
        .build()
        .context("build the bounded test runtime")?;
    let result = runtime.block_on(async { tokio::time::timeout(HANG, work).await });
    result.context("native reader scenario exceeded its hang bound")?
}

fn observe<'g>(runtime: &RuntimeState, guard: &'g WorkspaceLockGuard) -> Result<SnapshotRead<'g>> {
    without_processes(|| {
        let evidence = ReadinessEvidence::observe(runtime, guard, SessionSource::Observe, None)?;
        let read = SnapshotRead::new(guard, evidence)?;
        ensure!(
            matches!(
                read.assess(&rmc_runtime::automatic_embedding_backend())
                    .snapshot_state,
                SnapshotState::Fresh
            ),
            "fixture snapshot is fresh"
        );
        Ok(read)
    })
}

#[derive(Serialize)]
struct SignatureWire {
    type_table: [u8; 32],
    origin: [u8; 32],
    proof: Option<[u8; 32]>,
}
#[derive(Serialize)]
struct FactsWire {
    typed_signature: SignatureWire,
}
#[derive(Serialize)]
struct RenderedResponse<'a> {
    graph_id: &'a str,
    semantic_model_digest: &'a str,
    target_name: &'a str,
    semantic_facts: FactsWire,
    typed_call_count: usize,
    caller_count: usize,
    session_freshness: ReadFreshness,
    complete_facts_encoding: &'static str,
    complete_facts: &'a [u8],
}

/// Serialize real typed calls, their proofs and origins, signature facts, and legacy callers from
/// the one evidence snapshot. Both the queries and the last output byte stay under the guard.
fn render(read: &SnapshotRead<'_>) -> Result<Vec<u8>> {
    without_processes(|| {
        let snapshot = read
            .snapshot()
            .context("the response has a native snapshot")?;
        let caller = snapshot
            .lookup_by_qualified_name("fixture::caller")?
            .context("caller is published")?
            .0;
        let calls = snapshot.typed_calls_from(caller, SemanticReadLimits::default())?;
        ensure!(
            !calls.truncated && calls.typed_calls.len() == 1,
            "one complete bounded native call read"
        );
        let call = &calls.typed_calls[0];
        ensure!(
            call.confidence == CallConfidence::ProvedStatic && call.proof.is_some(),
            "the published call is proved static"
        );
        let target = call
            .call
            .target
            .context("static call has a selected target")?;
        let target_name = snapshot
            .read_txn()?
            .node(target)?
            .context("selected target is published")?
            .qualified_name;
        let facts = snapshot.node_semantic_facts(caller, SemanticReadLimits::default())?;
        ensure!(
            facts.typed_signature.is_some() && !facts.truncated,
            "published typed signature is read without truncation"
        );
        let callers = snapshot.who_calls(target)?;
        ensure!(
            callers.len() == 1
                && callers[0].caller_qualified_name.as_deref() == Some("fixture::caller"),
            "legacy caller query agrees with the native target"
        );
        // Typed facts contain non-string map keys. Preserve the complete query results as binary,
        // rather than asking JSON to project or omit those maps. Readable claims stay beside it.
        let complete_facts = bincode::serialize(&(&calls, &facts, &callers))?;
        let signature = facts
            .typed_signature
            .as_ref()
            .context("the readable signature was proved present above")?;
        let bytes = serde_json::to_vec(&RenderedResponse {
            graph_id: snapshot.graph_id(),
            semantic_model_digest: &snapshot.manifest().semantic_model_digest,
            target_name: &target_name,
            semantic_facts: FactsWire {
                typed_signature: SignatureWire {
                    type_table: signature.type_table,
                    origin: signature.origin,
                    proof: signature.proof,
                },
            },
            typed_call_count: calls.typed_calls.len(),
            caller_count: callers.len(),
            session_freshness: read.session().freshness,
            complete_facts_encoding: "bincode 1.3 (CallFactReads, NodeSemanticFacts, legacy callers)",
            complete_facts: &complete_facts,
        })?;
        ensure!(
            bytes.len() <= MAX_RESPONSE_BYTES,
            "bounded serialized fixture response"
        );
        let wire: Value = serde_json::from_slice(&bytes)?;
        let rendered_facts: Vec<u8> = serde_json::from_value(wire["complete_facts"].clone())?;
        assert_eq!(
            rendered_facts,
            bincode::serialize(&(&calls, &facts, &callers))?,
            "the last rendered byte preserves every queried fact under the live guard"
        );
        Ok(bytes)
    })
}

async fn response(runtime: RuntimeState, workspace: NativeWorkspace) -> Result<Vec<u8>> {
    let guard = runtime
        .workspace_locks()
        .lock_shared_root(&workspace.root, &workspace.label)
        .await;
    let (guard, bytes) = guard
        .run_blocking(move |guard| render(&observe(&runtime, guard)?))
        .await
        .context("read blocking task")?;
    drop(guard);
    bytes
}

/// A real read of `workspace` that enters admission (`run_read`), unlike `response`, which does not.
async fn admitted_response(runtime: RuntimeState, workspace: NativeWorkspace) -> Result<Vec<u8>> {
    let guard = runtime
        .workspace_locks()
        .lock_shared_root(&workspace.root, &workspace.label)
        .await;
    guard
        .run_read(move |guard| async move { render(&observe(&runtime, &guard)?) })
        .await
        .context("admitted read")?
}

type ReaderTask = tokio::task::JoinHandle<Result<Vec<u8>>>;
fn held_readers(
    runtime: &RuntimeState,
    workspace: &NativeWorkspace,
    readers: usize,
) -> (
    Vec<ReaderTask>,
    mpsc::Receiver<(usize, String)>,
    Vec<oneshot::Sender<()>>,
) {
    let (ready, observed) = mpsc::channel(readers);
    let mut tasks = Vec::with_capacity(readers);
    let mut release = Vec::with_capacity(readers);
    for index in 0..readers {
        let (runtime, workspace, ready) = (runtime.clone(), workspace.clone(), ready.clone());
        let (release_tx, release_rx) = oneshot::channel();
        release.push(release_tx);
        tasks.push(tokio::spawn(async move {
            let guard = runtime
                .workspace_locks()
                .lock_shared_root(&workspace.root, &workspace.label)
                .await;
            guard
                .run_read(move |guard| async move {
                    let read = observe(&runtime, &guard)?;
                    let graph_id = read
                        .evidence()
                        .graph_id()
                        .context("observed revision")?
                        .to_owned();
                    ready
                        .send((index, graph_id))
                        .await
                        .context("signal observed revision")?;
                    release_rx
                        .await
                        .context("release the real response renderer")?;
                    render(&read)
                })
                .await
                .context("owned read task")?
        }));
    }
    (tasks, observed, release)
}

async fn readers_ready(
    observed: &mut mpsc::Receiver<(usize, String)>,
    readers: usize,
    graph_id: &str,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for _ in 0..readers {
        let (index, observed_id) = observed
            .recv()
            .await
            .context("all readers signal their observed revision")?;
        ensure!(
            seen.insert(index) && observed_id == graph_id,
            "every reader holds the expected snapshot revision"
        );
    }
    Ok(())
}

async fn rendered(
    tasks: Vec<ReaderTask>,
    release: Vec<oneshot::Sender<()>>,
) -> Result<Vec<Vec<u8>>> {
    for signal in release {
        signal
            .send(())
            .map_err(|_| anyhow::anyhow!("reader release was dropped"))?;
    }
    let mut responses = Vec::with_capacity(tasks.len());
    for task in tasks {
        responses.push(task.await.context("join the rendered reader")??);
    }
    Ok(responses)
}

fn assert_response(bytes: &[u8], graph_id: &str, target: &str) -> Result<Value> {
    let response: Value = serde_json::from_slice(bytes)?;
    assert_eq!(response["graph_id"], graph_id);
    assert_eq!(response["target_name"], target);
    assert!(response["semantic_facts"]["typed_signature"].is_object());
    Ok(response)
}

fn rebuild(
    runtime: &RuntimeState,
    workspace: &NativeWorkspace,
    guard: &WorkspaceLockGuard,
    source: Option<&str>,
) -> Result<String> {
    guard.ensure_exclusive(&workspace.root)?;
    without_processes(|| {
        let mut options = runtime.build_options_for(guard.workspace_root())?;
        if let Some(source) = source {
            std::fs::write(&workspace.source, source)?;
            let UnitPlanSource::Explicit(set) = &options.plan_source else {
                anyhow::bail!("fixture lost its explicit inputs")
            };
            options.plan_source =
                UnitPlanSource::Explicit(set.recapture_workspace_sources(guard.workspace_root())?);
        }
        options.force_rebuild = true;
        let built = runtime.build_graph_snapshot(guard.workspace_root(), options.clone())?;
        ensure!(
            !built.reused,
            "queued publisher really rebuilt the native snapshot"
        );
        runtime.set_build_options(guard.workspace_root(), options);
        Ok(built.graph_id)
    })
}

fn publisher(
    runtime: RuntimeState,
    workspace: NativeWorkspace,
    source: Option<&'static str>,
) -> tokio::task::JoinHandle<Result<String>> {
    tokio::spawn(async move {
        let guard = runtime
            .workspace_locks()
            .lock_exclusive_root(&workspace.root, &workspace.label)
            .await;
        let (guard, result) = guard
            .run_blocking(move |guard| {
                let graph_id = rebuild(&runtime, &workspace, guard, source)?;
                runtime.notify_snapshot_republished(guard)?;
                Ok(graph_id)
            })
            .await
            .context("native publisher blocking task")?;
        drop(guard);
        result
    })
}

async fn revision_scenario(fixture: Fixture, readers: usize) -> Result<()> {
    // One workspace admits WORKSPACE_READ_LIMIT (12) readers, so all of them overlap; B's reader
    // uses the one further global permit.
    let (tasks, mut observed, release) = held_readers(&fixture.runtime, &fixture.a, readers);
    readers_ready(&mut observed, readers, &fixture.a.graph_id).await?;
    let writer = publisher(fixture.runtime.clone(), fixture.a.clone(), Some(NEW));
    fixture.runtime.workspace_locks().await_contention(1).await;
    assert!(
        !writer.is_finished(),
        "republish cannot cross a response's guard"
    );
    // A real admitted read of another workspace makes progress while A's readers hold admission and
    // A's writer is queued.
    let other = admitted_response(fixture.runtime.clone(), fixture.b.clone()).await?;
    assert_response(&other, &fixture.b.graph_id, "fixture::leaf")?;
    assert!(!writer.is_finished());
    let old = rendered(tasks, release).await?;
    for bytes in &old {
        assert_response(bytes, &fixture.a.graph_id, "fixture::leaf")?;
        assert_eq!(
            bytes, &old[0],
            "all serialized old-revision responses agree"
        );
    }
    let new_id = writer.await.context("join queued native publisher")??;
    assert_ne!(
        new_id, fixture.a.graph_id,
        "changed sources publish another revision"
    );
    let new = response(fixture.runtime.clone(), fixture.a.clone()).await?;
    let new_response = assert_response(&new, &new_id, "fixture::replacement")?;
    let old_response: Value = serde_json::from_slice(&old[0])?;
    assert_ne!(
        new_response["semantic_model_digest"],
        old_response["semantic_model_digest"]
    );
    assert_eq!(fixture.runtime.workspace_locks().waiting_count(), 0);
    Ok(())
}

#[test]
fn native_shared_reads_hold_one_revision_until_queued_republish() -> Result<()> {
    let fixture = Fixture::new()?;
    on_runtime(2, revision_scenario(fixture, 2))
}

#[test]
fn busy_workspace_leaves_admission_for_another_workspace() -> Result<()> {
    let fixture = Fixture::new()?;
    on_runtime(MAX_READERS, async move {
        // Thirteen readers of A: twelve hold admission, the thirteenth waits, visibly and boundedly.
        let (tasks, mut observed, release) =
            held_readers(&fixture.runtime, &fixture.a, MAX_READERS + 1);
        readers_ready(&mut observed, WORKSPACE_READ_LIMIT, &fixture.a.graph_id).await?;
        fixture.runtime.workspace_locks().await_contention(1).await;
        assert_eq!(
            fixture.runtime.workspace_locks().waiting_count(),
            1,
            "the thirteenth reader of A waits for admission"
        );
        // A real admitted read of B completes while A holds its whole share.
        let other = admitted_response(fixture.runtime.clone(), fixture.b.clone()).await?;
        assert_response(&other, &fixture.b.graph_id, "fixture::leaf")?;
        assert_eq!(
            fixture.runtime.workspace_locks().waiting_count(),
            1,
            "A's thirteenth reader still waits"
        );
        for bytes in rendered(tasks, release).await? {
            assert_response(&bytes, &fixture.a.graph_id, "fixture::leaf")?;
        }
        assert_eq!(fixture.runtime.workspace_locks().waiting_count(), 0);
        Ok(())
    })
}

#[test]
fn cancelled_native_read_keeps_guard_until_render_finishes() -> Result<()> {
    let fixture = Fixture::new()?;
    on_runtime(2, async move {
        let (render_started, at_render) = oneshot::channel();
        let (release_render, wait_render) = std::sync::mpsc::sync_channel(1);
        let (rendered_tx, rendered_rx) = oneshot::channel();
        let (runtime, workspace) = (fixture.runtime.clone(), fixture.a.clone());
        let request = tokio::spawn(async move {
            let guard = runtime
                .workspace_locks()
                .lock_shared_root(&workspace.root, &workspace.label)
                .await;
            guard
                .run_read(move |guard| async move {
                    let read = observe(&runtime, &guard)?;
                    render_started
                        .send(())
                        .map_err(|_| anyhow::anyhow!("render-start receiver dropped"))?;
                    // This is an in-flight blocking poll, not an async worker or a timed ordering guess.
                    wait_render
                        .recv_timeout(HANG)
                        .context("release the blocking renderer")?;
                    let bytes = render(&read)?;
                    rendered_tx
                        .send(bytes)
                        .map_err(|_| anyhow::anyhow!("render-result receiver dropped"))?;
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .context("owned cancelled reader")?
        });
        at_render
            .await
            .context("reader reached its blocking render phase")?;
        request.abort();
        let Err(cancelled) = request.await else {
            anyhow::bail!("the signalled request completed before cancellation")
        };
        assert!(
            cancelled.is_cancelled(),
            "the caller was cancelled, not panicked"
        );
        let writer = publisher(fixture.runtime.clone(), fixture.a.clone(), Some(NEW));
        fixture.runtime.workspace_locks().await_contention(1).await;
        assert!(
            !writer.is_finished(),
            "cancelling the caller released the render guard"
        );
        release_render
            .send(())
            .context("release the owned renderer")?;
        let old = rendered_rx
            .await
            .context("cancelled caller's real response still rendered")?;
        assert_response(&old, &fixture.a.graph_id, "fixture::leaf")?;
        let new_id = writer
            .await
            .context("join writer after cancelled rendering")??;
        assert_ne!(new_id, fixture.a.graph_id);
        let new = response(fixture.runtime.clone(), fixture.a.clone()).await?;
        assert_response(&new, &new_id, "fixture::replacement")?;
        assert_eq!(fixture.runtime.workspace_locks().waiting_count(), 0);
        Ok(())
    })
}

#[cfg(feature = "rust-edit")]
#[test]
fn queued_native_republish_evicts_token_before_deferred_act() -> Result<()> {
    let fixture = Fixture::new()?;
    on_runtime(2, async move {
        let verb = rmc_edit_driver::EditVerb::Rename {
            target: rmc_edit_driver::VerbTarget::Qualified("fixture::target".into()),
            new_name: "renamed".into(),
        };
        let simulated = fixture
            .runtime
            .simulate_edit(&fixture.a.label, &verb)
            .await?;
        assert!(
            simulated.token.proof_digest.is_some(),
            "real native edit token carries its proof commitment"
        );
        let (tasks, mut observed, release) = held_readers(&fixture.runtime, &fixture.a, 2);
        readers_ready(&mut observed, 2, &fixture.a.graph_id).await?;
        let (published_tx, published_rx) = oneshot::channel();
        let (notify_tx, notify_rx) = oneshot::channel();
        let (runtime, workspace) = (fixture.runtime.clone(), fixture.a.clone());
        let writer = tokio::spawn(async move {
            let guard = runtime
                .workspace_locks()
                .lock_exclusive_root(&workspace.root, &workspace.label)
                .await;
            guard
                .run_owned(move |guard| async move {
                    let build_runtime = runtime.clone();
                    let (guard, graph_id) = guard
                        .run_blocking(move |guard| {
                            rebuild(&build_runtime, &workspace, guard, Some(NEW))
                        })
                        .await
                        .context("token-test native rebuild")?;
                    let graph_id = graph_id?;
                    published_tx
                        .send(graph_id.clone())
                        .map_err(|_| anyhow::anyhow!("publication receiver dropped"))?;
                    notify_rx
                        .await
                        .context("release post-build/pre-notify window")?;
                    let (guard, result) = guard
                        .run_blocking(move |guard| runtime.notify_snapshot_republished(guard))
                        .await
                        .context("token-test notification")?;
                    result?;
                    drop(guard);
                    Ok::<_, anyhow::Error>(graph_id)
                })
                .await
                .context("owned publisher sequence")?
        });
        fixture.runtime.workspace_locks().await_contention(1).await;
        let (act_runtime, act_workspace) = (fixture.runtime.clone(), fixture.a.label.clone());
        let act = tokio::spawn(async move {
            act_runtime
                .act_edit(&act_workspace, &verb, Some(simulated.token))
                .await
        });
        fixture.runtime.workspace_locks().await_contention(2).await;
        assert!(
            !writer.is_finished() && !act.is_finished(),
            "publisher and deferred act queue behind real readers"
        );
        for bytes in rendered(tasks, release).await? {
            assert_response(&bytes, &fixture.a.graph_id, "fixture::leaf")?;
        }
        let new_graph_id = published_rx
            .await
            .context("real publication before notification")?;
        assert_ne!(
            new_graph_id, fixture.a.graph_id,
            "updated supplied inputs publish a distinct graph id"
        );
        assert!(
            !act.is_finished(),
            "the publisher retains exclusion through post-publish notification"
        );
        notify_tx
            .send(())
            .map_err(|_| anyhow::anyhow!("notify receiver dropped"))?;
        assert_eq!(
            writer.await.context("join notified publisher")??,
            new_graph_id
        );
        let outcome = act.await.context("join queued deferred act")??;
        assert!(
            matches!(&outcome, ActEdit::Refused { reason, .. } if reason == "graph rebuilt since simulate; re-simulate"),
            "{outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&fixture.a.source)?,
            NEW,
            "the stale token writes no source bytes"
        );
        let after = response(fixture.runtime.clone(), fixture.a.clone()).await?;
        assert_response(&after, &new_graph_id, "fixture::replacement")?;
        assert_eq!(fixture.runtime.workspace_locks().waiting_count(), 0);
        Ok(())
    })
}
