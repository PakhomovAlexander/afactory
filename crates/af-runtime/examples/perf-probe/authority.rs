//! A real admitted Task over a compiled two-node graph, created through public writers.
//!
//! The Task revision, the three captured packages, the compiled plan and every event come from
//! the product's own compiler and protected Store writers: no SQL, no private test module, no
//! relaxed validation. Leases are the production 60-second lease, renewed or freshly taken
//! (never extended) immediately before a timed region by whoever measures.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use af_contracts::task::execution::{TaskInvocationV1, TaskOutputV1};
use af_contracts::task::plan::{ExecutionPlan, IndependencePolicyV1, WorkerExecutionV4};
use af_contracts::task::{EXECUTION_PLAN_V6, TASK_REVISION_V1, TaskResultV1, TaskRevisionV1};
use af_graph::task::{
    COMPILED_TASK_SCHEMA_V7, CompiledNode, CompiledTask, TASK_ENGINE_SCHEMA_V5, TaskEngineV5,
};
use af_pipeline_config::lock::package_digest_from_files;
use af_pipeline_config::task::catalog::{AdmittedWorkerSettings, TaskPackagePin, TaskPlanCompiler};
use af_runtime::task::host::{CapturedTaskAuthority, TaskDomain};
use af_runtime::task::{TaskOperatorHost, TaskWorkOutput};
use af_store::store::task::execution::{PreparedTaskAttempt, ReservedTaskAttempt};
use af_store::store::task::{TaskLease, TaskProjection};
use af_store::{Cas, EventStore};
use serde_json::{Value, json};

use crate::fixtures;
use crate::protocol::{Failure, FailureKind};

pub const TASK_ID: &str = "perf-probe-task";
pub const WRITER: &str = "perf-probe";

/// The admitted Task's Store, CAS and lease, which live under the sample's scratch.
pub struct AuthorityFixture {
    pub cas: Cas,
    pub store: EventStore,
    pub lease: TaskLease,
}

pub fn now_ms() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())
        .map(|elapsed| elapsed.as_millis() as u64)
}

fn capture(
    compiler: &mut TaskPlanCompiler,
    cas: &Cas,
    name: &str,
    files: BTreeMap<String, Vec<u8>>,
) -> Result<String, String> {
    let pin = TaskPackagePin {
        version: fixtures::PACKAGE_VERSION.into(),
        digest: package_digest_from_files(&files),
        path: "package".into(),
    };
    let project = files
        .into_iter()
        .map(|(path, bytes)| (format!("package/{path}"), bytes))
        .collect();
    compiler.capture_package(cas, name, &pin, &project)
}

/// Capture the `perf/author` package alone into `cas`, as the compiler does; the typed-envelope
/// fixtures of the canonical and CAS cases are exactly these envelopes.
pub fn capture_author_package(cas: &Cas, padding: Option<Vec<u8>>) -> Result<String, String> {
    let mut compiler = compiler(cas)?;
    capture(
        &mut compiler,
        cas,
        fixtures::AUTHOR_PACKAGE,
        fixtures::author_files(padding),
    )
}

fn compiler(cas: &Cas) -> Result<TaskPlanCompiler, String> {
    compiler_configured(cas, false)
}

fn compiler_configured(cas: &Cas, waiter: bool) -> Result<TaskPlanCompiler, String> {
    // The probe compiles a synthetic Task. Give its engine a stable fixture identity so
    // the side writer and seed reader can reconstruct the same compiled graph lineage.
    let engine = TaskEngineV5 {
        schema: TASK_ENGINE_SCHEMA_V5.into(),
        binary_digest: af_store::canonical::blob_content_id(b"perf-probe fixture engine"),
        version: env!("CARGO_PKG_VERSION").into(),
        graph: COMPILED_TASK_SCHEMA_V7.into(),
    };
    engine.validate()?;
    let engine_id = cas
        .put_json(&serde_json::to_value(engine).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    let policy = cas
        .put_json(&fixtures::policy_document())
        .map_err(|error| error.to_string())?;
    if policy != fixtures::POLICY_ID {
        return Err(format!(
            "fixture policy is {policy}, not the declared {}",
            fixtures::POLICY_ID
        ));
    }
    let (policy, installed) = if waiter {
        let policy = cas
            .put_json(&json!({"code_policy_id": policy, "fixture": "cli-waiter"}))
            .map_err(|error| error.to_string())?;
        let signature = waiter_check_signature();
        (
            policy,
            BTreeMap::from([
                ("operator/check".into(), signature.clone()),
                ("operator/check/perf".into(), signature),
            ]),
        )
    } else {
        (policy, BTreeMap::new())
    };
    TaskPlanCompiler::new(
        engine_id,
        policy,
        installed,
        BTreeMap::from([(
            "checked".into(),
            if waiter { "checks" } else { "document" }.into(),
        )]),
        IndependencePolicyV1::default(),
    )
}

fn revision(requirements: &str, deadline: u64) -> Result<TaskRevisionV1, String> {
    let policy = fixtures::POLICY_ID;
    serde_json::from_value(json!({
        "task_id": TASK_ID, "revision": 1, "kind": "document",
        "goal": "Hold a compiled two-node graph for the performance laboratory.",
        "inputs": {"requirements": {"artifact_ids": [requirements],
            "artifact_type": fixtures::REQUIREMENTS_V1, "cardinality": "one"}},
        "required_outputs": {"document": {"artifact_type": "af/CheckedDocument@1",
            "cardinality": "one"}},
        "acceptance": {"checked": {"evidence_type": "af/CheckedDocument@1",
            "verifier_policy": policy}},
        "provenance": {"adapter_id": policy, "input_artifact_ids": [requirements]},
        "authority": {"policy_id": policy, "allowed_effects": [], "data_destinations": []},
        "limits": {"tokens": 1000, "max_attempts": 4, "deadline_unix_ms": deadline,
            "verification": {"tokens": 200, "attempts": 2, "wall_ms": 10000}},
        "strategy": "conservative",
        "pipeline": {"name": fixtures::PIPELINE_PACKAGE, "fallback": "refuse"},
        "facts": {}
    }))
    .map_err(|error| error.to_string())
}

fn waiter_source_port() -> af_contracts::task::pipeline::PipelinePortV1 {
    serde_json::from_value(
        json!({"artifact_type": "af/SourceTree@1", "cardinality": "one",
        "optional": false, "affinity": {"kind": "unbound"}, "covers": []}),
    )
    .expect("fixture source port")
}

fn waiter_check_signature() -> af_graph::task::OperatorSignature {
    // A captured check interface, never dispatched by this fixture. Its public source input
    // and declared check name make the CLI perform its ordinary history lookup at closeout.
    serde_json::from_value(json!({
        "contract": {"inputs": {"source": waiter_source_port()}, "outputs": {"checks": {
            "artifact_type": "af/TaskCheckReceipt@2", "cardinality": "one", "optional": false,
            "affinity": {"kind": "same_as", "input": "source"}, "covers": ["checked"]}}},
        "effects": [], "evidence": {"checks": [fixtures::POLICY_ID]}, "retains": {}, "roles": ["check"],
        "attempt": {"tokens": 0, "wall_ms": 1000}
    }))
    .expect("fixture check signature")
}

fn waiter_pipeline() -> Result<BTreeMap<String, Vec<u8>>, String> {
    use af_contracts::task::pipeline::*;
    let mut files = fixtures::pipeline_files();
    let mut pipeline: PipelineDefinition =
        toml::from_str(std::str::from_utf8(&files["pipeline.toml"]).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    pipeline
        .contract
        .inputs
        .insert("source".into(), waiter_source_port());
    // Keep the same two-attempt verification reserve: the native check replaces the checker
    // Worker. The author still captures the same heavy package and publishes the document;
    // the declared check supplies the separate typed acceptance evidence.
    pipeline.nodes.retain(|node| node.id != "check");
    pipeline.slots.remove("checker");
    pipeline.contract.outputs = BTreeMap::from([(
        "checks".into(),
        waiter_check_signature().contract.outputs["checks"].clone(),
    )]);
    pipeline.outputs = BTreeMap::from([(
        "checks".into(),
        ValueRefV1::Node {
            node: "history".into(),
            port: "checks".into(),
        },
    )]);
    pipeline.coverage.insert(
        "checked".into(),
        ValueRefV1::Node {
            node: "history".into(),
            port: "checks".into(),
        },
    );
    pipeline.nodes.push(TaskNodeV1 {
        id: "history".into(),
        operator: TaskOperatorV1::Check {
            checks: std::collections::BTreeSet::from(["perf".into()]),
            remote_checks: Default::default(),
        },
        inputs: BTreeMap::from([(
            "source".into(),
            ValueRefV1::Input {
                port: "source".into(),
            },
        )]),
        when: None,
    });
    files.insert(
        "pipeline.toml".into(),
        toml::to_string(&pipeline)
            .map_err(|e| e.to_string())?
            .into_bytes(),
    );
    Ok(files)
}

struct EventLogSpec {
    events: u64,
    history: usize,
    source_check: bool,
}

/// The heavy wait fixture captures the same issue_255_large package bytes as authority
/// probes. Recorded pauses/resumes precede proposal so setup does not repeatedly hash
/// unreferenced authority or require a host millisecond per event. The final public lease
/// handoff leaves a normal lease immediately before CLI launch.
pub fn build_waiter(
    root: &Path,
    padding: Option<Vec<u8>>,
    events: u64,
    history: usize,
) -> Result<AuthorityFixture, Failure> {
    if events < 6 || events % 2 != 0 {
        return Err(Failure::new(
            FailureKind::FixtureFailed,
            "waiter fixture needs an even event count of at least six",
        ));
    }
    build_configured(
        root,
        padding,
        fixtures::TASK_LEASE_MS,
        Setup::default(),
        Some(EventLogSpec {
            events,
            history,
            source_check: true,
        }),
        |_, _, _, _, _| (),
    )
    .map(|(fixture, ())| fixture)
}

/// The separate two-node waiter workload, with pauses/resumes and a final normal lease.
pub fn build_original_waiter(root: &Path, events: u64) -> Result<AuthorityFixture, Failure> {
    if events < 6 || events % 2 != 0 {
        return Err(Failure::new(
            FailureKind::FixtureFailed,
            format!(
                "the fixture requires an even event count of at least six, not exactly {events}"
            ),
        ));
    }
    build_configured(
        root,
        None,
        fixtures::TASK_LEASE_MS,
        Setup::default(),
        Some(EventLogSpec {
            events,
            history: 0,
            source_check: false,
        }),
        |_, _, _, _, _| (),
    )
    .map(|(fixture, ())| fixture)
}

/// Build, propose and admit the Task in a fresh Store and CAS under `root`. `lease_ms` is the
/// production lease for every probe request; only the expiry tests pass a shorter one.
pub fn build(
    root: &Path,
    padding: Option<Vec<u8>>,
    lease_ms: u64,
) -> Result<AuthorityFixture, String> {
    build_then(
        root,
        padding,
        lease_ms,
        Setup::default(),
        |_, _, _, _, _| (),
    )
    .map(|(fixture, ())| fixture)
    .map_err(|failure| failure.detail)
}

/// A setup hook given the Store and a setup lease; only a test passes one that does anything.
pub type LeaseHook<'a> = Box<dyn FnOnce(&EventStore, &TaskLease) -> Result<(), String> + 'a>;

/// How [`build_then`] owns the Task while it sets it up.
pub struct Setup<'a> {
    /// Give each setup write a production lease of its own. The opening lease covers the
    /// proposal and is released; a lease taken at the next epoch covers the admission and is
    /// released too, so the measuring writer takes a whole lease of its own immediately before
    /// its region ([`take_fresh_lease`]). Every lease is released while it is live: one the
    /// Store reports lapsed is the side's `lease_expired` failure, and no later lease replaces
    /// it. An authority sample does this; the plain fixture [`build`] does not, because its
    /// event log is exactly opened, proposed and admitted, and the expiry tests keep its lease
    /// to let it lapse.
    pub hand_over: bool,
    /// Runs between the capture and the lease's opening, where the capture's own cost lies;
    /// only a test passes one that does anything.
    pub after_capture: Box<dyn FnOnce() -> Result<(), String> + 'a>,
    /// Runs after the opening lease is taken and before the proposal is written, with the Store
    /// and that lease; only a test passes one that does anything, to wait until the Store
    /// itself reports a short lease lapsed, so the ordering of expiry and the write is
    /// established rather than assumed.
    pub after_open: LeaseHook<'a>,
    /// Runs after the proposal's lease is released and before the admission's is taken, with
    /// [`Setup::hand_over`]; only a test passes one that does anything.
    pub between_writes: Box<dyn FnOnce() -> Result<(), String> + 'a>,
}

impl Default for Setup<'_> {
    fn default() -> Self {
        Setup {
            hand_over: false,
            after_capture: Box::new(|| Ok(())),
            after_open: Box::new(|_: &EventStore, _: &TaskLease| Ok(())),
            between_writes: Box::new(|| Ok(())),
        }
    }
}

/// [`build`], then `then` over the admitted Task and what its region captures from.
///
/// Capturing the host and authority validates the compiled plan. The setup writes' capture
/// happens once, before the Task's lease is opened, so no capture runs while a setup lease is
/// live; it serves only proposal and admission and is dropped before `then` runs. Proposing and
/// admitting validate the plan as well and need a lease; on a loaded host one of those writes
/// alone has taken most of the earlier 15-second lease, so with [`Setup::hand_over`] each gets its own.
/// The region captures a fresh host and authority through [`Region::capture`]. A write that
/// runs past its lease still fails, through the Store; nothing is retried, renewed in a region
/// or extended.
pub fn build_then<T>(
    root: &Path,
    padding: Option<Vec<u8>>,
    lease_ms: u64,
    setup: Setup<'_>,
    then: impl FnOnce(&mut EventStore, &Cas, &TaskLease, &BTreeMap<String, String>, &Region<'_>) -> T,
) -> Result<(AuthorityFixture, T), Failure> {
    build_configured(root, padding, lease_ms, setup, None, then)
}

fn build_configured<T>(
    root: &Path,
    padding: Option<Vec<u8>>,
    lease_ms: u64,
    setup: Setup<'_>,
    waiter: Option<EventLogSpec>,
    then: impl FnOnce(&mut EventStore, &Cas, &TaskLease, &BTreeMap<String, String>, &Region<'_>) -> T,
) -> Result<(AuthorityFixture, T), Failure> {
    let fixture = |error: String| Failure::new(FailureKind::FixtureFailed, error);
    let cas = Cas::open(root.join("cas")).map_err(|error| fixture(error.to_string()))?;
    let mut store =
        EventStore::open(root.join("events.sqlite")).map_err(|error| fixture(error.to_string()))?;
    let mut compiler =
        compiler_configured(&cas, waiter.as_ref().is_some_and(|spec| spec.source_check))
            .map_err(fixture)?;
    let mut packages = BTreeMap::new();
    for (name, files) in [
        (
            fixtures::PIPELINE_PACKAGE,
            if waiter.as_ref().is_some_and(|spec| spec.source_check) {
                waiter_pipeline().map_err(fixture)?
            } else {
                fixtures::pipeline_files()
            },
        ),
        (fixtures::AUTHOR_PACKAGE, fixtures::author_files(padding)),
        (fixtures::CHECKER_PACKAGE, fixtures::checker_files()),
    ] {
        let id = capture(&mut compiler, &cas, name, files).map_err(fixture)?;
        packages.insert(name.to_string(), id);
    }
    for name in [fixtures::AUTHOR_PACKAGE, fixtures::CHECKER_PACKAGE] {
        compiler
            .bind_worker(
                name,
                AdmittedWorkerSettings {
                    execution: WorkerExecutionV4::Command {},
                    invocation_policy_id: fixtures::POLICY_ID.into(),
                },
            )
            .map_err(fixture)?;
    }
    let (requirements, _) = cas
        .put_artifact(
            fixtures::REQUIREMENTS_V1,
            fixtures::producer(),
            vec![],
            None,
            fixtures::requirements_payload(64),
        )
        .map_err(|error| fixture(error.to_string()))?;
    let mut task =
        revision(&requirements, now_ms().map_err(fixture)? + 3_600_000).map_err(fixture)?;
    if waiter.as_ref().is_some_and(|spec| spec.source_check) {
        task.required_outputs = serde_json::from_value(json!({"checks": {
            "artifact_type": "af/TaskCheckReceipt@2", "cardinality": "one"}}))
        .map_err(|e| fixture(e.to_string()))?;
        task.acceptance
            .get_mut("checked")
            .expect("checked")
            .evidence_type = "af/TaskCheckReceipt@2".into();
        task.authority.policy_id = cas
            .put_json(&json!({"code_policy_id": fixtures::POLICY_ID, "fixture": "cli-waiter"}))
            .map_err(|e| fixture(e.to_string()))?;
        let manifest = af_source_git::Manifest::new(vec![]).map_err(|e| fixture(e.to_string()))?;
        let origin = af_source_git::task::write_origin(
            &cas,
            &af_source_git::task::TaskSourceOrigin::Captured {
                schema: af_source_git::task::TASK_SOURCE_ORIGIN_SCHEMA.into(),
                repository_id: af_store::canonical::blob_content_id(b"cli-waiter-repository"),
                content_digest: manifest.content_digest(),
                source_revision: None,
            },
        )
        .map_err(fixture)?;
        let snapshot = af_source_git::task::capture_snapshot(&cas, &manifest, &origin, None)
            .map_err(fixture)?;
        task.inputs.insert(
            "source".into(),
            af_source_git::task::source_tree(&cas, fixtures::producer(), &snapshot, vec![])
                .map_err(fixture)?,
        );
    }
    let (revision_id, _) = cas
        .put_artifact(
            TASK_REVISION_V1,
            fixtures::producer(),
            vec![],
            None,
            serde_json::to_value(&task).map_err(|error| fixture(error.to_string()))?,
        )
        .map_err(|error| fixture(error.to_string()))?;
    let (plan, graph) = compiler
        .compile(&cas, &revision_id, fixtures::PIPELINE_PACKAGE)
        .map_err(fixture)?;
    let (plan_id, _) = cas
        .put_artifact(
            EXECUTION_PLAN_V6,
            fixtures::producer(),
            vec![revision_id.clone()],
            None,
            serde_json::to_value(&plan).map_err(|error| fixture(error.to_string()))?,
        )
        .map_err(|error| fixture(error.to_string()))?;
    let lease = captured(
        &cas,
        &compiler,
        &task,
        &plan,
        graph.clone(),
        |authority, _| {
            (setup.after_capture)().map_err(fixture)?;
            let mut lease = store
                .open_task(&cas, &revision_id, WRITER, lease_ms)
                .map_err(|error| fixture(error.to_string()))?;
            (setup.after_open)(&store, &lease).map_err(fixture)?;
            if let Some(spec) = &waiter {
                for number in 0..spec.history {
                    let mut historical = task.clone();
                    historical.task_id = format!("perf-history-{number:04}");
                    let id = cas
                        .put_artifact(
                            TASK_REVISION_V1,
                            fixtures::producer(),
                            vec![],
                            None,
                            serde_json::to_value(historical).map_err(|e| fixture(e.to_string()))?,
                        )
                        .map_err(|e| fixture(e.to_string()))?
                        .0;
                    let historical = store
                        .open_task(&cas, &id, WRITER, lease_ms)
                        .map_err(|e| fixture(e.to_string()))?;
                    store
                        .release_task_lease(&cas, &historical)
                        .map_err(|e| fixture(e.to_string()))?;
                }
                // Opened + pairs + pause + proposal + admission + release + take = events.
                // Pauses before proposal grant no execution authority and are clock independent.
                for pair in 0..(spec.events - 6) / 2 {
                    // A release/take pair replaces a pause/resume pair, preserving the exact
                    // event count. Keep setup under normal live leases without requiring a
                    // clock tick. An expired release fails; it is never healed by taking again.
                    if (pair + 1) % 64 == 0 {
                        store
                            .release_task_lease(&cas, &lease)
                            .map_err(|e| fixture(e.to_string()))?;
                        lease = store
                            .take_task_lease(&cas, TASK_ID, WRITER, lease_ms)
                            .map_err(|e| fixture(e.to_string()))?;
                        continue;
                    }
                    store
                        .wait_task(
                            &cas,
                            &lease,
                            af_contracts::task::TaskWaitingReasonV1::NeedsHuman,
                        )
                        .map_err(|e| fixture(e.to_string()))?;
                    store
                        .resume_task(&cas, &lease, authority)
                        .map_err(|e| fixture(e.to_string()))?;
                }
                store
                    .wait_task(
                        &cas,
                        &lease,
                        af_contracts::task::TaskWaitingReasonV1::NeedsHuman,
                    )
                    .map_err(|e| fixture(e.to_string()))?;
            }
            let proposed = store.propose_task_plan(&cas, &lease, &plan_id, authority);
            written(&store, &lease, proposed)?;
            let lease = if setup.hand_over {
                hand_over(&mut store, &cas, &lease)?;
                (setup.between_writes)().map_err(fixture)?;
                store
                    .take_task_lease(&cas, TASK_ID, WRITER, lease_ms)
                    .map_err(|error| {
                        fixture(format!("taking the admission's lease failed: {error}"))
                    })?
            } else {
                lease
            };
            let admitted = store.admit_task_plan(&cas, &lease, authority);
            written(&store, &lease, admitted)?;
            let lease = if waiter.is_some() {
                store
                    .release_task_lease(&cas, &lease)
                    .map_err(|e| fixture(e.to_string()))?;
                store
                    .take_task_lease(&cas, TASK_ID, WRITER, lease_ms)
                    .map_err(|e| fixture(e.to_string()))?
            } else {
                lease
            };
            if setup.hand_over {
                hand_over(&mut store, &cas, &lease)?;
            }
            Ok::<_, Failure>(lease)
        },
    )
    .map_err(fixture)??;
    let region = Region {
        cas: &cas,
        compiler: &compiler,
        task: &task,
        plan: &plan,
        graph: &graph,
    };
    let value = then(&mut store, &cas, &lease, &packages, &region);
    Ok((AuthorityFixture { cas, store, lease }, value))
}

/// Restore the sample's private copy of an admitted seed. No lease capability, validator or
/// Store connection survives the seed writer. Restore packages against the fixture's trusted
/// file digests, not a plan's claims, and capture the region's authority only after this returns
/// its inputs. The measuring writer takes its own production lease after that capture.
pub fn restore_then<T>(
    root: &Path,
    padding: Option<Vec<u8>>,
    then: impl FnOnce(&mut EventStore, &Cas, &BTreeMap<String, String>, &Region<'_>) -> T,
) -> Result<(Cas, T), Failure> {
    let fixture = |error: String| Failure::new(FailureKind::FixtureFailed, error);
    let cas = Cas::open_existing(root.join("cas")).map_err(|e| fixture(e.to_string()))?;
    let mut store =
        EventStore::open(root.join("events.sqlite")).map_err(|e| fixture(e.to_string()))?;
    let state = store
        .task_projection(&cas, TASK_ID)
        .map_err(|e| fixture(e.to_string()))?
        .ok_or_else(|| fixture("the seed has no Task".into()))?;
    let run_id = af_store::store::task::task_run_id(TASK_ID).map_err(|e| fixture(e.to_string()))?;
    let events = store.replay(&run_id).map_err(|e| fixture(e.to_string()))?;
    // Expiry is not release. An expired setup lease must never be healed by a reader's lease.
    let expected = [
        "opened",
        "plan_proposed",
        "lease_released",
        "lease_taken",
        "plan_admitted",
        "lease_released",
    ];
    if events.len() != expected.len()
        || events
            .iter()
            .zip(expected)
            .any(|(event, kind)| event.payload["change"]["kind"].as_str() != Some(kind))
        || !state.admitted
    {
        return Err(fixture(
            "the seed must hold exactly the admitted Task with both setup leases released".into(),
        ));
    }
    if now_ms().map_err(fixture)? >= state.revision.limits.deadline_unix_ms {
        return Err(fixture(
            "the seed Task's original deadline has elapsed".into(),
        ));
    }
    let plan_id = state
        .plan_id
        .ok_or_else(|| fixture("the seed Task has no plan".into()))?;
    let plan: ExecutionPlan = serde_json::from_value(
        cas.get_artifact(&plan_id)
            .map_err(|e| fixture(e.to_string()))?
            .payload,
    )
    .map_err(|e| fixture(e.to_string()))?;
    let graph: CompiledTask = serde_json::from_value(
        cas.get_artifact(&plan.compiled_graph_id)
            .map_err(|e| fixture(e.to_string()))?
            .payload,
    )
    .map_err(|e| fixture(e.to_string()))?;
    let mut compiler = compiler(&cas).map_err(fixture)?;
    let mut packages = BTreeMap::new();
    for (name, files) in [
        (fixtures::PIPELINE_PACKAGE, fixtures::pipeline_files()),
        (fixtures::AUTHOR_PACKAGE, fixtures::author_files(padding)),
        (fixtures::CHECKER_PACKAGE, fixtures::checker_files()),
    ] {
        let dependency = plan
            .dependencies
            .get(name)
            .ok_or_else(|| fixture(format!("the seed plan lacks {name}")))?;
        compiler
            .restore_package(
                &cas,
                name,
                &package_digest_from_files(&files),
                &dependency.artifact_id,
            )
            .map_err(fixture)?;
        packages.insert(name.to_string(), dependency.artifact_id.clone());
    }
    for name in [fixtures::AUTHOR_PACKAGE, fixtures::CHECKER_PACKAGE] {
        compiler
            .bind_worker(
                name,
                AdmittedWorkerSettings {
                    execution: WorkerExecutionV4::Command {},
                    invocation_policy_id: fixtures::POLICY_ID.into(),
                },
            )
            .map_err(fixture)?;
    }
    let region = Region {
        cas: &cas,
        compiler: &compiler,
        task: &state.revision,
        plan: &plan,
        graph: &graph,
    };
    let value = then(&mut store, &cas, &packages, &region);
    Ok((cas, value))
}

/// A setup write's result: a failure is `lease_expired` only when the Store reports its lease
/// lapsed or fenced, and the fixture's otherwise.
fn written<T>(
    store: &EventStore,
    lease: &TaskLease,
    result: Result<T, af_store::StoreError>,
) -> Result<T, Failure> {
    result.map_err(|error| {
        crate::cases::classify(store, lease, error.to_string(), FailureKind::FixtureFailed)
    })
}

/// End a setup writer's lease after its last write by releasing it through the public writer,
/// while it is live. A lease the Store reports lapsed is `lease_expired`: nothing is written for
/// it, and the setup that needed it fails rather than continuing under a replacement.
pub fn hand_over(store: &mut EventStore, cas: &Cas, lease: &TaskLease) -> Result<(), Failure> {
    let released = store.release_task_lease(cas, lease).map(|_| ());
    written(store, lease, released).map_err(|failure| {
        Failure::new(
            failure.kind,
            format!("releasing a setup lease failed: {}", failure.detail),
        )
    })
}

/// A fresh production lease of the measuring writer, taken through the public writer
/// immediately before a timed region, after [`Setup::hand_over`] released the setup writer's.
pub fn take_fresh_lease(store: &mut EventStore, cas: &Cas) -> Result<TaskLease, String> {
    store
        .take_task_lease(cas, TASK_ID, WRITER, fixtures::TASK_LEASE_MS)
        .map_err(|error| format!("taking a fresh lease before the region failed: {error}"))
}

/// What a timed region captures its own host and authority from, after the setup writes and
/// their capture are done.
pub struct Region<'a> {
    cas: &'a Cas,
    compiler: &'a TaskPlanCompiler,
    task: &'a TaskRevisionV1,
    plan: &'a ExecutionPlan,
    graph: &'a CompiledTask,
}

impl Region<'_> {
    /// Construct the real cold validator for operations that cannot execute a worker. The
    /// seed writer already captured the execution host; neither current-plan checking nor
    /// runtime construction uses it. This host refuses context and worker execution, so a
    /// future operation that needs those capabilities fails instead of silently omitting work.
    pub fn with_cold_validator<T>(
        &self,
        operation: impl FnOnce(&CapturedTaskAuthority<'_>, &dyn TaskOperatorHost) -> T,
    ) -> Result<T, String> {
        let host = ProbeDomain;
        let authority = CapturedTaskAuthority::new(
            self.compiler,
            &host,
            &af_runtime::task::host::NoTaskDeveloper,
        );
        Ok(operation(&authority, &host))
    }

    /// Capture a host and authority that no setup write used and hand them to `operation`. The
    /// authority's plan validator is new, so the region's first check recompiles the plan, as
    /// a first check after admission does in a fresh process. The capture validates the plan
    /// through the compiler, not through that validator; callers run it before taking the
    /// region's lease.
    pub fn capture<T>(
        &self,
        operation: impl FnOnce(&CapturedTaskAuthority<'_>, &dyn TaskOperatorHost) -> T,
    ) -> Result<T, String> {
        captured(
            self.cas,
            self.compiler,
            self.task,
            self.plan,
            self.graph.clone(),
            operation,
        )
    }
}

/// Refuse to time a check through an authority whose validator already holds a validated
/// plan: that check would reuse it instead of recompiling, and the region would not be cold.
pub fn require_cold(authority: &CapturedTaskAuthority<'_>) -> Result<(), String> {
    if authority.holds_validated_plan() {
        return Err(
            "the region's authority already holds a validated plan, so its first \
                    check would not be cold"
                .into(),
        );
    }
    Ok(())
}

/// Capture the host and the authority over `compiler` and hand them to `operation`. Capturing
/// validates the plan again; callers keep it outside any timed region and before any lease
/// they hold has to last.
fn captured<T>(
    cas: &Cas,
    compiler: &TaskPlanCompiler,
    task: &TaskRevisionV1,
    plan: &ExecutionPlan,
    graph: CompiledTask,
    operation: impl FnOnce(&CapturedTaskAuthority<'_>, &dyn TaskOperatorHost) -> T,
) -> Result<T, String> {
    let host = af_runtime::task::host::CapturedTaskHost::capture_with_models(
        cas,
        compiler,
        task,
        plan,
        graph,
        &af_runtime::task::host::EmptyTaskEnvironment,
        &ProbeDomain,
        &BTreeMap::new(),
    )?;
    let authority =
        CapturedTaskAuthority::new(compiler, &host, &af_runtime::task::host::NoTaskDeveloper);
    Ok(operation(&authority, &host))
}

impl AuthorityFixture {
    /// Wait only until a production renewal can advance the durable expiry, then perform
    /// exactly one protected write. This is setup for log fixtures; persistence_fs_v3
    /// explicitly includes this coordination and its reads in the measured region.
    /// No write is retried. A stalled/backwards wall clock is bounded by one monotonic second;
    /// lease expiry/fencing is checked on every observation and still checked by the writer.
    pub fn renew(&mut self) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let expiry = self
                .store
                .task_lease_state(&self.lease)
                .map_err(|e| e.to_string())?;
            let now = now_ms()?;
            if now
                .checked_add(fixtures::TASK_LEASE_MS)
                .is_some_and(|next| next > expiry)
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err("host clock did not permit a lease renewal within one second".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        self.store
            .renew_task_lease(&self.cas, &self.lease, fixtures::TASK_LEASE_MS)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn run_id(&self) -> Result<String, String> {
        af_store::store::task::task_run_id(TASK_ID).map_err(|error| error.to_string())
    }
}

/// The stable semantic projection of an admitted Task over the two-node graph: phase,
/// admission, graph order and slots, and every captured package's identity and envelope size.
/// Lease, clock and revision metadata (the revision carries a deadline) stay outside it.
pub fn semantic_projection(
    cas: &Cas,
    state: &TaskProjection,
    plan: &ExecutionPlan,
    graph: &CompiledTask,
) -> Result<Value, String> {
    let mut packages = serde_json::Map::new();
    for (name, dependency) in &plan.dependencies {
        let envelope_bytes = cas
            .stored_len(&dependency.artifact_id)
            .map_err(|error| error.to_string())?;
        packages.insert(
            name.clone(),
            json!({"artifact_id": dependency.artifact_id,
                   "content_id": dependency.content_digest,
                   "envelope_bytes": envelope_bytes}),
        );
    }
    let slots: serde_json::Map<String, Value> = graph
        .slots
        .iter()
        .map(|(slot, declaration)| (slot.clone(), json!(declaration.worker)))
        .collect();
    Ok(json!({
        "task_id": state.task_id,
        "phase": serde_json::to_value(&state.phase).map_err(|error| error.to_string())?,
        "admitted": state.admitted,
        "plan_recorded": state.plan_id.is_some(),
        "graph_order": graph.order,
        "graph_slots": slots,
        "packages": packages,
    }))
}

/// A domain that admits nothing: the measured constructors never execute a node, and an
/// accidental execution must fail rather than succeed.
pub struct ProbeDomain;

impl TaskOperatorHost for ProbeDomain {
    fn prepare_context(
        &self,
        _: &Cas,
        _: &TaskInvocationV1,
        _: &CompiledNode,
        _: &ReservedTaskAttempt,
    ) -> Result<String, String> {
        Err("the performance probe executes no Worker".into())
    }

    fn execute(
        &self,
        _: &Cas,
        _: &TaskInvocationV1,
        _: &CompiledNode,
        _: Option<&PreparedTaskAttempt>,
        _: Option<&std::sync::atomic::AtomicBool>,
    ) -> TaskWorkOutput {
        // These workloads only validate a plan and construct its runtime. Any execution is
        // outside the workload contract and must fail the sample, never dispatch a Worker.
        panic!("the performance probe must not execute a node")
    }
}

impl TaskDomain for ProbeDomain {
    fn validate_context(
        &self,
        _: &Cas,
        _: &TaskInvocationV1,
        _: &ReservedTaskAttempt,
        _: &str,
    ) -> Result<(), String> {
        Err("the performance probe admits no context".into())
    }

    fn validate_output(
        &self,
        _: &Cas,
        _: &TaskRevisionV1,
        _: &ExecutionPlan,
        _: &TaskInvocationV1,
        _: &TaskOutputV1,
        _: &CompiledNode,
    ) -> Result<(), String> {
        Err("the performance probe admits no output".into())
    }

    fn validate_result(&self, _: &Cas, _: &TaskRevisionV1, _: &TaskResultV1) -> Result<(), String> {
        Err("the performance probe admits no result".into())
    }
}
