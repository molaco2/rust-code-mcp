// rmc-boundary: test-tooling
//! Reader latency harness (P10 row 10.20) on one checked snapshot.
//!
//! Usage:
//!   cargo run -p rmc-runtime-adapter --example native_read_bench -- --prepare <absent-or-empty-dir>
//!   cargo run -p rmc-runtime-adapter --example native_read_bench -- --workspace <ws> --artifacts <artifact-root> \
//!     --readers <1..=12> [--requests N] [--warmup N] [--max-seconds S] [--repetition N] [--machine LABEL] [--revision LABEL]
//!
//! `--prepare` builds a small explicit snapshot without Cargo (workspace unit `local` and
//! dependency unit `dependency`, `workspace-and-dependencies` scope) into `<dir>/artifacts`,
//! writes `<dir>/inputs.json` (usable with `native_graph_bench --inputs`) and prints one JSON line.
//! A reader run opens the store of `--workspace` under the artifact root `--artifacts` (a
//! `native_graph_bench` case root's `store/` also works), gathers a bounded census and picks the
//! original fixed read mix, then runs `--readers` tasks with at most that many blocking workers.
//! The main thread is the async coordinator; all synchronous request work is on the bounded pool. Each reader
//! makes `--warmup` unmeasured requests, waits for the others, then `--requests` measured ones.
//! One request: acquire `workspace_locks().lock_shared_root` (lock wait), the request's
//! `ReadinessEvidence` + `readiness::assess` (readiness), the fixed `rmc-graph-query` read mix on the snapshot readiness opened (render),
//! then drop the guard. Prints one JSON line: every sample in µs, nearest-rank p50/p95,
//! throughput, joined readers, VmHWM/VmRSS around the reader phase, CPU set and swap.
//! Exit 1 when a reader fails, a reader is still running at `--max-seconds`, a request finds
//! no fresh snapshot, a semantic read exceeds its output limit, samples disagree, or CURRENT changes.
//! Caps/errors stop new requests, release warmup gates, and drain in-flight readers. A failed drain
//! exits the whole process after printing its failed record; always use an outer process timeout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_build::native::CompilationDomain;
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceOwnership, SourceRootInput,
    UnitInputSet, UnitInputs,
};
use rmc_graph_build::{BuildOptions, NativeFactScope, UnitPlanSource};
use rmc_graph_model::{ItemKind, NodeId};
use rmc_graph_query::semantic_facts::{SemanticReadBudgetExceeded, SemanticReadLimits};
use rmc_graph_query::{SnapshotCallsExt, SnapshotSemanticFactsExt};
use rmc_graph_store::{OpenedSnapshot, open_current};
use rmc_runtime::project_paths::ProjectPaths;
use rmc_runtime::readiness::{self, ReadinessEvidence, SessionSource, SnapshotState};
use rmc_runtime::{ArtifactRoot, RuntimeState, WorkspaceFs};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

/// User limit (2026-09-27): at most 12 concurrent readers and 12 worker threads.
const MAX_READERS: usize = 12;
/// Probes per family of the fixed read mix: name lookups, semantic-fact reads, caller queries.
const MIX_PROBES: usize = 4;
const MAX_REQUESTS: u32 = 100_000;
const MAX_TOTAL_SAMPLES: usize = MAX_READERS * MAX_REQUESTS as usize;
const MAX_CENSUS_BUCKETS: usize = 256;
const MAX_CENSUS_KEY_BYTES: usize = 4096;
/// Extra time the coordinator waits past the wall cap before it abandons the run.
const JOIN_GRACE: Duration = Duration::from_secs(30);

const DEPENDENCY: &str = "#![no_implicit_prelude]\n\
pub struct Packet { pub value: u8 }\n\
impl Packet { pub fn value(&self) -> u8 { self.value } }\n\
pub fn make() -> Packet { Packet { value: 1 } }\n\
pub fn pass(value: u8) -> u8 { value }\n";
const WORKSPACE: &str = "#![no_implicit_prelude]\n\
extern crate dependency;\n\
pub struct Counter { pub value: u8 }\n\
impl Counter { pub fn read(&self) -> u8 { self.value } pub fn again(&self) -> u8 { self.read() } }\n\
pub fn leaf() -> u8 { 7 }\n\
pub fn direct() -> u8 { leaf() }\n\
pub fn twice() -> u8 { direct(); leaf() }\n\
pub fn method(counter: &Counter) -> u8 { counter.read() }\n\
pub fn external() -> u8 { dependency::make().value() }\n\
pub fn passed() -> u8 { dependency::pass(leaf()) }\n\
pub fn chain(counter: &Counter) -> u8 { twice(); method(counter); external(); passed() }\n";

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("native_read_bench: {error:#}");
            std::process::exit(1);
        }
    }
}

struct Args {
    prepare: Option<PathBuf>,
    workspace: Option<PathBuf>,
    artifacts: Option<PathBuf>,
    readers: usize,
    requests: u32,
    warmup: u32,
    max_seconds: u64,
    repetition: u32,
    machine: Option<String>,
    revision: Option<String>,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Self {
            prepare: None,
            workspace: None,
            artifacts: None,
            readers: 1,
            requests: 50,
            warmup: 5,
            max_seconds: 60,
            repetition: 1,
            machine: None,
            revision: None,
        };
        let mut raw = std::env::args().skip(1);
        while let Some(flag) = raw.next() {
            let mut value = || raw.next().with_context(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--prepare" => args.prepare = Some(PathBuf::from(value()?)),
                "--workspace" => args.workspace = Some(PathBuf::from(value()?)),
                "--artifacts" => args.artifacts = Some(PathBuf::from(value()?)),
                "--readers" => {
                    args.readers = value()?.parse().context("--readers takes a whole number")?
                }
                "--requests" => {
                    args.requests = value()?
                        .parse()
                        .context("--requests takes a whole number")?
                }
                "--warmup" => {
                    args.warmup = value()?.parse().context("--warmup takes a whole number")?
                }
                "--max-seconds" => {
                    args.max_seconds = value()?
                        .parse()
                        .context("--max-seconds takes a whole number")?
                }
                "--repetition" => {
                    args.repetition = value()?
                        .parse()
                        .context("--repetition takes a whole number")?
                }
                "--machine" => args.machine = Some(value()?),
                "--revision" => args.revision = Some(value()?),
                other => {
                    bail!("unknown argument {other}; see the top comment of native_read_bench.rs")
                }
            }
        }
        if args.prepare.is_some() {
            ensure!(
                args.workspace.is_none() && args.artifacts.is_none(),
                "--prepare only builds; run the readers in a second process"
            );
        } else {
            ensure!(
                args.workspace.is_some() && args.artifacts.is_some(),
                "a reader run needs --workspace and --artifacts (or --prepare <dir>)"
            );
            ensure!(
                (1..=MAX_READERS).contains(&args.readers),
                "--readers must be 1..={MAX_READERS} (user limit)"
            );
            ensure!(
                (1..=MAX_REQUESTS).contains(&args.requests) && args.warmup <= MAX_REQUESTS,
                "--requests must be 1..={MAX_REQUESTS} and --warmup at most that"
            );
            ensure!(
                args.readers
                    .checked_mul(args.requests as usize)
                    .is_some_and(|samples| samples <= MAX_TOTAL_SAMPLES),
                "sample buffer bound"
            );
            ensure!(
                (1..=3600).contains(&args.max_seconds),
                "--max-seconds must be 1..=3600"
            );
        }
        Ok(args)
    }
}

fn run() -> Result<bool> {
    let args = Args::parse()?;
    match &args.prepare {
        Some(dir) => prepare(dir).map(|()| true),
        None => run_readers(&args),
    }
}

/// One supplied unit of the prepared fixture.
fn unit(id: &str, root_id: &str, root: &str, source: &str) -> UnitInputs {
    UnitInputs {
        external_aliases: Default::default(),
        cfg_profile: None,
        external_names: Default::default(),
        id: id.into(),
        package_id: format!("{id}@0.1.0"),
        package_name: id.into(),
        crate_name: id.into(),
        target_name: id.into(),
        target_kind: "lib".into(),
        source_root: root_id.into(),
        root: root.into(),
        edition: "2021".into(),
        target_triple: "fixture-target".into(),
        domain: CompilationDomain::Target,
        cfg: BTreeSet::new(),
        cfg_completeness: InputCompleteness::Complete,
        features: BTreeSet::new(),
        check_cfg: BTreeSet::new(),
        semantic_options: BTreeMap::new(),
        dependency_aliases: BTreeMap::new(),
        sources: BTreeMap::from([(root.to_string(), Sha256::digest(source.as_bytes()).into())]),
        discovery: Vec::new(),
        generated: GeneratedInputs {
            completeness: InputCompleteness::Complete,
            ..Default::default()
        },
    }
}

/// Build the small explicit snapshot once, without Cargo, in its own process.
fn prepare(dir: &Path) -> Result<()> {
    if dir.exists() {
        ensure!(
            dir.is_dir() && fs::read_dir(dir)?.next().is_none(),
            "--prepare needs an absent or empty directory: {}",
            dir.display()
        );
    } else {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let dir = dir.canonicalize()?;
    let (workspace_path, dependency_path, artifacts_path) = (
        dir.join("workspace"),
        dir.join("dependency"),
        dir.join("artifacts"),
    );
    fs::create_dir_all(workspace_path.join("src"))?;
    fs::create_dir(&dependency_path)?;
    fs::create_dir(&artifacts_path)?;
    // No Cargo.toml: the supplied units must never use Cargo discovery.
    fs::write(workspace_path.join("src/lib.rs"), WORKSPACE)?;
    fs::write(dependency_path.join("lib.rs"), DEPENDENCY)?;
    let path = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .context("fixture path is not UTF-8")
    };
    let mut local = unit("local", "workspace", "src/lib.rs", WORKSPACE);
    local
        .dependency_aliases
        .insert("dependency".into(), "dependency".into());
    let inputs = UnitInputSet {
        schema: 1,
        producer: ProducerIdentity {
            producer: "native-read-bench-v1".into(),
            compiler: "supplied-compiler-v1".into(),
            bridge: "supplied-bridge-v1".into(),
        },
        host_triple: "fixture-target".into(),
        target_triple: "fixture-target".into(),
        source_roots: vec![
            SourceRootInput {
                id: "workspace".into(),
                path: path(&workspace_path)?,
                ownership: SourceOwnership::Workspace,
            },
            SourceRootInput {
                id: "dependency".into(),
                path: path(&dependency_path)?,
                ownership: SourceOwnership::Dependency,
            },
        ],
        units: vec![
            local,
            unit("dependency", "dependency", "lib.rs", DEPENDENCY),
        ],
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
    };
    let options = BuildOptions {
        force_rebuild: true,
        plan_source: UnitPlanSource::Explicit(inputs.clone()),
        fact_scope: NativeFactScope::WorkspaceAndDependencies,
        input_file_witness: None,
        workers: 1,
    };
    let runtime = RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    let workspace = runtime.admit_workspace(&workspace_path)?;
    let started = Instant::now();
    let built = runtime.build_graph_snapshot(&workspace, options)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    fs::write(dir.join("inputs.json"), serde_json::to_vec_pretty(&inputs)?)?;
    println!(
        "{}",
        json!({
            "bench": "native_read_prepare", "bench_schema_version": 3, "mode": "explicit",
            "fact_scope": NativeFactScope::WorkspaceAndDependencies.identity_label(),
            "workspace": workspace_path.display().to_string(), "artifacts": artifacts_path.display().to_string(),
            "inputs": dir.join("inputs.json").display().to_string(), "graph_id": built.graph_id,
            "nodes": built.node_count, "bindings": built.binding_count, "usages": built.usage_count, "build_elapsed_ms": elapsed_ms,
        })
    );
    Ok(())
}

/// The fixed read mix: names and callables picked once by a fixed stride in NodeId order.
struct Probes {
    names: Vec<String>,
    callables: Vec<NodeId>,
}

impl Probes {
    fn select(snapshot: &OpenedSnapshot) -> Result<Self> {
        let stride = (usize::try_from(snapshot.manifest().node_count).unwrap_or(usize::MAX)
            / MIX_PROBES)
            .max(1);
        let (mut names, mut callable_count) = (Vec::with_capacity(MIX_PROBES), 0usize);
        let txn = snapshot.read_txn()?;
        for (index, row) in txn.nodes()?.enumerate() {
            let (_id, node) = row?;
            if index % stride == 0 && names.len() < MIX_PROBES {
                names.push(node.qualified_name);
            }
            if matches!(
                node.item_kind,
                Some(ItemKind::Function | ItemKind::Method | ItemKind::AssocFunction)
            ) {
                callable_count += 1;
            }
        }
        // A second streaming pass keeps the original stride/NodeId selection with only four IDs,
        // rather than retaining every callable just to pick the same probes.
        let callable_stride = (callable_count / MIX_PROBES).max(1);
        let (mut index, mut callables) = (0usize, Vec::with_capacity(MIX_PROBES));
        for row in txn.nodes()? {
            let (id, node) = row?;
            if matches!(
                node.item_kind,
                Some(ItemKind::Function | ItemKind::Method | ItemKind::AssocFunction)
            ) {
                if index % callable_stride == 0 && callables.len() < MIX_PROBES {
                    callables.push(id);
                }
                index += 1;
            }
        }
        Ok(Self { names, callables })
    }
    /// Run the original families and limits, but never count a limit error as a returned fact row.
    fn read(&self, snapshot: &OpenedSnapshot) -> Result<ReadOutcome> {
        let (mut counts, mut digest) = (ReadCounts::default(), Sha256::new());
        for name in &self.names {
            let found = snapshot.lookup_all_by_qualified_name(name)?;
            counts.lookup_rows += found.len();
            bincode::serialize_into(DigestWriter(&mut digest), &("lookup", name, &found))?;
        }
        for id in &self.callables {
            match snapshot.node_semantic_facts(*id, SemanticReadLimits::default()) {
                Ok(facts) => {
                    counts.semantic_facts_read += 1;
                    counts.semantic_facts_truncated += usize::from(facts.truncated);
                    bincode::serialize_into(DigestWriter(&mut digest), &("facts", id, &facts))?;
                }
                Err(error) if error.downcast_ref::<SemanticReadBudgetExceeded>().is_some() => {
                    counts.semantic_facts_over_limit += 1;
                    bincode::serialize_into(
                        DigestWriter(&mut digest),
                        &("semantic_read_budget_exceeded", id, error.to_string()),
                    )?;
                }
                Err(error) => return Err(error.context("node semantic facts read")),
            }
            let callers = snapshot.who_calls(*id)?;
            counts.caller_rows += callers.len();
            bincode::serialize_into(DigestWriter(&mut digest), &("who_calls", id, &callers))?;
        }
        Ok(ReadOutcome {
            rows: counts.lookup_rows + counts.semantic_facts_read + counts.caller_rows,
            counts,
            output_digest: digest.finalize().into(),
        })
    }
}

struct DigestWriter<'a>(&'a mut Sha256);
impl Write for DigestWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
struct ReadCounts {
    lookup_rows: usize,
    semantic_facts_read: usize,
    semantic_facts_over_limit: usize,
    semantic_facts_truncated: usize,
    caller_rows: usize,
}
struct ReadOutcome {
    rows: usize,
    counts: ReadCounts,
    output_digest: [u8; 32],
}

/// Metadata only: one stored gap row at a time and two maps with explicit key/count bounds.
fn equal_work(snapshot: &OpenedSnapshot) -> Result<serde_json::Value> {
    let txn = snapshot.read_txn()?;
    let tables = txn.published_row_counts()?;
    let count = |name: &str| {
        tables
            .get(name)
            .copied()
            .with_context(|| format!("missing census table {name}"))
    };
    let manifest = snapshot.manifest();
    ensure!(
        count("nodes_by_id")? == manifest.node_count
            && count("bindings_by_id")? == manifest.binding_count
            && count("usages_by_id")? == manifest.usage_count,
        "stored row census disagrees with manifest"
    );
    let (mut reasons, mut capabilities) = (
        BTreeMap::<String, u64>::new(),
        BTreeMap::<String, u64>::new(),
    );
    let (mut gaps, mut candidates) = (0u64, 0u64);
    let add = |map: &mut BTreeMap<String, u64>, key: String| -> Result<()> {
        ensure!(
            key.len() <= MAX_CENSUS_KEY_BYTES
                && (map.contains_key(&key) || map.len() < MAX_CENSUS_BUCKETS),
            "gap census map bound"
        );
        *map.entry(key).or_default() += 1;
        Ok(())
    };
    for gap in txn.resolution_gaps()? {
        let gap = gap?;
        gaps = gaps.checked_add(1).context("gap census overflow")?;
        candidates = candidates
            .checked_add(gap.candidates.len() as u64)
            .context("candidate census overflow")?;
        add(&mut reasons, format!("{:?}", gap.reason))?;
        add(&mut capabilities, format!("{:?}", gap.capability))?;
    }
    ensure!(
        gaps == count("resolution_gaps_by_id")?,
        "streamed gap census disagrees with stored rows"
    );
    Ok(
        json!({ "graph_id": manifest.graph_id, "semantic_model_digest": manifest.semantic_model_digest,
        "policy_identity": manifest.policy_identity,
        "fact_scope": manifest.explicit_inputs.as_ref().map(|inputs| inputs.fact_scope.as_str()).unwrap_or(NativeFactScope::WorkspaceOnly.identity_label()),
        "nodes": manifest.node_count, "bindings": manifest.binding_count, "usages": manifest.usage_count,
        "gaps": gaps, "coverage_records": count("coverage_by_id")?, "gap_candidate_entries": candidates,
        "typed_call_sites": count("call_sites_by_id")?, "typed_signatures": count("typed_signatures_by_target")?,
        "dependency_sources": count("dependency_sources_by_id")?, "dependency_origins": count("dependency_origins_by_target")?,
        "gaps_by_reason": reasons, "gaps_by_capability": capabilities, "stored_rows": tables,
        "semantic_facts": null, "semantic_facts_status": "build-account charge is not reconstructible from published table lengths; stored_rows are persisted counts, not inference charges",
        "summary_source": "validated_snapshot_streaming_setup" }),
    )
}

/// Read-only state every reader shares.
struct Shared {
    runtime: RuntimeState,
    workspace: WorkspaceFs,
    label: PathBuf,
    paths: ProjectPaths,
    backend: EmbeddingBackend,
    probes: Probes,
    graph_id: String,
}

#[derive(Clone, Copy)]
struct Sample {
    lock_wait: Duration,
    readiness: Duration,
    render: Duration,
    request: Duration,
    rows: usize,
    state: u8,
    counts: ReadCounts,
    output_digest: [u8; 32],
    revision: [u8; 32],
}

impl Shared {
    async fn request(self: &Arc<Self>) -> Result<Sample> {
        let started = Instant::now();
        let guard = self
            .runtime
            .workspace_locks()
            .lock_shared_root(&self.workspace, &self.label)
            .await;
        let lock_wait = started.elapsed();
        let shared = Arc::clone(self);
        let (guard, result) = guard
            .run_blocking(move |guard| -> Result<Sample> {
                let at = Instant::now();
                let evidence = ReadinessEvidence::observe(
                    &shared.runtime,
                    guard,
                    SessionSource::Observe,
                    Some(&shared.paths),
                )?;
                let assessed = readiness::assess(&evidence, &shared.backend);
                let readiness = at.elapsed();
                let at = Instant::now();
                let state = match assessed.snapshot_state {
                    SnapshotState::Fresh => 0,
                    SnapshotState::Stale { .. } => 1,
                    SnapshotState::Missing => 2,
                };
                let snapshot =
                    assessed
                        .snapshot
                        .with_context(|| match evidence.snapshot_result() {
                            Err(error) => format!("readiness opened no snapshot: {error:#}"),
                            Ok(_) => "readiness opened no snapshot: CURRENT is absent".to_owned(),
                        })?;
                ensure!(
                    snapshot.graph_id() == shared.graph_id,
                    "CURRENT changed during the reader run"
                );
                let outcome = shared.probes.read(snapshot)?;
                Ok(Sample {
                    lock_wait,
                    readiness,
                    render: at.elapsed(),
                    request: Duration::ZERO,
                    rows: outcome.rows,
                    state,
                    counts: outcome.counts,
                    output_digest: outcome.output_digest,
                    revision: Sha256::digest(snapshot.graph_id().as_bytes()).into(),
                })
            })
            .await
            .context("request blocking task")?;
        drop(guard);
        Ok(Sample {
            request: started.elapsed(),
            ..result?
        })
    }
}

struct ReaderReport {
    samples: Vec<Sample>,
    stopped_at_cap: bool,
    warmup_completed: u32,
    failure: Option<String>,
}

fn sample_failure(sample: &Sample) -> Option<String> {
    if sample.state != 0 {
        return Some("request did not read a fresh snapshot".into());
    }
    if sample.counts.semantic_facts_over_limit != 0 || sample.counts.semantic_facts_truncated != 0 {
        return Some(format!(
            "semantic fact output was not complete: {} over limit, {} truncated",
            sample.counts.semantic_facts_over_limit, sample.counts.semantic_facts_truncated
        ));
    }
    None
}

async fn reader(
    shared: Arc<Shared>,
    ready: tokio::sync::mpsc::Sender<(usize, bool)>,
    mut start: tokio::sync::watch::Receiver<Option<Instant>>,
    stop: Arc<AtomicBool>,
    index: usize,
    warmup: u32,
    requests: u32,
    cap: Duration,
) -> ReaderReport {
    let mut report = ReaderReport {
        samples: Vec::with_capacity(requests as usize),
        stopped_at_cap: false,
        warmup_completed: 0,
        failure: None,
    };
    for _ in 0..warmup {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match shared.request().await {
            Ok(sample) => {
                report.failure = sample_failure(&sample);
                if report.failure.is_some() {
                    break;
                }
                report.warmup_completed += 1;
            }
            Err(error) => {
                report.failure = Some(format!("warmup request: {error:#}"));
                break;
            }
        }
    }
    let warmed = report.failure.is_none()
        && report.warmup_completed == warmup
        && !stop.load(Ordering::Acquire);
    if ready.send((index, warmed)).await.is_err() {
        report
            .failure
            .get_or_insert_with(|| "warmup coordinator closed".into());
        return report;
    }
    if !warmed {
        return report;
    }
    let measured = loop {
        if stop.load(Ordering::Acquire) {
            return report;
        }
        if let Some(started) = *start.borrow_and_update() {
            break started;
        }
        if start.changed().await.is_err() {
            report.failure = Some("measured start coordinator closed".into());
            return report;
        }
    };
    let deadline = measured + cap;
    for _ in 0..requests {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() >= deadline {
            report.stopped_at_cap = true;
            break;
        }
        match shared.request().await {
            Ok(sample) => {
                report.failure = sample_failure(&sample);
                report.samples.push(sample);
                if report.failure.is_some() {
                    break;
                }
            }
            Err(error) => {
                report.failure = Some(format!("measured request: {error:#}"));
                break;
            }
        }
    }
    report.stopped_at_cap |= Instant::now() > deadline;
    if report.failure.is_some() || report.stopped_at_cap {
        stop.store(true, Ordering::Release);
    }
    report
}

type ReaderTask = (usize, ReaderReport);
type JoinedReader = std::result::Result<ReaderTask, tokio::task::JoinError>;
struct RunOutcome {
    wall: Duration,
    joined: Vec<JoinedReader>,
    failures: Vec<String>,
    drain_grace_exceeded: bool,
    // Keep unjoined caller futures alive until the failed process exits; never detach/abort their work.
    _pending: tokio::task::JoinSet<ReaderTask>,
}

async fn join_readers(
    set: &mut tokio::task::JoinSet<ReaderTask>,
    joined: &mut Vec<JoinedReader>,
    stop: &AtomicBool,
) {
    while let Some(result) = set.join_next().await {
        if !matches!(&result, Ok((_, report)) if report.failure.is_none() && !report.stopped_at_cap)
        {
            stop.store(true, Ordering::Release);
        }
        joined.push(result);
    }
}

async fn coordinate(
    shared: Arc<Shared>,
    readers: usize,
    warmup: u32,
    requests: u32,
    cap: Duration,
) -> RunOutcome {
    let (ready, mut observed) = tokio::sync::mpsc::channel(readers);
    let (start, started) = tokio::sync::watch::channel(None);
    let stop = Arc::new(AtomicBool::new(false));
    let mut set = tokio::task::JoinSet::new();
    for index in 0..readers {
        let (shared, ready, started, stop) = (
            Arc::clone(&shared),
            ready.clone(),
            started.clone(),
            Arc::clone(&stop),
        );
        set.spawn(async move {
            (
                index,
                reader(shared, ready, started, stop, index, warmup, requests, cap).await,
            )
        });
    }
    drop(ready);
    drop(started);
    let mut failures = Vec::new();
    let warmup_ready = tokio::time::timeout(cap, async {
        let mut seen = BTreeSet::new();
        while seen.len() < readers {
            let (index, warmed) = observed
                .recv()
                .await
                .context("warmup reader channel closed")?;
            ensure!(seen.insert(index), "reader signalled warmup twice");
            ensure!(warmed, "reader {index} failed or stopped during warmup");
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    let measured = match warmup_ready {
        Ok(Ok(())) => Some(Instant::now()),
        Ok(Err(error)) => {
            failures.push(format!("warmup: {error:#}"));
            None
        }
        Err(_) => {
            failures.push("warmup exceeded its wall cap".into());
            None
        }
    };
    if measured.is_none() {
        stop.store(true, Ordering::Release);
    }
    // Release every warmup waiter, including after another reader failed or warmup timed out.
    let _ = start.send(Some(measured.unwrap_or_else(Instant::now)));
    let mut joined = Vec::with_capacity(readers);
    if measured.is_some()
        && tokio::time::timeout(cap, join_readers(&mut set, &mut joined, &stop))
            .await
            .is_err()
    {
        failures.push("measured readers exceeded their wall cap".into());
        stop.store(true, Ordering::Release);
    }
    let drain_grace_exceeded =
        tokio::time::timeout(JOIN_GRACE, join_readers(&mut set, &mut joined, &stop))
            .await
            .is_err();
    if drain_grace_exceeded {
        failures.push("in-flight readers exceeded drain grace; terminating this process, not abandoning a live runtime".into());
    }
    RunOutcome {
        wall: measured.map_or(Duration::ZERO, |started| started.elapsed()),
        joined,
        failures,
        drain_grace_exceeded,
        _pending: set,
    }
}

fn run_readers(args: &Args) -> Result<bool> {
    let label = args
        .workspace
        .as_deref()
        .context("--workspace")?
        .canonicalize()
        .context("workspace is not an existing directory")?;
    let artifacts = args
        .artifacts
        .as_deref()
        .context("--artifacts")?
        .canonicalize()
        .context("artifact root is not an existing directory")?;
    let runtime = RuntimeState::standalone(ArtifactRoot::open(&artifacts)?)?;
    let workspace = runtime.admit_workspace(&label)?;
    let setup_started = Instant::now();
    let snapshot = open_current(&runtime.workspace_graph_store(&workspace)?)?
        .context("no CURRENT snapshot for --workspace under --artifacts")?;
    let census = equal_work(&snapshot)?;
    let probes = Probes::select(&snapshot)?;
    let (graph_id, explicit) = (
        snapshot.graph_id().to_string(),
        snapshot.manifest().explicit_inputs.is_some(),
    );
    let manifest = snapshot.manifest();
    let identity = json!({ "graph_id": manifest.graph_id, "semantic_model_digest": manifest.semantic_model_digest,
        "policy_identity": manifest.policy_identity, "extractor_version": manifest.extractor_version,
        "schema_version": manifest.schema_version, "workspace_hash": manifest.workspace_hash,
        "source_and_config_fingerprint": manifest.fingerprint, "planning_mode": manifest.planning_mode,
        "planning_admission_digest": manifest.planning_admission_digest, "toolchain_identity": manifest.toolchain_identity,
        "unit_input_digest": manifest.unit_input_digest, "source_read_set_digest": manifest.source_read_set_digest,
        "declared_toolchain_identity": manifest.declared_toolchain_identity,
        "workspace_root": { "device": workspace.identity().device(), "inode": workspace.identity().inode() },
        "artifact_root": { "device": runtime.artifact_root().identity().device(), "inode": runtime.artifact_root().identity().inode() } });
    drop(snapshot);
    let setup_ms = setup_started.elapsed().as_secs_f64() * 1000.0;
    let backend = rmc_runtime::automatic_embedding_backend();
    let paths = ProjectPaths::from_workspace(&workspace, &backend);
    let mix = json!({ "names": probes.names, "callables": probes.callables.len(),
        "callable_ids": probes.callables.iter().map(NodeId::to_hex).collect::<Vec<_>>(),
        "families": ["lookup_all_by_qualified_name", "node_semantic_facts", "who_calls"],
        "semantic_read_limits": SemanticReadLimits::default(), "probe_bound_per_family": MIX_PROBES,
        "selection": "original fixed stride in NodeId order; names from all nodes and callables from functions/methods/associated functions",
        "per_request": "lookup_all_by_qualified_name per name; node_semantic_facts (default SemanticReadLimits) and who_calls per callable" });
    let shared = Arc::new(Shared {
        runtime,
        workspace,
        label: label.clone(),
        paths,
        backend,
        probes,
        graph_id: graph_id.clone(),
    });

    let tokio = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(args.readers)
        .thread_name("native-read-bench")
        .enable_time()
        .build()
        .context("build the reader runtime")?;
    let cap = Duration::from_secs(args.max_seconds);
    let peak_reset = reset_peak_rss();
    let (memory_before, cpu_before, swap_before) = (
        Memory::capture(),
        CpuSample::capture(),
        SwapSample::capture(),
    );
    let outcome = tokio.block_on(coordinate(
        Arc::clone(&shared),
        args.readers,
        args.warmup,
        args.requests,
        cap,
    ));
    let (memory_after, cpu_after, swap_after) = (
        Memory::capture(),
        CpuSample::capture(),
        SwapSample::capture(),
    );
    let RunOutcome {
        wall,
        joined,
        mut failures,
        drain_grace_exceeded,
        _pending,
    } = outcome;
    if !drain_grace_exceeded {
        drop(tokio);
    }

    let mut reports = Vec::with_capacity(args.readers);
    for result in &joined {
        match result {
            Ok((index, report)) => {
                if let Some(error) = &report.failure {
                    failures.push(format!("reader {index}: {error}"));
                }
                reports.push((*index, report));
            }
            Err(error) => failures.push(format!("reader task: {error}")),
        }
    }
    reports.sort_by_key(|(index, _)| *index);
    let stopped: Vec<_> = reports
        .iter()
        .filter(|(_, report)| report.stopped_at_cap)
        .map(|(index, _)| *index)
        .collect();
    let samples: Vec<&Sample> = reports
        .iter()
        .flat_map(|(_, report)| report.samples.iter())
        .collect();
    let micros = |pick: fn(&Sample) -> Duration| {
        samples
            .iter()
            .map(|sample| pick(sample).as_micros() as u64)
            .collect::<Vec<_>>()
    };
    let series = [
        ("lock_wait", micros(|sample| sample.lock_wait)),
        ("readiness", micros(|sample| sample.readiness)),
        ("render", micros(|sample| sample.render)),
        ("request", micros(|sample| sample.request)),
    ];
    let states = [0u8, 1, 2].map(|state| {
        samples
            .iter()
            .filter(|sample| sample.state == state)
            .count()
    });
    let expected = samples.first().copied();
    let same_rows =
        expected.is_some_and(|expected| samples.iter().all(|sample| sample.rows == expected.rows));
    let same_counts = expected.is_some_and(|expected| {
        samples
            .iter()
            .all(|sample| sample.counts == expected.counts)
    });
    let same_outputs = expected.is_some_and(|expected| {
        samples
            .iter()
            .all(|sample| sample.output_digest == expected.output_digest)
    });
    let same_revisions = expected.is_some_and(|expected| {
        samples
            .iter()
            .all(|sample| sample.revision == expected.revision)
    });
    if !samples.is_empty() && !(same_rows && same_counts && same_outputs && same_revisions) {
        failures.push("measured samples disagree on actual rows, family counts, serialized query output, or snapshot revision".into());
    }
    let over_limit: usize = samples
        .iter()
        .map(|sample| sample.counts.semantic_facts_over_limit)
        .sum();
    let truncated: usize = samples
        .iter()
        .map(|sample| sample.counts.semantic_facts_truncated)
        .sum();
    let mismatches: Vec<_> = samples.iter().enumerate().filter(|(_, sample)| expected.is_some_and(|expected|
        sample.rows != expected.rows || sample.counts != expected.counts || sample.output_digest != expected.output_digest || sample.revision != expected.revision))
        .take(16).map(|(index, sample)| json!({ "sample": index, "rows": sample.rows, "counts": sample.counts,
            "output_digest": rmc_graph_model::hex_encode(&sample.output_digest), "revision_hash": rmc_graph_model::hex_encode(&sample.revision) })).collect();
    let latency: serde_json::Map<String, serde_json::Value> = series
        .iter()
        .map(|(name, values)| (name.to_string(), summary(values)))
        .collect();
    let all_samples: serde_json::Map<String, serde_json::Value> = series
        .iter()
        .map(|(name, values)| (name.to_string(), json!(values)))
        .collect();
    let passed = failures.is_empty()
        && !drain_grace_exceeded
        && stopped.is_empty()
        && joined.len() == args.readers
        && states[1] == 0
        && states[2] == 0
        && over_limit == 0
        && truncated == 0
        && same_rows
        && same_counts
        && same_outputs
        && same_revisions
        && samples.len() == args.readers * args.requests as usize;
    // Keep each section below the default macro recursion limit; all keys stay at the top level.
    let record_sections = [
        json!({
            "bench": "native_read",
            "bench_schema_version": 3,
            "case": "concurrent-readers",
            "mode": if explicit { "explicit" } else { "cargo" },
            "fact_scope": census["fact_scope"],
            "identity": identity,
            "equal_work": census,
            "readers": args.readers,
            "workers": args.readers,
            "tokio_worker_threads": 0,
            "tokio_blocking_threads": args.readers,
            "worker_scope": "current-thread async coordinator on main; at most readers blocking workers for synchronous requests; no nested runtime",
            "repetition": args.repetition,
            "requests_per_reader": args.requests,
            "warmup_per_reader": args.warmup,
            "max_seconds": args.max_seconds,
            "workspace": label.display().to_string(),
            "artifacts": artifacts.display().to_string(),
            "graph_id": graph_id,
            "machine": args.machine,
            "revision": args.revision,
            "revision_source": "optional --revision label; source/config identity is the validated manifest fingerprint and input commitments",
            "cache_state": { "published_snapshot": "same prepared CURRENT opened once per request; setup snapshot dropped before reader phase",
                "query_generator": "not loaded", "warm_edit_session": "absent", "os_page_cache": "not dropped",
                "warmup_requests_per_reader": args.warmup, "unit_replay": "not used; reader run never builds" },
            "embeddings": false,
            "rust_analyzer": false,
        }),
        json!({
            "passed": passed,
            "failures": failures,
            "failure": failures.first(),
            "readers_stopped_at_cap": stopped,
            "joined_readers": joined.len(),
            "drain_grace_seconds": JOIN_GRACE.as_secs(),
            "drain_grace_exceeded": drain_grace_exceeded,
            "unjoined_readers": _pending.len(),
            "warmup_completed_by_reader": reports.iter().map(|(index, report)| json!({ "reader": index, "requests": report.warmup_completed })).collect::<Vec<_>>(),
            "measured_requests": samples.len(),
            "measured_wall_ms": wall.as_secs_f64() * 1000.0,
            "throughput_requests_per_s": if wall.as_secs_f64() > 0.0 { samples.len() as f64 / wall.as_secs_f64() } else { 0.0 },
            "latency_us": latency,
            "samples_us": all_samples,
            "sample_order": "reader 0's measured requests in order, then reader 1's, ...",
            "rows_per_request": samples.first().map(|sample| sample.rows),
            "returned_counts_per_request": expected.map(|sample| sample.counts),
            "sample_consistency": { "all_rows_equal": same_rows, "all_family_counts_equal": same_counts,
                "all_query_output_digests_equal": same_outputs, "all_revisions_equal": same_revisions,
                "query_output_digest": expected.map(|sample| rmc_graph_model::hex_encode(&sample.output_digest)),
                "query_output_encoding": "bincode 1.3 default encoding of family/name/id labels and full query payloads; streamed into SHA-256",
                "revision_hash": expected.map(|sample| rmc_graph_model::hex_encode(&sample.revision)),
                "revision_hash_scope": "SHA-256 of the actual validated snapshot graph_id checked on each request",
                "mismatches": mismatches, "mismatch_report_bound": 16 },
            "semantic_reads": { "over_read_limit": over_limit, "truncated": truncated, "limit_errors_are_successful_rows": false },
            "snapshot_states": { "fresh": states[0], "stale": states[1], "missing": states[2] },
        }),
        json!({
            "read_mix": mix,
            "setup_ms": setup_ms,
            "bounds": { "readers_and_blocking_workers": MAX_READERS, "requests_per_reader": MAX_REQUESTS,
                "total_samples": MAX_TOTAL_SAMPLES, "sample_payload_bytes_at_bound": MAX_TOTAL_SAMPLES * std::mem::size_of::<Sample>(),
                "ready_channel": args.readers, "start_signal": "one watch slot", "probe_names_and_ids": MIX_PROBES,
                "census": "fixed 30 table lengths plus one bounded stored gap row at a time; no whole SemanticFacts allocation",
                "census_map_buckets": MAX_CENSUS_BUCKETS, "census_key_bytes": MAX_CENSUS_KEY_BYTES },
            "memory": { "before_readers": memory_before.json(), "after_readers": memory_after.json(), "peak_reset_before_readers": peak_reset,
                "scope": "VmHWM of this process since the reset before the reader phase (when peak_reset_before_readers), else process lifetime" },
            "cpu": { "user_ms": cpu_after.user_ms(&cpu_before), "system_ms": cpu_after.system_ms(&cpu_before), "scope": "whole process during the reader phase" },
            "cpu_set": cpu_set(),
            "swap": swap_record(&swap_before, &swap_after),
            "lock": "rmc_runtime WorkspaceLockRegistry::lock_shared_root, as the endpoints take it",
            "timing_scope": "lock_wait: lock_shared_root; readiness: ReadinessEvidence::observe + readiness::assess on blocking worker (one CURRENT open and validation, one workspace fingerprint, BM25 state against that snapshot, session state); render: original fixed read mix plus streamed digest of actual query outputs; request: before lock to after guard drop, including blocking dispatch/join; census and probe selection are setup, excluded",
        }),
    ];
    let mut record = serde_json::Map::new();
    for section in record_sections {
        let serde_json::Value::Object(fields) = section else {
            unreachable!("reader benchmark record sections are objects");
        };
        record.extend(fields);
    }
    let record = serde_json::Value::Object(record);
    println!("{record}");
    if drain_grace_exceeded {
        std::process::exit(1);
    }
    Ok(passed)
}

/// Nearest-rank percentiles over the sorted samples.
fn summary(values: &[u64]) -> serde_json::Value {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let rank = |percent: usize| {
        (!sorted.is_empty()).then(|| sorted[(percent * sorted.len()).div_ceil(100).max(1) - 1])
    };
    json!({ "count": sorted.len(), "p50": rank(50), "p95": rank(95), "min": sorted.first(), "max": sorted.last() })
}

fn read_small_file(path: &str) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(64 * 1024).read_to_string(&mut text).ok()?;
    Some(text)
}

fn proc_kib(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(key)?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    })
}

/// Linux 4.0+: writing 5 to `clear_refs` resets VmHWM to the current RSS.
fn reset_peak_rss() -> bool {
    fs::write("/proc/self/clear_refs", "5").is_ok()
}

struct Memory {
    hwm: Option<u64>,
    rss: Option<u64>,
}
impl Memory {
    fn capture() -> Self {
        let status = read_small_file("/proc/self/status");
        Self {
            hwm: status.as_deref().and_then(|text| proc_kib(text, "VmHWM:")),
            rss: status.as_deref().and_then(|text| proc_kib(text, "VmRSS:")),
        }
    }
    fn json(&self) -> serde_json::Value {
        json!({ "vm_hwm_bytes": self.hwm, "vm_rss_bytes": self.rss })
    }
}

struct CpuSample {
    user: Option<u64>,
    system: Option<u64>,
    ticks: Option<u64>,
}
impl CpuSample {
    fn capture() -> Self {
        let stat = read_small_file("/proc/self/stat");
        let fields: Vec<String> = stat
            .as_deref()
            .and_then(|text| text.rsplit_once(')'))
            .map(|(_, rest)| rest.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default();
        let field = |index: usize| fields.get(index).and_then(|value| value.parse().ok());
        // USER_HZ is 100 on Linux unless the kernel says otherwise through getconf; the value is recorded.
        let ticks = std::process::Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|text| text.trim().parse().ok())
            .filter(|value| *value != 0);
        Self {
            user: field(11),
            system: field(12),
            ticks,
        }
    }
    fn ms(first: Option<u64>, last: Option<u64>, ticks: Option<u64>) -> Option<f64> {
        Some(last?.checked_sub(first?)? as f64 * 1000.0 / ticks? as f64)
    }
    fn user_ms(&self, before: &Self) -> Option<f64> {
        Self::ms(before.user, self.user, self.ticks)
    }
    fn system_ms(&self, before: &Self) -> Option<f64> {
        Self::ms(before.system, self.system, self.ticks)
    }
}

fn cpu_set() -> serde_json::Value {
    let status = read_small_file("/proc/self/status");
    let allowed = status.as_deref().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
            .map(|value| value.trim().to_string())
    });
    json!({ "cpus_allowed_list": allowed, "available_parallelism": std::thread::available_parallelism().ok().map(|count| count.get()),
        "source": "/proc/self/status Cpus_allowed_list (the process affinity mask)" })
}

struct SwapSample {
    free: Option<u64>,
    total: Option<u64>,
    pages_in: Option<u64>,
    pages_out: Option<u64>,
}
impl SwapSample {
    fn capture() -> Self {
        let meminfo = read_small_file("/proc/meminfo");
        let vmstat = read_small_file("/proc/vmstat");
        let counter = |key: &str| {
            vmstat.as_deref().and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
            })
        };
        Self {
            free: meminfo
                .as_deref()
                .and_then(|text| proc_kib(text, "SwapFree:")),
            total: meminfo
                .as_deref()
                .and_then(|text| proc_kib(text, "SwapTotal:")),
            pages_in: counter("pswpin "),
            pages_out: counter("pswpout "),
        }
    }
}

fn swap_record(before: &SwapSample, after: &SwapSample) -> serde_json::Value {
    let delta = |first: Option<u64>, last: Option<u64>| last?.checked_sub(first?);
    json!({ "swap_total_bytes": after.total, "swap_free_before_bytes": before.free, "swap_free_after_bytes": after.free,
        "pswpin_delta": delta(before.pages_in, after.pages_in), "pswpout_delta": delta(before.pages_out, after.pages_out),
        "scope": "system-wide /proc/meminfo and /proc/vmstat around the reader phase; the OS page cache is not dropped" })
}
