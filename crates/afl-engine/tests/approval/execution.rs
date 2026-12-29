use crate::approval_fixture::*;
use af_connector::{Connector, Operation, protocol, schema_digest};
use afl_engine::reducer::{
    Error as ReduceError, Outcome as RunOutcome, Program, Result, SourceExecution,
    execution::{
        Adapter, AdmittedExecution, Allowance, Call, ClockEvidence, ClockSample, DecisionResponse,
        DispatchKind, ExecutionPolicy, Host, Observation, OperationPin, PinnedSubrun,
        builtin_review,
    },
};
use afl_engine::{
    approval::{self, Admission, PreparedDecision, RunContext, VerifiedTrust},
    migration::{
        CutoverRequest, MigrationError, RecoveryAction, VerificationInput, abort_cutover,
        begin_cutover, enter_reconciling, execute_cutover, recover_migration,
    },
    storage::{
        CutoverState, DecisionStatus, EffectKey, EffectRequest, EffectState, Error as StoreError,
        FrameKey, Reservation, Store,
    },
};
use afl_ir::package::{self, LockMode};
use ed25519_dalek::SigningKey;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::tempdir;

const REMOTE: &str = "@af/git@1.tag@1";
const ISSUE_READ: &str = "@af/github@2.fetch_issue@2";
const PROVIDER: &str = "@std/agent@1.run@1";
const PROVIDER_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["hello"], max_tokens: 2, on_overflow: fail }
  step first = agent.run(agent: worker, context: ctx)
  step second = agent.run(agent: worker, context: ctx)
  outputs { blockers: second.blockers }
}
"#;
const LOCAL: &str = "@std/notify@1.send@1";
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REMOTE_SOURCE: &str = r#"afl 1
import "@af/git@1" as git
workflow tag_release {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    target_sha: git.Sha
  }
  limits { max_active_wall: 3m, max_wall: 6m }
  step approve = decide(choice: ["ok", "no"], authorized_choices: ["ok"], quorum: 1 of policy.maintainers, expires: 2m, bind: [in.repo, in.target_sha])
  require approve is "ok" else cancel("Tag declined")
  step tag = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 1m)
  outputs { commit_sha: tag.commit_sha }
}
"#;
const LOCAL_SOURCE: &str = r#"afl 1
import "@std/notify@1" as notify
workflow local_call {
  limits { max_active_wall: 2m, max_wall: 2m }
  step print = call notify.send@1(recipient: policy.maintainers, message: "fixture", timeout: 1m)
  outputs { ran: true }
}
"#;

fn pinned(dir: &Path, source: Option<&str>) -> Program {
    let file = dir.join("workflow.afl");
    if let Some(source) = source {
        fs::write(&file, source).unwrap();
        let loaded = package::load(&file, LockMode::Generate).unwrap();
        fs::write(dir.join("afl.lock"), loaded.lock_bytes()).unwrap();
    }
    Program::compile(
        &package::load(&file, LockMode::Check).unwrap(),
        "workflow.afl",
    )
    .unwrap()
}

fn bindings(operation: &str) -> (Value, Value) {
    if operation == REMOTE {
        (
            json!({"repo": REPO, "target_sha": SHA}),
            json!({"allowed_repos": [REPO]}),
        )
    } else {
        (json!({}), json!({}))
    }
}

fn pin(operation: &str, tokens: u64) -> ExecutionPolicy {
    ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "fixture-boot".into(),
            boot_ms: 0,
            utc_upper_ms: NOW,
            utc_lower_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 50,
            tokens,
        },
        operations: BTreeMap::from([(
            operation.into(),
            OperationPin {
                adapter_digest: digest('a'),
                authority_instance_id: "fixture-authority".into(),
                kind: if operation == REMOTE {
                    DispatchKind::RemoteMutation
                } else {
                    DispatchKind::Local
                },
                ceiling: Allowance {
                    cost_microusd: 10,
                    tokens: 2,
                },
            },
        )]),
        providers: BTreeMap::new(),
    }
}

fn setup(dir: &Path, source: &str, operation: &str, pin: &ExecutionPolicy) -> (Program, Store) {
    let fixture = Fixture::new();
    let document = fixture.trust_document();
    let trust = VerifiedTrust::verify(&document, &fixture.anchor(), NOW).unwrap();
    fs::write(dir.join("trust.toml"), document).unwrap();
    let program = pinned(dir, Some(source));
    let (inputs, policy) = bindings(operation);
    let run = program
        .execution_context(run(&trust, false), &inputs, &policy, pin)
        .unwrap();
    let store_path = dir.join("store.sqlite");
    let mut store = if store_path.exists() {
        Store::open(store_path).unwrap()
    } else {
        Store::create(store_path).unwrap()
    };
    start(
        &mut store,
        &fixture,
        &run,
        &Admission {
            trust: &trust,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    (program, store)
}

struct TestHost<'a> {
    dir: &'a Path,
    pin: &'a ExecutionPolicy,
    trust: VerifiedTrust,
    cancellation: AtomicBool,
    checks: AtomicU32,
    clock_offset_ms: AtomicI64,
    mode: &'a str,
    connector: Option<Connector>,
}

impl<'a> TestHost<'a> {
    fn new(dir: &'a Path, pin: &'a ExecutionPolicy, mode: &'a str) -> Self {
        let document = fs::read_to_string(dir.join("trust.toml")).unwrap();
        Self {
            dir,
            pin,
            trust: VerifiedTrust::verify(&document, &Fixture::new().anchor(), NOW).unwrap(),
            cancellation: AtomicBool::new(false),
            checks: AtomicU32::new(0),
            clock_offset_ms: AtomicI64::new(0),
            mode,
            connector: None,
        }
    }

    fn pause(&self, name: &str) {
        fs::write(self.dir.join(name), b"ready").unwrap();
        loop {
            std::thread::park();
        }
    }
}

impl Host for TestHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        &self.trust
    }
    fn clock(&self) -> Result<ClockSample> {
        let mut clock = self.pin.origin.clone();
        clock.utc_upper_ms += self.clock_offset_ms.load(Ordering::Relaxed);
        match self.mode {
            "elapsed" => clock.boot_ms += 360_001,
            "late" => clock.boot_ms += 130_000,
            "rebooted" => clock.boot_id = "fixture-reboot".into(),
            "subrun-recover" => clock.utc_upper_ms += 12_000,
            "subrun-child-expired" => clock.utc_upper_ms += 56_000,
            "subrun-interrupt"
            | "subrun-pool-busy"
            | "subrun-cancel-on-return"
            | "subrun-clock-lost"
            | "subrun-clock-deadline"
            | "subrun-clock-regressed" => {
                let db = rusqlite::Connection::open_with_flags(
                    self.dir.join("store.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                let leaf_state: Option<(String, bool)> = db
                    .query_row(
                        "SELECT state, EXISTS(
                            SELECT 1 FROM checkpoints
                            WHERE run_id = effects.effect_id AND frame_key = 'fk1:$outputs'
                        ) FROM effects WHERE frame_key = 'fk1:leaf'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .unwrap();
                if self.mode == "subrun-cancel-on-return" {
                    clock.utc_upper_ms += 12_000;
                    if leaf_state.is_some_and(|(_, outputs)| outputs) {
                        self.cancellation.store(true, Ordering::Release);
                    }
                } else if self.mode == "subrun-clock-regressed" {
                    // The leaf's last admission succeeds before the closing check regresses.
                    if leaf_state.is_some_and(|(state, outputs)| state == "reserved" && outputs)
                        && self.checks.swap(1, Ordering::Relaxed) != 0
                    {
                        clock.boot_ms -= 1;
                        clock.utc_upper_ms += 12_000;
                    }
                } else if matches!(self.mode, "subrun-clock-lost" | "subrun-clock-deadline") {
                    // One lost reading while the grandchild ends, after its outputs are stored.
                    if leaf_state.is_some_and(|(state, outputs)| state == "reserved" && outputs)
                        && self.checks.swap(1, Ordering::Relaxed) == 0
                    {
                        return Err(if self.mode == "subrun-clock-deadline" {
                            ReduceError::Deadline
                        } else {
                            ReduceError::HostUnavailable("clock".into())
                        });
                    }
                } else if leaf_state.is_some_and(|(state, _)| state == "reserved") {
                    if self.mode == "subrun-interrupt" {
                        return Err(ReduceError::PinMismatch);
                    }
                    // Busy once: later clock reads must not hide a wrongly settled child.
                    if self.checks.swap(1, Ordering::Relaxed) == 0 {
                        return Err(afl_engine::pool::PoolError::LaunchLockBusy {
                            pool: "bench_pool".into(),
                            path: "launch.lock".into(),
                        }
                        .into());
                    }
                }
            }
            _ => {}
        }
        Ok(ClockSample {
            evidence: clock,
            observed_utc_ms: NOW,
        })
    }
    fn revoked(&self) -> Result<BTreeSet<String>> {
        let mut revoked = BTreeSet::new();
        if self.mode == "revoked" {
            revoked.insert(MAINTAINER.into());
        } else if self.mode == "subrun-capacity-after-revocation" {
            revoked.insert(REQUESTER.into());
        }
        Ok(revoked)
    }
    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn subrun(&self, pin: &str) -> Result<PinnedSubrun> {
        if self.mode == "subrun-dispatch-cancel-timed" {
            self.clock_offset_ms.store(
                if pin == digest('a') { 1_000 } else { 3_000 },
                Ordering::Relaxed,
            );
        }
        let directory = if pin == digest('a') && self.mode.starts_with("subrun-") {
            "child"
        } else if pin == digest('b') && self.mode != "subrun-orphan" {
            "leaf"
        } else if pin == digest('c') {
            "capacity"
        } else {
            return Err(ReduceError::PinMismatch);
        };
        Ok(PinnedSubrun {
            program: pinned(&self.dir.join(directory), None),
            policy: json!({}),
            env: json!({}),
        })
    }

    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
        if let Some(provider) = call.provider {
            return Ok((self, &self.pin.providers[provider]));
        }
        let pin = &self.pin.operations[call.operation];
        if call.operation == LOCAL
            && let Some(connector) = &self.connector
        {
            return Ok((connector, pin));
        }
        Ok((self, pin))
    }
    fn authorize(&self, _: &RunContext, call: &Call<'_>) -> Result<()> {
        let checks = self.checks.fetch_add(1, Ordering::Relaxed) + 1;
        // Admission checks the decision target and then the call. This third
        // check is the launch veto after the reservation transaction commits.
        if call.operation == REMOTE && self.mode == "before" && checks == 3 {
            self.pause("reserved");
        }
        Ok(())
    }

    fn decision(&self, prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
        if self.mode == "pending" {
            return Ok(None);
        }
        let inline = prepared.choices().contains("approve");
        let choice = match (self.mode, inline) {
            ("deny", false) => "no",
            ("deny", true) => "reject",
            (_, false) => "ok",
            (_, true) => "approve",
        };
        Ok(Some(DecisionResponse {
            choice: choice.into(),
            receipt: signed(prepared, choice, |bytes| {
                vec![proof(MAINTAINER, &SigningKey::from_bytes(&[4; 32]), bytes)]
            }),
        }))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_resume_reaps_orphan_when_parent_expires() {
    subrun_lifecycle("subrun-orphan", "elapsed", None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn root_preserves_handoff_after_transient_child_deadline_error() {
    subrun_lifecycle(
        "subrun-clock-deadline",
        "subrun-clock-back",
        Some("succeeded"),
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_preserves_handoff_after_a_regressing_clock_reading() {
    subrun_lifecycle(
        "subrun-clock-regressed",
        "subrun-clock-back",
        Some("succeeded"),
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_resume_excludes_nested_suspension_from_active_time() {
    subrun_lifecycle("subrun-interrupt", "subrun-recover", Some("succeeded"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_stays_resumable_when_a_worker_pool_is_busy() {
    subrun_lifecycle("subrun-pool-busy", "subrun-recover", Some("succeeded"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_stays_resumable_when_a_clock_reading_is_lost_at_its_end() {
    subrun_lifecycle("subrun-clock-lost", "subrun-clock-back", Some("succeeded"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_resume_charges_unsuspended_time_against_active_allowance() {
    subrun_lifecycle("subrun-orphan", "subrun-recover", Some("cancelled"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_cancelled_after_last_frame_settles_descendants_as_cancelled() {
    subrun_lifecycle("subrun-interrupt", "subrun-cancel-on-return", None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_cancellation_preserves_uncertain_dispatch_for_replay() {
    uncertain_subrun_lifecycle(None, false);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_cleanup_preserves_uncertain_grandchild_across_reopens() {
    for mode in [
        "subrun-still-cancelled",
        "elapsed",
        "subrun-child-expired",
        "subrun-revoked",
    ] {
        uncertain_subrun_lifecycle(Some(mode), false);
        uncertain_subrun_lifecycle(Some(mode), true);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn uncertain_subrun_lifecycle(cleanup: Option<&str>, without_attempt: bool) {
    use afl_engine::{
        reducer::{
            execution::{builtin_subrun, reconcile_revoked_subruns_with_owner},
            subruns::coordinator,
        },
        storage,
        subrun::{
            DEPTH_TIER_COUNT, DepthTierUsage, Error as SubrunError, RunLifecycle, SUBRUN_OP_ID,
            derive_child_run_id, local::recovered_suspension,
        },
    };

    let dir = tempdir().unwrap();
    let path = dir.path();
    let child_dir = path.join("child");
    let leaf_dir = path.join("leaf");
    fs::create_dir(&child_dir).unwrap();
    fs::create_dir(&leaf_dir).unwrap();
    pinned(
        &leaf_dir,
        Some(&format!(
            r#"afl 1
import "@af/github@2" as gh
workflow subrun_leaf {{
  limits {{ max_active_wall: 10s, max_wall: 20s }}
  step issue = call gh.fetch_issue@2(repo: "{REPO}", issue_number: 17, timeout: 1s)
  outputs {{ title: issue.title }}
}}
"#
        )),
    );
    let child_pin = digest('a');
    let leaf_pin = digest('b');
    pinned(
        &child_dir,
        Some(&format!(
            r#"afl 1
import "@std/control@1" as control
workflow subrun_child {{
  limits {{ max_active_wall: 10s, max_wall: 55s, max_subrun_depth: 1 }}
  step leaf = call control.spawn_subrun@1(
    target: "subrun_leaf", pin_digest: "{leaf_pin}", authority_ops: ["{ISSUE_READ}"],
    child_max_active_wall: 10s, child_max_wall: 20s,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ status: leaf.status }}
}}
"#
        )),
    );
    let capacity_pin = digest('c');
    let capacity_step = format!(
        r#"step capacity = call control.spawn_subrun@1(
    target: "reference", pin_digest: "{capacity_pin}", child_max_active_wall: 1s,
    child_max_wall: 2s, child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )"#
    );
    let followup = if cleanup.is_some() {
        let capacity_dir = path.join("capacity");
        fs::create_dir(&capacity_dir).unwrap();
        pinned(
            &capacity_dir,
            Some(
                "afl 1\nworkflow reference {\n  limits { max_active_wall: 1s, max_wall: 2s }\n  outputs { value: 42 }\n}\n",
            ),
        );
        capacity_step.as_str()
    } else {
        ""
    };
    let program = pinned(
        path,
        Some(&format!(
            r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  limits {{ max_active_wall: 30s, max_wall: 2m, max_subrun_depth: 2 }}
  step child = call control.spawn_subrun@1(
    target: "subrun_child", pin_digest: "{child_pin}", authority_ops: ["{SUBRUN_OP_ID}", "{ISSUE_READ}"],
    child_max_active_wall: 10s, child_max_wall: 55s, child_max_subrun_depth: 1,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  {followup}
  outputs {{ status: child.status }}
}}
"#
        )),
    );
    let fixture = Fixture::new();
    fs::write(path.join("trust.toml"), fixture.trust_document()).unwrap();
    let mut execution = pin(ISSUE_READ, 0);
    execution.operations.get_mut(ISSUE_READ).unwrap().ceiling = Allowance {
        cost_microusd: 0,
        tokens: 0,
    };
    execution
        .operations
        .insert(SUBRUN_OP_ID.into(), builtin_subrun(SUBRUN_OP_ID).unwrap());
    let dispatch_mode = if cleanup.is_some() {
        "subrun-dispatch-cancel-timed"
    } else {
        "subrun-dispatch-cancel"
    };
    let host = TestHost::new(path, &execution, dispatch_mode);
    let mut context = run(host.trust(), false);
    context.workflow = "subrun_parent".into();
    let empty = json!({});
    let context = program
        .execution_context(context, &empty, &empty, &execution)
        .unwrap();
    let db = path.join("store.sqlite");
    let mut store = Store::create(&db).unwrap();
    start(
        &mut store,
        &fixture,
        &context,
        &Admission {
            trust: host.trust(),
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let execute = |store: &mut Store, host: &TestHost<'_>| {
        program.execute(store, &context.run_id, &empty, &empty, &execution, host)
    };
    let owner = cleanup.map(|_| coordinator().unwrap());
    let execute_owned = |store: &mut Store, host: &TestHost<'_>| {
        program.execute_with_owner(
            store,
            &context.run_id,
            &empty,
            &empty,
            &execution,
            host,
            owner.as_ref(),
        )
    };
    let result = execute_owned(&mut store, &host);
    assert!(
        matches!(&result, Err(ReduceError::UncertainDispatch { frame, .. }) if frame == "fk1:issue"),
        "{result:?}"
    );
    let handoff = |parent, frame| EffectKey {
        authority_instance_id: "afl/local-subrun@1".into(),
        effect_id: derive_child_run_id(parent, &FrameKey::new(frame).unwrap()).unwrap(),
    };
    let child = handoff(&context.run_id, "fk1:child");
    let leaf = handoff(&child.effect_id, "fk1:leaf");
    let effect_key = EffectKey {
        authority_instance_id: execution.operations[ISSUE_READ]
            .authority_instance_id
            .clone(),
        effect_id: fs::read_to_string(path.join("issue-dispatch")).unwrap(),
    };
    let child_entry = store.effect(&child).unwrap().unwrap();
    let leaf_entry = store.effect(&leaf).unwrap().unwrap();
    let issue_entry = store.effect(&effect_key).unwrap().unwrap();
    let observed_issue = EffectState::Completed(
        serde_json::to_vec(&json!({
            "author": REQUESTER,
            "editors": [],
            "title": "Observed issue",
            "requirements_ref": format!("artifact:{}@text/markdown:1", digest('a')),
        }))
        .unwrap(),
    );
    let dispatched_request = issue_entry.0.clone();
    assert_eq!(child_entry.0.run_id, context.run_id);
    assert_eq!(leaf_entry.0.run_id, child.effect_id);
    assert_eq!(issue_entry.0.run_id, leaf.effect_id);
    assert_eq!(child_entry.1, EffectState::Reserved);
    assert_eq!(leaf_entry.1, EffectState::Reserved);
    assert_eq!(issue_entry.1, EffectState::Ambiguous);
    let assert_attempts = |expected| {
        let reader =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let (total, original): (i64, i64) = reader
            .query_row(
                "SELECT count(*), count(CASE WHEN authority_id = ?1 AND effect_id = ?2
                     AND run_id = ?3 AND cost_microusd = 0 AND tokens = 0 AND launched = 1
                     THEN 1 END) FROM operation_attempts",
                (
                    &effect_key.authority_instance_id,
                    &effect_key.effect_id,
                    &leaf.effect_id,
                ),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((total, original), (expected, expected));
        let reads: i64 = reader
            .query_row(
                "SELECT count(*) FROM effects WHERE op_id = ?1",
                [ISSUE_READ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reads, 1);
    };
    assert_attempts(1);
    if without_attempt {
        // Remove only the local launch bookkeeping. The original zero-charge
        // read, its ambiguous state and the occupied owner all survive.
        let removed = rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "DELETE FROM operation_attempts WHERE authority_id = ?1 AND effect_id = ?2
                 AND run_id = ?3 AND cost_microusd = 0 AND tokens = 0 AND launched = 1",
                (
                    &effect_key.authority_instance_id,
                    &effect_key.effect_id,
                    &leaf.effect_id,
                ),
            )
            .unwrap();
        assert_eq!(removed, 1);
    }
    let expected_attempts = i64::from(!without_attempt);
    let assert_pending = |store: &Store| {
        assert_eq!(store.effect(&child).unwrap().unwrap(), child_entry);
        assert_eq!(store.effect(&leaf).unwrap().unwrap(), leaf_entry);
        assert_eq!(store.effect(&effect_key).unwrap().unwrap(), issue_entry);
        assert_attempts(expected_attempts);
        assert_eq!(
            fs::read_to_string(path.join("issue-dispatch")).unwrap(),
            effect_key.effect_id
        );
    };
    let assert_remaining = |store: &Store, at| {
        assert_eq!(
            recovered_suspension(store, &child_entry.0, 10_000, at),
            (8_000, Some(leaf.effect_id.clone())),
            "{cleanup:?}: active allowance at {at}"
        );
    };
    if let Some(owner) = &owner {
        assert_remaining(&store, NOW + 3_000);
        assert_eq!(
            owner.lock().unwrap().local_suspension(&child.effect_id),
            Some((8_000, leaf.effect_id.as_str()))
        );
    }
    let root_header = store.run(&context.run_id).unwrap().unwrap();
    let headers = [&child, &leaf].map(|key| store.run(&key.effect_id).unwrap().unwrap());
    drop(store);

    if let (Some(mode), Some(owner)) = (cleanup, owner.as_ref()) {
        let probe_dir = path.join("probe");
        fs::create_dir(&probe_dir).unwrap();
        let probe = pinned(
            &probe_dir,
            Some(&format!(
                r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  limits {{ max_active_wall: 5s, max_wall: 10s, max_subrun_depth: 1 }}
  {capacity_step}
  outputs {{ status: capacity.status }}
}}
"#
            )),
        );
        let mut probe_execution = execution.clone();
        probe_execution.origin.utc_upper_ms += 400_000;
        let probe_host = TestHost::new(path, &probe_execution, "subrun-capacity-after-revocation");
        let mut probe_context = run(probe_host.trust(), true);
        probe_context.workflow.clone_from(&context.workflow);
        probe_context.run_id = "run_capacity_probe".into();
        let probe_context = probe
            .execution_context(probe_context, &empty, &empty, &probe_execution)
            .unwrap();
        start(
            &mut Store::open(&db).unwrap(),
            &fixture,
            &probe_context,
            &Admission {
                trust: probe_host.trust(),
                revoked: &probe_host.revoked().unwrap(),
                now_ms: NOW,
            },
        );
        let probe_id = &probe_context.run_id;
        let probe_child = handoff(probe_id, "fk1:capacity");
        let run_probe = |store: &mut Store| {
            probe.execute_with_owner(
                store,
                probe_id,
                &empty,
                &empty,
                &probe_execution,
                &probe_host,
                Some(owner),
            )
        };
        let capacity_usage = || {
            let owner = owner.lock().unwrap();
            (
                std::array::from_fn::<_, DEPTH_TIER_COUNT, _>(|depth| {
                    *owner.tier_usage(depth as u8).unwrap()
                }),
                owner.worker("local").unwrap().clone(),
            )
        };
        let occupied = capacity_usage();
        assert_eq!(occupied.0[0].reserved_return_slots, 1);
        assert_eq!(occupied.0[1].reserved_return_slots, 1);
        assert_eq!(occupied.0[2].active_slots, 1);
        assert_eq!(occupied.1.used_slots, 1);
        let assert_probe_refused = |store: &mut Store| {
            let result = run_probe(store);
            assert!(
                matches!(
                    result,
                    Err(ReduceError::Subrun(SubrunError::DepthTierSaturated {
                        depth: 0,
                        ..
                    }))
                ),
                "{mode}: {result:?}"
            );
            assert_eq!(capacity_usage(), occupied);
            assert_eq!(owner.lock().unwrap().run_state(probe_id), None);
            assert_eq!(store.effect(&probe_child).unwrap(), None);
        };
        let cleanup = |store: &mut Store, clock_offset_ms| {
            let successor = TestHost::new(path, &execution, mode);
            successor
                .clock_offset_ms
                .store(clock_offset_ms, Ordering::Relaxed);
            if mode == "subrun-revoked" {
                reconcile_revoked_subruns_with_owner(
                    store,
                    &context,
                    successor.trust(),
                    &BTreeSet::from([context.on_behalf_of.clone()]),
                    &execution,
                    successor.clock().unwrap().evidence,
                    Some(owner),
                )
                .map(|()| None)
            } else {
                successor
                    .cancellation
                    .store(mode == "subrun-still-cancelled", Ordering::Release);
                execute_owned(store, &successor).map(Some)
            }
        };
        for offset in [4_000, 4_001] {
            let mut reopened = Store::open(&db).unwrap();
            assert_probe_refused(&mut reopened);
            let result = cleanup(&mut reopened, offset);
            assert!(
                matches!(&result, Err(ReduceError::Subrun(SubrunError::UnresolvedLaunch {
                    run_id, effect,
                })) if run_id == &leaf.effect_id && effect == &effect_key),
                "{mode}: {result:?}"
            );
            assert_pending(&reopened);
            assert_remaining(&reopened, NOW + offset);
            assert_probe_refused(&mut reopened);
        }
        let mut reopened = Store::open(&db).unwrap();
        let child_admission: Value = serde_json::from_slice(&headers[0].bytes).unwrap();
        let leaf_admission: Value = serde_json::from_slice(&headers[1].bytes).unwrap();
        let child_handoff: Value =
            serde_json::from_slice(&child_entry.0.consumer.args_jcs).unwrap();
        let leaf_handoff: Value = serde_json::from_slice(&leaf_entry.0.consumer.args_jcs).unwrap();
        assert_eq!(child_handoff["recorded_at_ms"], NOW + 1_000);
        assert_eq!(
            child_handoff["record"]["propagated_active_deadline_ms"],
            NOW + 11_000
        );
        assert_eq!(child_admission["started_at_ms"], NOW + 1_000);
        assert_eq!(leaf_handoff["recorded_at_ms"], NOW + 3_000);
        assert_eq!(leaf_admission["started_at_ms"], NOW + 3_000);
        // The observation settles the exact request without reserving or dispatching it.
        reopened
            .record_reconciliation(&issue_entry.0, &observed_issue)
            .unwrap();
        assert_remaining(&reopened, NOW + 4_001);
        assert_probe_refused(&mut reopened);
        drop(reopened);

        let expected_reason = match mode {
            "subrun-child-expired" => "child deadline",
            "subrun-revoked" => "parent requester revoked",
            _ => "parent deadline or cancellation",
        };
        let capacity = handoff(&context.run_id, "fk1:capacity");
        let assert_free = || {
            let (tiers, worker) = capacity_usage();
            assert_eq!(tiers, [DepthTierUsage::default(); DEPTH_TIER_COUNT]);
            assert_eq!((worker.used_slots, worker.used_bytes), (0, 0));
        };
        let admit_probe = |store: &mut Store| {
            assert_free();
            let result = run_probe(store);
            assert!(
                matches!(
                    &result,
                    Ok(RunOutcome::Succeeded(outputs)) if outputs == &json!({"status": "succeeded"})
                ),
                "{mode}: {result:?}"
            );
            assert!(store.run(&probe_child.effect_id).unwrap().is_some());
            let usage = capacity_usage();
            assert_eq!((usage.0[0].active_slots, usage.1.used_slots), (1, 1));
            assert_attempts(expected_attempts);
            usage
        };
        let mut first_completions = None;
        let mut child_expiry_usage = None;
        let mut probe_usage = None;
        for offset in [5_000, 5_001] {
            let mut reopened = Store::open(&db).unwrap();
            let result = cleanup(&mut reopened, offset);
            match mode {
                "subrun-child-expired" => {
                    assert!(
                        matches!(
                            &result,
                            Ok(Some(RunOutcome::Succeeded(outputs))) if outputs == &json!({"status": "cancelled"})
                        ),
                        "{mode}: {result:?}"
                    );
                    // This sibling must acquire the same tier and sole local worker
                    // in the very execution that cleans up the expired child.
                    let (_, EffectState::Completed(bytes)) =
                        reopened.effect(&capacity).unwrap().unwrap()
                    else {
                        panic!("eligible sibling did not run after child cleanup");
                    };
                    let completion: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(completion["outcome"]["child_run_id"], capacity.effect_id);
                    assert_eq!(completion["outcome"]["status"], "succeeded");
                    assert_eq!(completion["settled_at_ms"], NOW + 61_000);
                    assert!(reopened.run(&capacity.effect_id).unwrap().is_some());
                }
                "subrun-revoked" => assert!(matches!(result, Ok(None)), "{result:?}"),
                _ => assert!(
                    matches!(result, Err(ReduceError::Deadline)),
                    "{mode}: {result:?}"
                ),
            }
            let completions = [(&child_entry.0, &headers[0]), (&leaf_entry.0, &headers[1])].map(
                |(request, header)| {
                    let (saved, state) = reopened.effect(&request.key).unwrap().unwrap();
                    assert_eq!(&saved, request);
                    let EffectState::Completed(bytes) = state else {
                        panic!("cleanup left a pending handoff");
                    };
                    let completion: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(completion["outcome"]["child_run_id"], request.key.effect_id);
                    assert_eq!(completion["outcome"]["status"], "cancelled");
                    assert_eq!(completion["outcome"]["output_summary"], expected_reason);
                    assert_eq!(
                        &reopened.run(&request.key.effect_id).unwrap().unwrap(),
                        header
                    );
                    completion
                },
            );
            let settled_at_ms = match mode {
                "subrun-child-expired" => NOW + 61_000,
                // The 360,001 ms monotonic jump includes the pinned slew bound.
                "elapsed" => NOW + 396_182,
                _ => NOW + 5_000,
            };
            for completion in &completions {
                assert_eq!(completion["settled_at_ms"], settled_at_ms);
            }
            let wake = |parent, child| {
                reopened
                    .checkpoint(
                        parent,
                        &FrameKey::new(format!("fk1:~wake/{child}")).unwrap(),
                    )
                    .unwrap()
                    .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
            };
            // Rebuild the production clock from the original admission and
            // handoff after both cleanup passes. Of the 10s grant, 2s elapsed
            // before suspension and the entire interval through cleanup is suspended.
            assert_remaining(&reopened, settled_at_ms);
            assert_eq!(wake(&child.effect_id, &leaf.effect_id), None);
            let root_wake = wake(&context.run_id, &child.effect_id);
            if mode == "subrun-child-expired" {
                assert_eq!(root_wake.unwrap()["at_ms"], settled_at_ms);
            } else {
                assert_eq!(root_wake, None);
                assert_eq!(reopened.effect(&capacity).unwrap(), None);
            }
            if let Some(first) = &first_completions {
                assert_eq!(first, &completions);
            } else {
                first_completions = Some(completions);
            }
            assert_eq!(
                reopened.effect(&effect_key).unwrap().unwrap(),
                (dispatched_request.clone(), observed_issue.clone())
            );
            assert_attempts(expected_attempts);
            assert_eq!(reopened.run(&context.run_id).unwrap().unwrap(), root_header);
            for run_id in [&context.run_id, &child.effect_id, &leaf.effect_id] {
                assert_eq!(reopened.unresolved_effect(run_id).unwrap(), None);
            }
            assert_eq!(
                fs::read_to_string(path.join("issue-dispatch")).unwrap(),
                effect_key.effect_id
            );
            if mode == "subrun-child-expired" {
                // This root is still authorized. It reacquires its slot and runs
                // the sibling before the embedding owner completes the root.
                let usage = capacity_usage();
                assert_eq!((usage.0[0].active_slots, usage.1.used_slots), (1, 1));
                assert_eq!(
                    usage.0[1..],
                    [DepthTierUsage::default(); DEPTH_TIER_COUNT - 1]
                );
                if let Some(first_usage) = &child_expiry_usage {
                    assert_eq!(&usage, first_usage, "{mode}: repeated release");
                } else {
                    child_expiry_usage = Some(usage);
                }
                let owner = owner.lock().unwrap();
                assert_eq!(owner.run_state(&context.run_id), Some(RunLifecycle::Active));
                assert_eq!(
                    owner.run_state(&capacity.effect_id),
                    Some(RunLifecycle::Succeeded)
                );
            } else if let Some(probe_usage) = &probe_usage {
                assert_eq!(&capacity_usage(), probe_usage, "{mode}: repeated release");
            } else {
                // Keep the probe's root slot occupied across the replay to catch
                // a second release even if capacity counters saturate at zero.
                probe_usage = Some(admit_probe(&mut reopened));
            }
            let owner = owner.lock().unwrap();
            for run_id in [&child.effect_id, &leaf.effect_id] {
                assert_eq!(owner.run_state(run_id), Some(RunLifecycle::Cancelled));
                let record = owner.subrun(run_id).unwrap();
                assert_eq!(
                    record.outcome.as_ref().unwrap().output_summary,
                    expected_reason
                );
            }
            if mode != "subrun-child-expired" {
                assert_eq!(
                    owner.run_state(&context.run_id),
                    Some(RunLifecycle::Cancelled)
                );
            }
        }
        if mode == "subrun-child-expired" {
            owner
                .lock()
                .unwrap()
                .complete_run(&context.run_id, true)
                .unwrap();
            admit_probe(&mut Store::open(&db).unwrap());
        }
        owner.lock().unwrap().complete_run(probe_id, true).unwrap();
        assert_free();
        eprintln!(
            "{mode}, attemptless={without_attempt}: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts={expected_attempts}, child active allowance=8000 ms"
        );
        return;
    }

    let mut store = Store::open(&db).unwrap();
    let host = TestHost::new(path, &execution, "subrun-reconcile-unknown");
    assert!(matches!(
        execute(&mut store, &host),
        Err(ReduceError::UnknownOutcome(frame)) if frame == "fk1:issue"
    ));
    assert_pending(&store);
    let host = TestHost::new(path, &execution, "subrun-reconcile-store-error");
    assert!(matches!(
        execute(&mut store, &host),
        Err(ReduceError::Store(storage::Error::Invalid(
            "fixture reconciliation"
        )))
    ));
    assert_pending(&store);

    let host = TestHost::new(path, &execution, "subrun-reconcile-complete");
    for _ in 0..2 {
        let RunOutcome::Succeeded(outputs) = execute(&mut store, &host).unwrap() else {
            panic!("parent did not return after reconciliation");
        };
        assert_eq!(outputs, json!({"status": "succeeded"}));
    }
    assert!(matches!(
        store.effect(&effect_key).unwrap().unwrap().1,
        EffectState::Completed(_)
    ));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn subrun_lifecycle(interruption: &str, recovery: &str, child_status: Option<&str>) {
    use afl_engine::{
        reducer::execution::builtin_subrun,
        subrun::{SUBRUN_OP_ID, derive_child_run_id},
    };

    let dir = tempdir().unwrap();
    let child_dir = dir.path().join("child");
    fs::create_dir(&child_dir).unwrap();
    let child_pin = digest('a');
    let leaf_pin = digest('b');
    let leaf_dir = dir.path().join("leaf");
    fs::create_dir(&leaf_dir).unwrap();
    pinned(
        &leaf_dir,
        Some(
            r#"afl 1
workflow reference {
  limits { max_active_wall: 1s, max_wall: 20s }
  outputs { value: 42 }
}
"#,
        ),
    );
    pinned(
        &child_dir,
        Some(&format!(
            r#"afl 1
import "@std/control@1" as control
workflow subrun_child {{
  limits {{ max_active_wall: 10s, max_wall: 55s, max_subrun_depth: 1 }}
  step leaf = call control.spawn_subrun@1(
    target: "reference", pin_digest: "{leaf_pin}", child_max_active_wall: 1s,
    child_max_wall: 20s, child_admission_wait: 15s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ status: leaf.status }}
}}
"#
        )),
    );
    let program = pinned(
        dir.path(),
        Some(&format!(
            r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  limits {{ max_active_wall: 30s, max_wall: 2m, max_subrun_depth: 2 }}
  step child = call control.spawn_subrun@1(
    target: "subrun_child", pin_digest: "{child_pin}", authority_ops: ["{SUBRUN_OP_ID}"],
    child_max_active_wall: 10s, child_max_wall: 55s, child_max_subrun_depth: 1,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ status: child.status }}
}}
"#
        )),
    );
    let fixture = Fixture::new();
    fs::write(dir.path().join("trust.toml"), fixture.trust_document()).unwrap();
    let mut execution = pin(SUBRUN_OP_ID, 0);
    if interruption == "subrun-clock-regressed" {
        execution.origin.boot_ms = 1;
    }
    execution
        .operations
        .insert(SUBRUN_OP_ID.into(), builtin_subrun(SUBRUN_OP_ID).unwrap());
    let host = TestHost::new(dir.path(), &execution, interruption);
    let mut context = run(host.trust(), false);
    context.workflow = "subrun_parent".into();
    let inputs = json!({});
    let policy = json!({});
    let context = program
        .execution_context(context, &inputs, &policy, &execution)
        .unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    start(
        &mut store,
        &fixture,
        &context,
        &Admission {
            trust: host.trust(),
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let execute = |store: &mut Store, host: &TestHost<'_>| {
        program.execute(store, &context.run_id, &inputs, &policy, &execution, host)
    };
    // Interrupt before the leaf can run and resume with a fresh coordinator.
    let interrupted = execute(&mut store, &host);
    if interruption == "subrun-pool-busy" {
        assert!(matches!(interrupted, Err(ReduceError::Pool(_))));
    } else if matches!(
        interruption,
        "subrun-clock-deadline" | "subrun-clock-regressed"
    ) {
        assert_eq!(host.checks.load(Ordering::Relaxed), 1);
        assert!(matches!(interrupted, Err(ReduceError::Deadline)));
    } else if interruption == "subrun-clock-lost" {
        assert_eq!(host.checks.load(Ordering::Relaxed), 1);
        assert!(
            matches!(
                interrupted,
                Err(ReduceError::HostUnavailable(_) | ReduceError::Deadline)
            ),
            "{interrupted:?}"
        );
    } else {
        assert!(matches!(interrupted, Err(ReduceError::PinMismatch)));
    }
    let child = derive_child_run_id(&context.run_id, &FrameKey::new("fk1:child").unwrap()).unwrap();
    let key = EffectKey {
        authority_instance_id: "afl/local-subrun@1".into(),
        effect_id: child,
    };
    let header = store.run(&key.effect_id).unwrap().unwrap();
    assert_eq!(
        store.effect(&key).unwrap().unwrap().1,
        EffectState::Reserved
    );
    let leaf = derive_child_run_id(&key.effect_id, &FrameKey::new("fk1:leaf").unwrap()).unwrap();
    let leaf_key = EffectKey {
        effect_id: leaf,
        ..key.clone()
    };
    if matches!(
        interruption,
        "subrun-clock-deadline" | "subrun-clock-regressed"
    ) {
        assert_eq!(
            store.effect(&leaf_key).unwrap().unwrap().1,
            EffectState::Reserved
        );
    }
    drop(store);

    let mut store = Store::open(path).unwrap();
    let successor = TestHost::new(dir.path(), &execution, recovery);
    let result = execute(&mut store, &successor);
    if let Some(status) = child_status {
        let RunOutcome::Succeeded(outputs) = result.unwrap() else {
            panic!("parent did not return");
        };
        assert_eq!(outputs, json!({"status": status}));
        if status == "succeeded" {
            let (_, EffectState::Completed(bytes)) = store.effect(&leaf_key).unwrap().unwrap()
            else {
                panic!("grandchild did not settle");
            };
            let completion: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(completion["outcome"]["status"], "succeeded");
        } else {
            assert!(store.effect(&leaf_key).unwrap().is_none());
        }
    } else {
        assert!(matches!(result, Err(ReduceError::Deadline)));
        if recovery == "subrun-cancel-on-return" {
            let (_, EffectState::Completed(bytes)) = store.effect(&leaf_key).unwrap().unwrap()
            else {
                panic!("grandchild did not settle");
            };
            let completion: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(completion["outcome"]["status"], "cancelled");
        }
    }
    let (request, state) = store.effect(&key).unwrap().unwrap();
    let EffectState::Completed(bytes) = &state else {
        panic!("expired parent left a pending child");
    };
    let completion: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(completion["outcome"]["child_run_id"], key.effect_id);
    assert_eq!(
        completion["outcome"]["status"],
        child_status.unwrap_or("cancelled")
    );
    let elapsed = if recovery == "subrun-clock-back" {
        0
    } else {
        12_000
    };
    assert!(completion["settled_at_ms"].as_i64().unwrap() >= NOW + elapsed);
    match (child_status, execute(&mut store, &successor)) {
        (Some(status), Ok(RunOutcome::Succeeded(outputs))) => assert_eq!(outputs["status"], status),
        (None, Err(ReduceError::Deadline)) => {}
        (_, result) => panic!("unexpected replay: {result:?}"),
    }
    assert_eq!(store.effect(&key).unwrap().unwrap(), (request, state));
    assert_eq!(store.run(&key.effect_id).unwrap().unwrap(), header);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn subrun_binds_its_run_id_and_forwards_union_inputs_on_start_and_recovery() {
    use afl_engine::{
        reducer::execution::builtin_subrun,
        subrun::{SUBRUN_OP_ID, derive_child_run_id},
    };

    for interrupt in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let child_dir = path.join("child");
        fs::create_dir(&child_dir).unwrap();
        pinned(
            &child_dir,
            Some(
                r#"afl 1
workflow subrun_child {
  inputs { id: Identifier = run.id, x: Optional<Int> | Bool }
  limits { max_active_wall: 10s, max_wall: 55s }
  outputs { x: in.x, id: in.id }
}
"#,
            ),
        );
        let child_pin = digest('a');
        let program = pinned(
            path,
            Some(&format!(
                r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  inputs {{ x: Optional<Int> | Bool }}
  limits {{ max_active_wall: 30s, max_wall: 2m, max_subrun_depth: 1 }}
  step leaf = call control.spawn_subrun@1(
    target: "subrun_child", pin_digest: "{child_pin}", inputs: {{ x: in.x }},
    child_max_active_wall: 10s, child_max_wall: 55s,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ status: leaf.status, summary: leaf.output_summary, child_id: leaf.child_run_id }}
}}
"#
            )),
        );
        let fixture = Fixture::new();
        fs::write(path.join("trust.toml"), fixture.trust_document()).unwrap();
        let mut execution = pin(SUBRUN_OP_ID, 0);
        execution
            .operations
            .insert(SUBRUN_OP_ID.into(), builtin_subrun(SUBRUN_OP_ID).unwrap());
        let mode = if interrupt {
            "subrun-interrupt"
        } else {
            "subrun-union"
        };
        let host = TestHost::new(path, &execution, mode);
        let mut context = run(host.trust(), false);
        context.workflow = "subrun_parent".into();
        let inputs = json!({"x": 7});
        let policy = json!({});
        let context = program
            .execution_context(context, &inputs, &policy, &execution)
            .unwrap();
        let db = path.join("store.sqlite");
        let mut store = Store::create(&db).unwrap();
        start(
            &mut store,
            &fixture,
            &context,
            &Admission {
                trust: host.trust(),
                revoked: &BTreeSet::new(),
                now_ms: NOW,
            },
        );
        let execute = |store: &mut Store, host: &TestHost<'_>| {
            program.execute(store, &context.run_id, &inputs, &policy, &execution, host)
        };
        let result = execute(&mut store, &host);
        let result = if interrupt {
            assert!(
                matches!(&result, Err(ReduceError::PinMismatch)),
                "{result:?}"
            );
            assert!(matches!(
                store.list_run_effects(&context.run_id).unwrap().as_slice(),
                [effect] if effect.state == EffectState::Reserved
            ));
            drop(store);
            let mut reopened = Store::open(db).unwrap();
            let successor = TestHost::new(path, &execution, "subrun-union");
            execute(&mut reopened, &successor)
        } else {
            result
        };
        let RunOutcome::Succeeded(outputs) = result.unwrap() else {
            panic!("parent did not return");
        };
        assert_eq!(outputs["status"], "succeeded");
        let child_id =
            derive_child_run_id(&context.run_id, &FrameKey::new("fk1:leaf").unwrap()).unwrap();
        assert_eq!(outputs["child_id"], child_id);
        let summary: Value = serde_json::from_str(outputs["summary"].as_str().unwrap()).unwrap();
        assert_eq!(
            summary,
            json!({"id": child_id.replacen(':', "_", 1), "x": {
                "type": {"kind": "optional", "value": {"kind": "scalar", "value": "Int"}},
                "value": {"some": 7}
            }})
        );
    }
}

impl Adapter for TestHost<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Value> {
        if call.operation == ISSUE_READ {
            assert!(matches!(
                self.mode,
                "subrun-dispatch-cancel" | "subrun-dispatch-cancel-timed"
            ));
            let mut dispatch = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.dir.join("issue-dispatch"))
                .unwrap();
            dispatch.write_all(effect.key.effect_id.as_bytes()).unwrap();
            dispatch.sync_all().unwrap();
            self.cancellation.store(true, Ordering::Release);
            return Err(ReduceError::Invalid("fixture dispatch response lost"));
        }
        if let Some(mode) = self.mode.strip_prefix("review-") {
            return review_response(call, mode);
        }
        if call.operation == LOCAL && self.mode == "malformed-after-reconcile" {
            let mut other = Store::open(self.dir.join("store.sqlite"))?;
            other.record_reconciliation(effect, &EffectState::Completed(b"{}".to_vec()))?;
            return Ok(json!(false));
        }
        if call.operation == LOCAL {
            assert_eq!(self.mode, "pending");
            assert_eq!(call.frame.as_str(), "fk1:approve/$hook/notify_owners/print");
            assert_eq!(call.arguments["message"], format!("Ready: {SHA}"));
            assert_eq!(
                call.arguments["recipient"],
                json!([CI, MAINTAINER, REQUESTER])
            );
            let mut receipt = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.dir.join("notification"))
                .unwrap();
            writeln!(receipt, "{}", effect.idempotency_key).unwrap();
            return Ok(json!({}));
        }
        if call.operation == PROVIDER {
            assert_eq!(call.provider, Some("local"));
            assert_eq!(call.pin.ceiling.tokens, 2);
            assert_eq!(call.arguments["context"]["include"], json!(["hello"]));
            assert_eq!(call.arguments["context"]["max_tokens"], 2);
            assert_eq!(call.frame.as_str(), "fk1:first");
            fs::write(
                self.dir.join("provider_call"),
                effect.idempotency_key.as_bytes(),
            )
            .unwrap();
            return Ok(json!({"blockers": 0, "summary": "fixture"}));
        }
        assert_eq!(call.operation, REMOTE);
        assert_eq!(call.frame.as_str(), "fk1:tag");
        assert_eq!(call.arguments, &json!({"repo": REPO, "sha": SHA}));
        assert_eq!(effect.key.authority_instance_id, "fixture-authority");
        let mut calls = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.dir.join("calls"))
            .unwrap();
        writeln!(calls, "{}", effect.idempotency_key).unwrap();
        calls.sync_all().unwrap();
        if self.mode == "unknown" {
            self.pause("dispatched");
        }
        let mut committed = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.dir.join("commit"))
            .unwrap();
        let result = json!({"commit_sha": SHA});
        serde_json::to_writer(
            &mut committed,
            &json!({"identity": effect.idempotency_key, "result": result}),
        )
        .unwrap();
        committed.sync_all().unwrap();
        if self.mode == "after" {
            self.pause("committed");
        }
        Ok(result)
    }

    fn reconcile(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Observation> {
        if call.operation == ISSUE_READ {
            assert_eq!(
                fs::read_to_string(self.dir.join("issue-dispatch")).unwrap(),
                effect.key.effect_id
            );
            return match self.mode {
                "subrun-reconcile-unknown" => {
                    self.cancellation.store(true, Ordering::Release);
                    Ok(Observation::Unknown)
                }
                "subrun-reconcile-store-error" => {
                    self.cancellation.store(true, Ordering::Release);
                    Err(afl_engine::storage::Error::Invalid("fixture reconciliation").into())
                }
                "subrun-reconcile-complete" => Ok(Observation::Completed(json!({
                    "author": REQUESTER,
                    "editors": [],
                    "title": "Recovered issue",
                    "requirements_ref": format!("artifact:{}@text/markdown:1", digest('a')),
                }))),
                mode => panic!("unexpected issue reconciliation mode {mode}"),
            };
        }
        let bytes = match fs::read(self.dir.join("commit")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Observation::Unknown);
            }
            Err(err) => panic!("{err}"),
        };
        let record: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(record["identity"], effect.idempotency_key);
        Ok(Observation::Completed(record["result"].clone()))
    }
}

fn execute(
    program: &Program,
    store: &mut Store,
    host: &TestHost<'_>,
    operation: &str,
) -> Result<RunOutcome> {
    let (inputs, policy) = bindings(operation);
    program.execute(store, "run_reference", &inputs, &policy, host.pin, host)
}

fn attested_source<'a>(
    run: &'a RunContext,
    inputs: &'a Value,
    policy: &'a Value,
    host: &'a TestHost<'_>,
) -> SourceExecution<'a> {
    SourceExecution {
        binding: AdmittedExecution {
            run,
            inputs,
            policy,
            env: &Value::Null,
            execution: host.pin,
        },
        owners: host.trust.owners(),
        inputs_bytes: None,
    }
}

fn child(dir: &Path, mode: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::crash_worker")
                .strip_prefix("afl_engine::")
                .unwrap(),
            "--nocapture",
        ])
        .env("AFL_EXEC_FIXTURE", dir)
        .env("AFL_EXEC_MODE", mode)
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn crash_worker() {
    let Some(dir) = std::env::var_os("AFL_EXEC_FIXTURE") else {
        return;
    };
    let dir = Path::new(&dir);
    let mode = std::env::var("AFL_EXEC_MODE").unwrap();
    let pin = pin(REMOTE, 2);
    let host = TestHost::new(dir, &pin, &mode);
    let program = pinned(dir, None);
    let mut store = Store::open(dir.join("store.sqlite")).unwrap();
    let result = execute(&program, &mut store, &host, REMOTE);
    match (mode.as_str(), result) {
        ("observe", Err(ReduceError::UnknownOutcome(frame))) => assert_eq!(frame, "fk1:tag"),
        ("resume" | "late", Ok(RunOutcome::Succeeded(output))) => {
            assert_eq!(output, json!({"commit_sha": SHA}))
        }
        ("resume", Err(ReduceError::UnknownOutcome(frame))) => assert_eq!(frame, "fk1:tag"),
        (_, result) => panic!("{mode}: {result:?}"),
    }
}

fn kill_at(dir: &Path, mode: &str, marker: &str) {
    let mut worker = child(dir, mode);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !dir.join(marker).exists() {
        let status = worker.try_wait().unwrap();
        assert!(
            status.is_none(),
            "worker exited before {marker}: {status:?}"
        );
        if Instant::now() >= deadline {
            worker.kill().unwrap();
            worker.wait().unwrap();
            panic!("worker did not reach {marker}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    worker.kill().unwrap();
    assert_eq!(worker.wait().unwrap().signal(), Some(nix::libc::SIGKILL));
}

fn assert_remote(dir: &Path, calls: usize, committed: bool) {
    let actual = fs::read_to_string(dir.join("calls")).map_or(0, |s| s.lines().count());
    assert_eq!(actual, calls);
    assert_eq!(dir.join("commit").is_file(), committed);
}

fn tag_cutover(store: &Store) -> CutoverRequest {
    let source_run_id = "run_reference";
    CutoverRequest {
        migration_id: "tag-migration".into(),
        source_run_id: source_run_id.into(),
        target_run_id: "tag-target".into(),
        old_pin_digest: store.run(source_run_id).unwrap().unwrap().pin_digest,
        new_pin_digest: digest('b'),
        from_step: "tag".into(),
        fence_owner_id: "initial-owner".into(),
    }
}

#[test]
fn cutover_restores_and_reconciles_the_original_pinned_remote_adapter() {
    for already_completed in [true, false] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let pin = pin(REMOTE, 2);
        let (program, store) = setup(path, REMOTE_SOURCE, REMOTE, &pin);
        drop(store);
        if already_completed {
            kill_at(path, "after", "committed");
        } else {
            kill_at(path, "unknown", "dispatched");
        }
        let mut store = Store::open(path.join("store.sqlite")).unwrap();
        let mut request = tag_cutover(&store);
        let host = TestHost::new(path, &pin, "resume");
        let run = approval::read_run(&store, &request.source_run_id, host.trust()).unwrap();
        let (inputs, policy) = bindings(REMOTE);
        let source = attested_source(&run, &inputs, &policy, &host);
        let effect = store.list_run_effects(&run.run_id).unwrap().pop().unwrap();
        let value = json!({"commit_sha": SHA});
        if already_completed {
            store
                .record_reconciliation(
                    &effect.request,
                    &EffectState::Completed(serde_json::to_vec(&value).unwrap()),
                )
                .unwrap();
            // The durable result alone must be enough to recover this frame.
            fs::remove_file(path.join("commit")).unwrap();
        }
        assert!(
            store
                .checkpoint(&run.run_id, &effect.request.frame)
                .unwrap()
                .is_none()
        );
        let target = program
            .execution_context(
                RunContext {
                    run_id: request.target_run_id.clone(),
                    ..run.clone()
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        request.new_pin_digest.clone_from(&target.pin_digest);
        let old_pin_bytes = program
            .execution_pin_bytes(&run, &inputs, &policy, &pin)
            .unwrap();
        let new_pin_bytes = program
            .execution_pin_bytes(&target, &inputs, &policy, &pin)
            .unwrap();
        let (header, nonce, proof) =
            approval::prepare_migrated_local_actor(target, host.trust(), &BTreeSet::new(), NOW)
                .unwrap();
        let revoked = BTreeSet::new();
        let admission = afl_engine::migration::TargetRunAdmission {
            run_id: request.target_run_id.clone(),
            header,
            challenge: Some((nonce, proof)),
            authority: Some(Admission {
                trust: host.trust(),
                revoked: &revoked,
                now_ms: NOW,
            }),
        };
        let input = VerificationInput {
            source_run_id: &run.run_id,
            old_pin_digest: &run.pin_digest,
            new_pin_digest: &request.new_pin_digest,
            old_ir: program.ir(),
            new_ir: program.ir(),
            old_pin_bytes: &old_pin_bytes,
            new_pin_bytes: &new_pin_bytes,
            from_step: &request.from_step,
            source_execution: Some(source),
            active_fence: None,
        };
        let pending = begin_cutover(&mut store, &request, &input, &admission, NOW).unwrap();
        let mut current = enter_reconciling(
            &mut store,
            &pending.migration_id,
            &pending.fence_owner_id,
            pending.fence_epoch,
            NOW,
        )
        .unwrap();

        for epoch in 1..=4 {
            if !already_completed && epoch == 3 {
                fs::write(
                    path.join("commit"),
                    serde_json::to_vec(&json!({
                        "identity": effect.request.idempotency_key,
                        "result": value,
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
            let stale = current;
            let RecoveryAction::ResumeReconciling(recovered) =
                recover_migration(&mut store, &stale.migration_id, "recovery", NOW + epoch)
                    .unwrap()
            else {
                panic!("expected active reconciliation");
            };
            let reconcile = |store: &mut Store, migration| {
                afl_engine::reducer::reconcile_cutover_effects(
                    program.ir(),
                    store,
                    migration,
                    &source,
                    &old_pin_bytes,
                    &host,
                )
            };
            assert!(matches!(
                reconcile(&mut store, &stale),
                Err(MigrationError::FenceMismatch { .. })
            ));
            current = recovered;
            reconcile(&mut store, &current).unwrap();
            let saved = store.list_run_effects(&run.run_id).unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].request, effect.request);
            assert_eq!(saved[0].cost_microusd, effect.cost_microusd);
            let checkpoint = store
                .checkpoint(&run.run_id, &effect.request.frame)
                .unwrap();
            if already_completed || epoch >= 3 {
                assert_eq!(
                    saved[0].state,
                    EffectState::Completed(serde_json::to_vec(&value).unwrap())
                );
                assert!(checkpoint.is_some());
            } else {
                assert_eq!(saved[0].state, EffectState::Ambiguous);
                assert!(checkpoint.is_none());
            }
            assert_remote(path, 1, !already_completed && epoch >= 3);
        }
        assert_eq!(
            host.checks.load(Ordering::Relaxed),
            if already_completed { 0 } else { 3 }
        );
    }
}

#[test]
fn cutover_retains_claimed_effects_after_prefix_or_pin_verification_errors() {
    for mismatched_pin in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let pin = pin(REMOTE, 2);
        let (program, store) = setup(path, REMOTE_SOURCE, REMOTE, &pin);
        drop(store);
        kill_at(path, "unknown", "dispatched");
        let mut store = Store::open(path.join("store.sqlite")).unwrap();
        let mut request = tag_cutover(&store);
        let before = store.list_run_effects(&request.source_run_id).unwrap();
        assert_eq!(before[0].state, EffectState::Reserved);
        let changed = pinned(
            path,
            Some(&REMOTE_SOURCE.replace("Tag declined", "Source changed")),
        );
        let host = TestHost::new(path, &pin, "resume");
        let trust = host.trust();
        let revoked = BTreeSet::new();
        let source = approval::read_run(&store, &request.source_run_id, trust).unwrap();
        let (inputs, policy) = bindings(REMOTE);
        let target = changed
            .execution_context(
                RunContext {
                    run_id: request.target_run_id.clone(),
                    ..source.clone()
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        request.new_pin_digest.clone_from(&target.pin_digest);
        let old_pin_bytes = program
            .execution_pin_bytes(&source, &inputs, &policy, &pin)
            .unwrap();
        let new_pin_bytes = changed
            .execution_pin_bytes(&target, &inputs, &policy, &pin)
            .unwrap();
        let (header, nonce, proof) =
            approval::prepare_migrated_local_actor(target, trust, &revoked, NOW).unwrap();
        let input = VerificationInput {
            source_run_id: &request.source_run_id,
            old_pin_digest: &request.old_pin_digest,
            new_pin_digest: &request.new_pin_digest,
            old_ir: program.ir(),
            old_pin_bytes: &old_pin_bytes,
            source_execution: None,
            new_ir: if mismatched_pin {
                program.ir()
            } else {
                changed.ir()
            },
            new_pin_bytes: &new_pin_bytes,
            from_step: &request.from_step,
            active_fence: None,
        };
        let error = execute_cutover(
            &mut store,
            &request,
            &input,
            afl_engine::migration::TargetRunAdmission {
                run_id: request.target_run_id.clone(),
                header,
                challenge: Some((nonce, proof)),
                authority: Some(Admission {
                    trust,
                    revoked: &revoked,
                    now_ms: NOW,
                }),
            },
            NOW,
        )
        .unwrap_err();
        if mismatched_pin {
            assert!(
                matches!(error, MigrationError::PinIncompatible(_)),
                "{error}"
            );
            assert!(store.migration(&request.migration_id).unwrap().is_none());
            assert_eq!(
                store.list_run_effects(&request.source_run_id).unwrap(),
                before
            );
            assert_eq!(
                store.run_fence_status(&request.source_run_id).unwrap(),
                afl_engine::storage::RunFenceStatus::Unfenced
            );
            continue;
        }
        assert!(
            matches!(error, MigrationError::PrefixDivergence { .. }),
            "{error}"
        );
        let initial = store
            .active_migration_for_source(&request.source_run_id)
            .unwrap()
            .unwrap();
        for epoch in 1..=2 {
            let RecoveryAction::ResumeReconciling(current) =
                recover_migration(&mut store, &initial.migration_id, "next-owner", NOW + epoch)
                    .unwrap()
            else {
                panic!("expected active reconciliation");
            };
            assert_eq!(current.state, CutoverState::Reconciling);
            assert_eq!(current.fence_epoch, initial.fence_epoch + epoch as u64);
            assert!(matches!(
                abort_cutover(
                    &mut store,
                    &initial.migration_id,
                    &initial.fence_owner_id,
                    initial.fence_epoch,
                    "stale owner",
                    NOW
                ),
                Err(MigrationError::Store(StoreError::Conflict(
                    "migration fence ownership"
                )))
            ));
            assert!(matches!(
                abort_cutover(
                    &mut store,
                    &current.migration_id,
                    &current.fence_owner_id,
                    current.fence_epoch,
                    "incompatible target",
                    NOW
                ),
                Err(MigrationError::Store(StoreError::UnresolvedMigrationEffect))
            ));
            assert_eq!(
                store.list_run_effects(&request.source_run_id).unwrap(),
                before
            );
            assert!(store.run(&request.target_run_id).unwrap().is_none());
            assert_remote(path, 1, false);
        }
    }
}

#[test]
fn fresh_processes_resume_after_reservation_and_reconcile_after_commit() {
    let dir = tempdir().unwrap();
    let pin = pin(REMOTE, 2);
    let path = dir.path();
    let (_, store) = setup(path, REMOTE_SOURCE, REMOTE, &pin);
    drop(store);

    kill_at(path, "before", "reserved");
    assert_remote(path, 0, false);
    let store = Store::open(path.join("store.sqlite")).unwrap();
    let key = store
        .current_decision_key(
            "run_reference",
            &FrameKey::new("fk1:approve").unwrap(),
            "approve",
        )
        .unwrap()
        .unwrap();
    let (prepared, disposition) = approval::inspect(&store, &key).unwrap();
    let DecisionStatus::Consumed { effect, .. } = &disposition else {
        panic!("reservation did not consume the signed decision");
    };
    let receipt = approval::inspect_receipt(&store, &key).unwrap().unwrap();
    let (request, state) = store.effect(effect).unwrap().unwrap();
    assert_eq!(state, EffectState::Reserved);
    assert_eq!(
        receipt.canonical_preimage_jcs.as_bytes(),
        prepared.signing_bytes("ok").unwrap()
    );
    drop(store);

    kill_at(path, "after", "committed");
    assert_remote(path, 1, true);
    let mut first = child(path, "late");
    let mut second = child(path, "late");
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    assert_remote(path, 1, true);
    let store = Store::open(path.join("store.sqlite")).unwrap();
    assert_eq!(approval::inspect(&store, &key).unwrap().1, disposition);
    assert_eq!(
        approval::inspect_receipt(&store, &key)
            .unwrap()
            .unwrap()
            .canonical_preimage_jcs,
        receipt.canonical_preimage_jcs
    );
    assert_eq!(store.effect(effect).unwrap().unwrap().0, request);
    assert!(
        store
            .checkpoint("run_reference", &FrameKey::new("fk1:tag").unwrap())
            .unwrap()
            .is_some()
    );
}

#[test]
fn concurrent_resume_sends_one_call_and_keeps_unresolved_outcomes_explicit() {
    let dir = tempdir().unwrap();
    let pin = pin(REMOTE, 2);
    let path = dir.path();
    let (program, store) = setup(path, REMOTE_SOURCE, REMOTE, &pin);
    drop(store);

    let mut first = child(path, "resume");
    let mut second = child(path, "resume");
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    assert_remote(path, 1, true);

    let dir = tempdir().unwrap();
    let path = dir.path();
    let (_, store) = setup(path, REMOTE_SOURCE, REMOTE, &pin);
    drop(store);
    kill_at(path, "unknown", "dispatched");
    assert!(child(path, "observe").wait().unwrap().success());
    assert_remote(path, 1, false);
    let store = Store::open(path.join("store.sqlite")).unwrap();
    let key = store
        .current_decision_key(
            "run_reference",
            &FrameKey::new("fk1:approve").unwrap(),
            "approve",
        )
        .unwrap()
        .unwrap();
    let DecisionStatus::Consumed { effect, .. } = approval::inspect(&store, &key).unwrap().1 else {
        panic!("the reservation must retain its approval use");
    };
    assert_eq!(
        store.effect(&effect).unwrap().unwrap().1,
        EffectState::Ambiguous
    );
    assert!(
        store
            .checkpoint("run_reference", &FrameKey::new("fk1:tag").unwrap())
            .unwrap()
            .is_none()
    );
    drop(program);
}

#[test]
fn pin_budget_deadline_and_signed_denial_refuse_before_dispatch() {
    let dir = tempdir().unwrap();
    let path = dir.path();
    let allowed = pin(REMOTE, 2);
    let (program, mut store) = setup(path, REMOTE_SOURCE, REMOTE, &allowed);
    let changed_source = pinned(
        path,
        Some(&REMOTE_SOURCE.replace("Tag declined", "Changed source")),
    );
    let host = TestHost::new(path, &allowed, "resume");
    assert!(matches!(
        execute(&changed_source, &mut store, &host, REMOTE),
        Err(ReduceError::PinMismatch)
    ));
    let limited = pin(REMOTE, 1);
    let host = TestHost::new(path, &limited, "resume");
    assert!(matches!(
        execute(&program, &mut store, &host, REMOTE),
        Err(ReduceError::PinMismatch)
    ));
    let host = TestHost::new(path, &allowed, "elapsed");
    assert!(matches!(
        execute(&program, &mut store, &host, REMOTE),
        Err(ReduceError::Deadline)
    ));
    assert_remote(path, 0, false);

    // Neither a same-boot rollback nor a reboot at the original UTC can
    // erase the elapsed time, even with signed approval and dispatch budget.
    drop(store);
    for mode in ["pending", "rebooted"] {
        let mut store = Store::open(path.join("store.sqlite")).unwrap();
        let host = TestHost::new(path, &allowed, mode);
        let result = execute(&program, &mut store, &host, REMOTE);
        assert!(
            matches!(result, Err(ReduceError::Deadline)),
            "{mode}: {result:?}"
        );
        assert!(
            store
                .current_decision_key(
                    "run_reference",
                    &FrameKey::new("fk1:approve").unwrap(),
                    "approve",
                )
                .unwrap()
                .is_none()
        );
        assert_remote(path, 0, false);
    }

    {
        // The expired run persists its clock observation before refusing execution.
        let deadline_dir = tempdir().unwrap();
        let deadline_path = deadline_dir.path();
        let (deadline_program, mut deadline_store) =
            setup(deadline_path, REMOTE_SOURCE, REMOTE, &limited);
        let host = TestHost::new(deadline_path, &limited, "elapsed");
        assert!(matches!(
            execute(&deadline_program, &mut deadline_store, &host, REMOTE),
            Err(ReduceError::Deadline)
        ));
        assert_remote(deadline_path, 0, false);
    }

    // Exercise decision and budget admission on a new, unexpired run.
    let dir = tempdir().unwrap();
    let path = dir.path();
    let (program, mut store) = setup(path, REMOTE_SOURCE, REMOTE, &limited);
    let host = TestHost::new(path, &limited, "pending");
    let pending = execute(&program, &mut store, &host, REMOTE).unwrap();
    assert!(matches!(pending, RunOutcome::Waiting(_)), "{pending:?}");
    let host = TestHost::new(path, &limited, "resume");
    assert!(matches!(
        execute(&program, &mut store, &host, REMOTE),
        Err(ReduceError::Store(afl_engine::storage::Error::Budget))
    ));
    let key = store
        .current_decision_key(
            "run_reference",
            &FrameKey::new("fk1:approve").unwrap(),
            "approve",
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        approval::inspect(&store, &key).unwrap().1,
        DecisionStatus::Pending
    );
    let host = TestHost::new(path, &limited, "revoked");
    assert!(matches!(
        execute(&program, &mut store, &host, REMOTE),
        Err(ReduceError::Approval(approval::Error::Excluded))
    ));
    assert_remote(path, 0, false);

    let dir = tempdir().unwrap();
    let path = dir.path();
    let (program, mut store) = setup(path, REMOTE_SOURCE, REMOTE, &limited);
    let host = TestHost::new(path, &limited, "deny");
    assert_eq!(
        execute(&program, &mut store, &host, REMOTE).unwrap(),
        RunOutcome::Cancelled("Tag declined".into())
    );
    let key = store
        .current_decision_key(
            "run_reference",
            &FrameKey::new("fk1:approve").unwrap(),
            "approve",
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        approval::inspect(&store, &key).unwrap().1,
        DecisionStatus::Denied
    );
    assert!(approval::inspect_receipt(&store, &key).unwrap().is_some());
    assert_remote(path, 0, false);
}

fn decision_hook_source() -> String {
    REMOTE_SOURCE
        .replace("afl 1", "afl 1\nimport \"@std/notify@1\" as notify")
        .replace(
            "  step approve",
            r#"  let message = "Ready: " + in.target_sha
  hook notify_owners on_decision_requested(target: approve) for tag_release {
    step print = call notify.send@1(recipient: policy.maintainers, message: message, timeout: 1m)
  }
  step approve"#,
        )
}

#[test]
fn decision_requested_hook_precedes_bound_pending_decision() {
    let dir = tempdir().unwrap();
    let path = dir.path();
    let mut policy = pin(REMOTE, 4);
    policy.operations.extend(pin(LOCAL, 2).operations);
    let source = decision_hook_source();
    let (program, mut store) = setup(path, &source, REMOTE, &policy);
    let host = TestHost::new(path, &policy, "pending");
    let first = execute(&program, &mut store, &host, REMOTE).unwrap();
    let RunOutcome::Waiting(key) = &first else {
        panic!("expected a pending decision, got {first:?}");
    };
    assert_eq!(
        approval::inspect(&store, key).unwrap().1,
        DecisionStatus::Pending
    );
    assert!(approval::inspect_receipt(&store, key).unwrap().is_none());
    let notification = fs::read_to_string(path.join("notification")).unwrap();
    assert!(!notification.trim().is_empty());
    assert_eq!(execute(&program, &mut store, &host, REMOTE).unwrap(), first);
    assert_remote(path, 0, false);
    assert_eq!(
        fs::read_to_string(path.join("notification")).unwrap(),
        notification
    );
}

#[test]
fn inline_approval_precedes_the_call_start_hook() {
    let approve_start = "  step approve = decide(";
    let approve_end = "  step tag = call ";
    let (before, rest) = REMOTE_SOURCE.split_once(approve_start).unwrap();
    let (_, tag) = rest.split_once(approve_end).unwrap();
    let source = format!(
        "{before}  hook started on_step_start(target: tag) for tag_release {{\n    let marker = true\n  }}\n  \
         hook asked on_step_start() for tag_release {{\n    let marker = true\n  }}\n\
         {approve_end}{tag}"
    )
    .replace(
        "endorse_with: approve, timeout: 1m)",
        "timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)",
    );
    let started = FrameKey::new("fk1:tag/$on_step_start/$hook/started/marker").unwrap();
    let asked = FrameKey::new("fk1:tag/approval/$on_step_start/$hook/asked/marker").unwrap();
    let policy = pin(REMOTE, 2);
    for mode in ["approve", "deny"] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let (program, mut store) = setup(path, &source, REMOTE, &policy);
        let waiting = TestHost::new(path, &policy, "pending");
        for _ in 0..2 {
            let outcome = execute(&program, &mut store, &waiting, REMOTE).unwrap();
            assert!(matches!(outcome, RunOutcome::Waiting(_)), "{outcome:?}");
            assert!(store.checkpoint("run_reference", &asked).unwrap().is_some());
            assert!(
                store
                    .checkpoint("run_reference", &started)
                    .unwrap()
                    .is_none()
            );
        }
        let host = TestHost::new(path, &policy, mode);
        // The second execution replays the recorded call and must agree.
        for _ in 0..2 {
            let outcome = execute(&program, &mut store, &host, REMOTE).unwrap();
            let approved = mode == "approve";
            assert_eq!(
                matches!(outcome, RunOutcome::Succeeded(_)),
                approved,
                "{outcome:?}"
            );
            assert_eq!(
                matches!(outcome, RunOutcome::Cancelled(_)),
                !approved,
                "{outcome:?}"
            );
            assert_eq!(
                store
                    .checkpoint("run_reference", &started)
                    .unwrap()
                    .is_some(),
                approved
            );
            assert_remote(path, usize::from(approved), approved);
        }
    }
}

#[test]
fn cutover_replays_completed_decision_hook_through_engine() {
    for lose_frame in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let store_path = path.join("store.sqlite");
        let mut pin = pin(REMOTE, 4);
        pin.operations.extend(self::pin(LOCAL, 2).operations);
        let (program, mut store) = setup(path, &decision_hook_source(), REMOTE, &pin);
        let waiting = TestHost::new(path, &pin, "pending");
        assert!(matches!(
            execute(&program, &mut store, &waiting, REMOTE).unwrap(),
            RunOutcome::Waiting(_)
        ));
        let host = TestHost::new(path, &pin, "resume");
        let original = execute(&program, &mut store, &host, REMOTE).unwrap();
        assert_eq!(original, RunOutcome::Succeeded(json!({"commit_sha": SHA})));
        let source = approval::read_run(&store, "run_reference", &host.trust).unwrap();
        let effects = store.list_run_effects(&source.run_id).unwrap();
        let notification = fs::read(path.join("notification")).unwrap();
        let frame = FrameKey::new("fk1:approve/$hook/notify_owners/print").unwrap();
        let saved = store.checkpoint(&source.run_id, &frame).unwrap().unwrap();
        drop(store);
        if lose_frame {
            assert_eq!(
                rusqlite::Connection::open(&store_path)
                    .unwrap()
                    .execute(
                        "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                        [&source.run_id, frame.as_str()],
                    )
                    .unwrap(),
                1
            );
        }

        let mut store = Store::open(&store_path).unwrap();
        let from_step = afl_engine::migration::infer_restart_step(
            &store,
            &source.run_id,
            program.ir(),
            program.ir(),
        )
        .unwrap();
        assert_eq!(from_step, "$outputs");
        let (inputs, policy) = bindings(REMOTE);
        let target = program
            .execution_context(
                RunContext {
                    run_id: "target".into(),
                    ..source.clone()
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let (header, nonce, proof) = approval::prepare_migrated_local_actor(
            target.clone(),
            &host.trust,
            &BTreeSet::new(),
            NOW,
        )
        .unwrap();
        let request = CutoverRequest {
            migration_id: "hook-cutover".into(),
            source_run_id: source.run_id.clone(),
            target_run_id: target.run_id.clone(),
            old_pin_digest: source.pin_digest.clone(),
            new_pin_digest: target.pin_digest.clone(),
            from_step: from_step.clone(),
            fence_owner_id: "original".into(),
        };
        let old_pin_bytes = program
            .execution_pin_bytes(&source, &inputs, &policy, &pin)
            .unwrap();
        let new_pin_bytes = program
            .execution_pin_bytes(&target, &inputs, &policy, &pin)
            .unwrap();
        let input = VerificationInput {
            source_run_id: &source.run_id,
            old_pin_digest: &source.pin_digest,
            new_pin_digest: &target.pin_digest,
            old_ir: program.ir(),
            old_pin_bytes: &old_pin_bytes,
            new_ir: program.ir(),
            new_pin_bytes: &new_pin_bytes,
            source_execution: Some(attested_source(&source, &inputs, &policy, &host)),
            from_step: &from_step,
            active_fence: None,
        };
        let empty_revocations = BTreeSet::new();
        let authority = || Admission {
            trust: &host.trust,
            revoked: &empty_revocations,
            now_ms: NOW,
        };
        let (foreign_header, foreign_nonce, foreign_proof) =
            approval::prepare_migrated_local_actor(
                RunContext {
                    run_id: "other_run".into(),
                    ..target.clone()
                },
                &host.trust,
                &empty_revocations,
                NOW,
            )
            .unwrap();
        let (wrong_inputs, inputs_nonce, inputs_proof) = approval::prepare_migrated_local_actor(
            RunContext {
                inputs_digest: digest('f'),
                ..target.clone()
            },
            &host.trust,
            &empty_revocations,
            NOW,
        )
        .unwrap();
        let (wrong_requester, req_nonce, req_proof) = approval::prepare_migrated_local_actor(
            RunContext {
                on_behalf_of: CI.into(),
                ..target.clone()
            },
            &host.trust,
            &empty_revocations,
            NOW,
        )
        .unwrap();
        let (wrong_starter, starter_nonce, starter_proof) = approval::prepare_migrated_local_actor(
            RunContext {
                started_by: CI.into(),
                ..target.clone()
            },
            &host.trust,
            &empty_revocations,
            NOW,
        )
        .unwrap();
        for (bad_header, challenge) in [
            (header.clone(), None),
            (
                header.clone(),
                Some((foreign_nonce.clone(), foreign_proof.clone())),
            ),
            (foreign_header, Some((foreign_nonce, foreign_proof))),
            (wrong_inputs, Some((inputs_nonce, inputs_proof))),
            (wrong_requester, Some((req_nonce, req_proof))),
            (wrong_starter, Some((starter_nonce, starter_proof))),
        ] {
            let refused = execute_cutover(
                &mut store,
                &request,
                &input,
                afl_engine::migration::TargetRunAdmission {
                    run_id: target.run_id.clone(),
                    header: bad_header,
                    challenge,
                    authority: Some(authority()),
                },
                NOW,
            );
            assert!(
                matches!(refused, Err(MigrationError::InvalidTargetAdmission(_))),
                "{refused:?}"
            );
            assert!(store.migration(&request.migration_id).unwrap().is_none());
            assert!(store.run(&request.target_run_id).unwrap().is_none());
            assert_eq!(
                store.run_fence_status(&source.run_id).unwrap(),
                afl_engine::storage::RunFenceStatus::Unfenced
            );
        }
        let result = execute_cutover(
            &mut store,
            &request,
            &input,
            afl_engine::migration::TargetRunAdmission {
                run_id: target.run_id.clone(),
                header,
                challenge: Some((nonce, proof)),
                authority: Some(Admission {
                    trust: &host.trust,
                    revoked: &BTreeSet::new(),
                    now_ms: NOW,
                }),
            },
            NOW,
        )
        .unwrap();
        assert_eq!(result.record.state, CutoverState::Committed);
        drop(store);

        for _ in 0..2 {
            let mut store = Store::open(&store_path).unwrap();
            assert_eq!(store.run_admitted_at_ms(&target.run_id).unwrap(), Some(NOW));
            assert_eq!(
                recover_migration(&mut store, &request.migration_id, "reopened", NOW).unwrap(),
                RecoveryAction::AlreadyCommitted(result.record.clone()),
            );
            assert_eq!(
                store.checkpoint(&target.run_id, &frame).unwrap(),
                Some(saved.clone())
            );
            assert_eq!(
                program
                    .execute(&mut store, &target.run_id, &inputs, &policy, &pin, &host)
                    .unwrap(),
                original
            );
            assert_eq!(store.list_run_effects(&source.run_id).unwrap(), effects);
            assert!(store.list_run_effects(&target.run_id).unwrap().is_empty());
            assert_eq!(fs::read(path.join("notification")).unwrap(), notification);
            assert_remote(path, 1, true);
        }
    }
}

#[test]
fn malformed_obligation_result_uses_the_reconciled_completion() {
    const SOURCE: &str = r#"afl 1
import "@std/notify@1" as notify
workflow local_call {
  limits { max_active_wall: 2m, max_wall: 2m }
  obligation finish(on: always) {
    step print = call notify.send@1(
      recipient: policy.maintainers, message: "fixture", timeout: 1m
    )
  }
  outputs { ran: true }
}
"#;
    let dir = tempdir().unwrap();
    let pin = pin(LOCAL, 2);
    let (program, mut store) = setup(dir.path(), SOURCE, LOCAL, &pin);
    let host = TestHost::new(dir.path(), &pin, "malformed-after-reconcile");
    assert_eq!(
        execute(&program, &mut store, &host, LOCAL).unwrap(),
        RunOutcome::Succeeded(json!({"ran": true}))
    );
    let finish = FrameKey::new("fk1:finish").unwrap();
    assert_eq!(
        store.obligation_settled("run_reference", &finish).unwrap(),
        Some(true)
    );
}

#[test]
fn actual_local_connector_advances_compiled_call_if_confinement_is_available() {
    let dir = tempdir().unwrap();
    let path = dir.path();
    let pin = pin(LOCAL, 2);
    let (program, mut store) = setup(path, LOCAL_SOURCE, LOCAL, &pin);
    let worker = path.join("worker");
    let workspace = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    assert!(
        Command::new("cc")
            .arg(workspace.join("crates/afl-engine/tests/approval/connector.c"))
            .arg("-o")
            .arg(&worker)
            .status()
            .unwrap()
            .success()
    );
    let arguments = json!({
        "type": "object", "additionalProperties": false,
        "required": ["recipient", "message"],
        "properties": {"recipient": {"type": "array"}, "message": {"const": "fixture"}}
    });
    let schema_id = schema_digest(&json!({})).unwrap();
    let mut host = TestHost::new(path, &pin, "local");
    host.connector = Some(
        Connector::new(
            worker,
            protocol::Protocol::rc1(schema_id.clone(), schema_id).unwrap(),
            [Operation::new(
                protocol::ToolDescriptor {
                    name: LOCAL.into(),
                    args_schema_digest: schema_digest(&arguments).unwrap(),
                    args_schema: arguments.as_object().unwrap().clone(),
                    effect_class: protocol::EffectClass::Pure,
                    max_result_bytes: 2,
                },
                &json!({"type": "object", "additionalProperties": false}),
            )
            .unwrap()],
        )
        .unwrap(),
    );
    let outcome = execute(&program, &mut store, &host, LOCAL);
    let frame = FrameKey::new("fk1:print").unwrap();
    if matches!(
        &outcome,
        Err(ReduceError::UncertainDispatch { source, .. })
            if matches!(source.as_ref(), ReduceError::Connector(af_connector::Error::ConfinementUnavailable))
    ) {
        #[cfg(target_os = "macos")]
        {
            let probe = Command::new("/usr/bin/sandbox-exec")
                .args([
                    "-p",
                    r#"(version 1)(deny default)(allow process-exec (literal "/usr/bin/true"))"#,
                    "/usr/bin/true",
                ])
                .output()
                .unwrap();
            assert!(
                std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
                    && !probe.status.success()
                    && String::from_utf8_lossy(&probe.stderr)
                        .contains("sandbox_apply: Operation not permitted"),
                "required confined connector launch failed: {outcome:?}; probe: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
        }
        eprintln!("The host refused process confinement. The call stayed uncheckpointed.");
        assert!(store.checkpoint("run_reference", &frame).unwrap().is_none());
    } else {
        assert_eq!(
            outcome.unwrap(),
            RunOutcome::Succeeded(json!({"ran": true}))
        );
        assert!(store.checkpoint("run_reference", &frame).unwrap().is_some());
    }
}

#[test]
fn compiled_provider_uses_pinned_ceiling_and_reserves_across_frames() {
    let dir = tempdir().unwrap();
    let path = dir.path();
    let mut pin = pin(PROVIDER, 3);
    let mut provider = pin.operations.remove(PROVIDER).unwrap();
    provider.kind = DispatchKind::Provider;
    pin.providers.insert("local".into(), provider);

    let (program, mut store) = setup(path, PROVIDER_SOURCE, PROVIDER, &pin);
    let host = TestHost::new(path, &pin, "provider");
    assert!(matches!(
        execute(&program, &mut store, &host, PROVIDER),
        Err(ReduceError::Store(afl_engine::storage::Error::Budget))
    ));
    assert!(path.join("provider_call").is_file());
    for (frame, completed) in [("fk1:first", true), ("fk1:second", false)] {
        assert_eq!(
            store
                .checkpoint("run_reference", &FrameKey::new(frame).unwrap())
                .unwrap()
                .is_some(),
            completed
        );
    }
}

const REVIEW_SOURCE: &str = include_str!("review.afl");
const SEAL: &str = "@af/git@1.seal_snapshot@1";
const CHECK: &str = "@std/exec@1.run@1";

fn review_response(call: &Call<'_>, mode: &str) -> Result<Value> {
    Ok(match call.operation {
        SEAL => {
            let path = match mode {
                "protected-package" => ".github/workflows/ci.yml",
                "protected-workflow" => "policy/rules.toml",
                _ => "src/lib.rs",
            };
            json!({
                "commit_sha": SHA, "diff_digest": digest('b'),
                "tree_ref": format!("artifact:{}@application/vnd.af.tree:50", digest('c')),
                "diff_ref": format!("artifact:{}@text/x-patch:25", digest('b')),
                "changed_paths": [path],
            })
        }
        CHECK => json!({
            "passed": mode != "failed-check",
            "summary": "task check fixture",
            "checks_digest": digest('d'),
        }),
        PROVIDER if call.provider == Some("evaluator") => {
            json!({"accepted": mode != "rejected", "reason": "independent fixture evaluation"})
        }
        PROVIDER => {
            let focus = call.arguments["input"]["focus"].as_str().unwrap();
            let count = match focus {
                "bugs" if mode == "blocking" => 2,
                "optional" => 3,
                _ => 0,
            };
            json!({"blockers": count, "summary": focus})
        }
        _ => panic!("unexpected fixture operation: {}", call.operation),
    })
}

#[test]
fn signed_review_gate_evidence_and_replay() {
    use afl_engine::publication::GateEvidence;
    use afl_engine::storage::FrameKey;

    for (mode, passed, accepted, protected, blockers) in [
        ("ordinary", true, true, false, 0),
        ("protected-package", true, true, true, 0),
        ("protected-workflow", true, true, true, 0),
        ("rejected", true, false, false, 0),
        ("inconsistent", true, false, false, 0),
        ("failed-check", false, false, false, 0),
        ("blocking", false, false, false, 2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut pin = pin(SEAL, 100);
        pin.run_ceiling.cost_microusd = 100;
        pin.operations
            .insert(CHECK.into(), pin.operations[SEAL].clone());
        for op in ["summarize_reviews", "evaluate_gate", "verify_goal"] {
            let id = format!("@af/review@1.{op}@1");
            pin.operations
                .insert(id.clone(), builtin_review(&id).unwrap());
        }
        let mut provider = pin.operations[SEAL].clone();
        provider.kind = DispatchKind::Provider;
        pin.providers.insert("fixture".into(), provider.clone());
        pin.providers.insert("evaluator".into(), provider);
        let fixture = Fixture::new();
        fs::write(path.join("trust.toml"), fixture.trust_document()).unwrap();
        let host_mode = format!("review-{mode}");
        let host = TestHost::new(path, &pin, &host_mode);
        let program = pinned(path, Some(REVIEW_SOURCE));
        let inputs = json!({
            "issue_number": 41,
            "base_sha": "efffffffffffffffffffffffffffffffffffffff",
            "base_tree": format!("artifact:{}@application/vnd.af.tree:45", digest('a')),
            "patch": format!("artifact:{}@text/x-patch:25", digest('b')),
            "verification_checks": digest(if mode == "inconsistent" { 'e' } else { 'd' }),
        });
        let policy = json!({});
        let run = program
            .execution_context(run(&host.trust, false), &inputs, &policy, &pin)
            .unwrap();
        let store_path = path.join("store.sqlite");
        let mut store = Store::create(&store_path).unwrap();
        start(
            &mut store,
            &fixture,
            &run,
            &Admission {
                trust: &host.trust,
                revoked: &BTreeSet::new(),
                now_ms: NOW,
            },
        );
        let execute =
            |store: &mut Store| program.execute(store, &run.run_id, &inputs, &policy, &pin, &host);
        let outcome = execute(&mut store).unwrap();
        let RunOutcome::Succeeded(output) = &outcome else {
            panic!("{outcome:?}")
        };
        let gate = &output["gate"];
        assert_eq!(gate["passed"], passed, "{mode}: {output}");
        let check_status = if mode == "failed-check" {
            "failed"
        } else {
            "passed"
        };
        assert_eq!(
            gate["feedback"],
            format!(
                "Checks {check_status}: task check fixture\nBugs ({blockers} blockers): bugs\nCorrectness (0 blockers): correctness"
            )
        );
        assert_eq!(output["summary"]["blocker_count"], blockers);
        assert_eq!(output["optional_summary"]["blocker_count"], blockers + 3);
        let goal = &output["goal"];
        assert_eq!(goal["accepted"], accepted, "{mode}: {output}");
        assert_eq!(goal["touches_protected_paths"], protected);
        let frame = GateEvidence::review_frame(&FrameKey::new("fk1:goal").unwrap()).unwrap();
        let recorded = store.checkpoint(&run.run_id, &frame).unwrap();
        if accepted {
            let bytes = recorded.unwrap();
            let evidence: GateEvidence = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                goal["evidence_digest"],
                format!(
                    "sha256:{}",
                    af_contracts::hex::encode(&sha2::Sha256::digest(bytes))
                )
            );
            assert_eq!(evidence.checks["task"].receipt_digest, digest('d'));
            assert_eq!(evidence.commit_sha, SHA);
            assert_eq!(evidence.diff_digest, digest('b'));
            assert!(
                goal["pr_body"]
                    .as_str()
                    .unwrap()
                    .contains("Implements issue #41.\n")
            );
        } else {
            assert!(recorded.is_none());
            let reason = if mode == "rejected" {
                "independent fixture evaluation"
            } else {
                "Missing or inconsistent gate evidence"
            };
            assert_eq!(goal["reason"], reason);
            assert_eq!(goal["pr_body"], "");
        }
        drop(store);
        let mut store = Store::open(&store_path).unwrap();
        assert_eq!(execute(&mut store).unwrap(), outcome);
        let effects: i64 = rusqlite::Connection::open(&store_path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM effects WHERE run_id = ?1 AND state = 'completed'",
                [&run.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(effects, 13);
        eprintln!("{mode} completed_effects={effects} {output}");
    }
}

#[test]
fn agent_invocation_receives_resolved_durable_memory_bindings() {
    use afl_engine::{reducer::execution::AgentMemoryBinding, storage::MemoryScopeKey};

    const SOURCE: &str = r#"afl 1
workflow provider_call {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 3m
    max_wall: 3m
    max_cost_usd: 1
  }
  memory kv_run : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory log_ent : EventLog<Text> {
    scope: entity("e1")
    min_trust: VerifiedOp
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [kv_run, log_ent]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent reader_kv {
    provider: env.local
    read_only: true
    memory: [kv_run]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["hello"]
    max_tokens: 2
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  step r2 = agent.run(agent: reader_kv, context: ctx)
  outputs { blockers: r.blockers + r2.blockers }
}
"#;

    struct MemoryCapturingHost<'a> {
        pin: &'a ExecutionPolicy,
        trust: VerifiedTrust,
        cancellation: AtomicBool,
        authorized: Mutex<Vec<Vec<AgentMemoryBinding>>>,
        dispatched: Mutex<Vec<Vec<AgentMemoryBinding>>>,
    }

    impl Host for MemoryCapturingHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.trust
        }
        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: self.pin.origin.clone(),
                observed_utc_ms: NOW,
            })
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancellation
        }
        fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            let provider = call.provider.expect("provider call");
            Ok((self, &self.pin.providers[provider]))
        }
        fn authorize(&self, _: &RunContext, call: &Call<'_>) -> Result<()> {
            self.authorized
                .lock()
                .unwrap()
                .push(call.memory_bindings.clone());
            Ok(())
        }
    }

    impl Adapter for MemoryCapturingHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _: &EffectRequest) -> Result<Value> {
            self.dispatched
                .lock()
                .unwrap()
                .push(call.memory_bindings.clone());
            Ok(json!({
                "blockers": call.memory_bindings.len() as i64,
                "summary": "ok",
            }))
        }
    }

    let dir = tempdir().unwrap();
    let fixture = Fixture::new();
    let document = fixture.trust_document();
    let trust = VerifiedTrust::verify(&document, &fixture.anchor(), NOW).unwrap();
    let program = pinned(dir.path(), Some(SOURCE));
    let mut execution = pin(LOCAL, 20);
    execution.providers.insert(
        "local".into(),
        OperationPin {
            adapter_digest: digest('b'),
            authority_instance_id: "fixture-provider".into(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 10,
                tokens: 4,
            },
        },
    );
    let inputs = json!({});
    let policy = json!({"org_ns": "org:acme"});
    let run = program
        .execution_context(run(&trust, false), &inputs, &policy, &execution)
        .unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    start(
        &mut store,
        &fixture,
        &run,
        &Admission {
            trust: &trust,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let host = MemoryCapturingHost {
        pin: &execution,
        trust,
        cancellation: AtomicBool::new(false),
        authorized: Mutex::new(Vec::new()),
        dispatched: Mutex::new(Vec::new()),
    };

    let outcome = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &execution, &host)
        .unwrap();
    assert_eq!(outcome, RunOutcome::Succeeded(json!({"blockers": 3})));

    let run_scope = MemoryScopeKey::for_run(&run.run_id).unwrap();
    let ent_scope = MemoryScopeKey::for_entity("org:acme", br#""e1""#).unwrap();
    let expected_reader = vec![
        AgentMemoryBinding {
            name: "kv_run".into(),
            scope_key: run_scope.as_str().into(),
            kind: "key_value".into(),
            min_trust: "TaskOutput".into(),
            read_only: true,
        },
        AgentMemoryBinding {
            name: "log_ent".into(),
            scope_key: ent_scope.as_str().into(),
            kind: "event_log".into(),
            min_trust: "VerifiedOp".into(),
            read_only: true,
        },
    ];
    let expected_reader_kv = vec![AgentMemoryBinding {
        name: "kv_run".into(),
        scope_key: run_scope.as_str().into(),
        kind: "key_value".into(),
        min_trust: "TaskOutput".into(),
        read_only: true,
    }];

    let dispatched = host.dispatched.lock().unwrap();
    assert_eq!(dispatched.len(), 2);
    assert_eq!(dispatched[0], expected_reader);
    assert_eq!(dispatched[1], expected_reader_kv);

    // Every authorize call (admission + launch veto) also saw the resolved bindings.
    let authorized = host.authorized.lock().unwrap();
    assert!(authorized.len() >= 2);
    assert!(authorized.contains(&expected_reader));
    assert!(authorized.contains(&expected_reader_kv));
}

#[test]
fn agent_memory_snapshot_is_captured_before_reservation_and_replayed_on_resume() {
    use afl_engine::{reducer::execution::AgentMemorySnapshot, storage::MemoryScopeKey};

    const SOURCE: &str = r#"afl 1
workflow provider_call {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory shared_kv : KeyValue<Text, Text> {
    scope: entity("shared-entity")
    min_trust: TaskOutput
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [shared_kv]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["inspect shared entity"]
    max_tokens: 4
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  outputs { summary: r.summary }
}
"#;

    struct CrashAfterReserveHost<'a> {
        pin: &'a ExecutionPolicy,
        trust: VerifiedTrust,
        cancellation: AtomicBool,
        authorize_calls: AtomicUsize,
        crash_on_second_authorize: AtomicBool,
        dispatched_snapshots: Mutex<Vec<Vec<AgentMemorySnapshot>>>,
    }

    impl Host for CrashAfterReserveHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.trust
        }
        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: self.pin.origin.clone(),
                observed_utc_ms: NOW,
            })
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancellation
        }
        fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            let provider = call.provider.expect("provider call");
            Ok((self, &self.pin.providers[provider]))
        }
        fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
            let count = self.authorize_calls.fetch_add(1, Ordering::Relaxed) + 1;
            // The 1st authorize runs BEFORE reserve_operation; the 2nd runs RIGHT AFTER
            // reserve_operation and BEFORE claim_launch — inject a crash here.
            if self.crash_on_second_authorize.load(Ordering::Relaxed) && count == 2 {
                return Err(ReduceError::Invalid("simulated crash after reservation"));
            }
            Ok(())
        }
    }

    impl Adapter for CrashAfterReserveHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
            self.dispatched_snapshots
                .lock()
                .unwrap()
                .push(call.memory_snapshots.clone());
            let observed = call
                .memory_snapshots
                .first()
                .and_then(|s| s.entries.first())
                .and_then(|e| e["value"].as_str())
                .unwrap_or("missing");
            Ok(json!({
                "blockers": 0,
                "summary": observed,
            }))
        }
    }

    let dir = tempdir().unwrap();
    let fixture = Fixture::new();
    let document = fixture.trust_document();
    let trust1 = VerifiedTrust::verify(&document, &fixture.anchor(), NOW).unwrap();
    let trust2 = VerifiedTrust::verify(&document, &fixture.anchor(), NOW).unwrap();
    let program = pinned(dir.path(), Some(SOURCE));
    let mut execution = pin(LOCAL, 20);
    execution.providers.insert(
        "local".into(),
        OperationPin {
            adapter_digest: digest('8'),
            authority_instance_id: "provider-crash-resume".into(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 10,
                tokens: 4,
            },
        },
    );
    let inputs = json!({});
    let policy = json!({"org_ns": "org:acme"});
    let mut store = Store::create(dir.path().join("crash_resume.sqlite")).unwrap();

    // Seed entity-scoped memory with "v1".
    let ent_scope = MemoryScopeKey::for_entity("org:acme", br#""shared-entity""#).unwrap();
    store
        .memory_kv_put(&ent_scope, "shared_kv", br#""status""#, br#""v1""#)
        .unwrap();

    // Run 1 starts, captures "v1" before reserve_operation, persists the reservation,
    // and crashes before claim_launch.
    let run1 = program
        .execution_context(run(&trust1, false), &inputs, &policy, &execution)
        .unwrap();
    start(
        &mut store,
        &fixture,
        &run1,
        &Admission {
            trust: &trust1,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let host1 = CrashAfterReserveHost {
        pin: &execution,
        trust: trust1,
        cancellation: AtomicBool::new(false),
        authorize_calls: AtomicUsize::new(0),
        crash_on_second_authorize: AtomicBool::new(true),
        dispatched_snapshots: Mutex::new(Vec::new()),
    };
    let crash = program
        .execute(
            &mut store,
            &run1.run_id,
            &inputs,
            &policy,
            &execution,
            &host1,
        )
        .unwrap_err();
    assert!(matches!(
        crash,
        ReduceError::Invalid("simulated crash after reservation")
    ));
    assert!(host1.dispatched_snapshots.lock().unwrap().is_empty());

    // Another run updates entity memory from "v1" to "v2" BEFORE Run 1 resumes.
    store
        .memory_kv_put(&ent_scope, "shared_kv", br#""status""#, br#""v2""#)
        .unwrap();

    // Resume Run 1: it MUST replay the reserved "v1" snapshot, NOT live "v2".
    host1
        .crash_on_second_authorize
        .store(false, Ordering::Relaxed);
    let resumed = program
        .execute(
            &mut store,
            &run1.run_id,
            &inputs,
            &policy,
            &execution,
            &host1,
        )
        .unwrap();
    assert_eq!(resumed, RunOutcome::Succeeded(json!({"summary": "v1"})));
    {
        let dispatched = host1.dispatched_snapshots.lock().unwrap();
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0].len(), 1);
        assert_eq!(dispatched[0][0].entries[0]["value"], json!("v1"));
    }

    // A brand-new Run 2 (different run_id) observes the updated "v2" snapshot.
    let mut run2_ctx = run(&trust2, false);
    run2_ctx.run_id = "run-2".into();
    let run2 = program
        .execution_context(run2_ctx, &inputs, &policy, &execution)
        .unwrap();
    start(
        &mut store,
        &fixture,
        &run2,
        &Admission {
            trust: &trust2,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let host2 = CrashAfterReserveHost {
        pin: &execution,
        trust: trust2,
        cancellation: AtomicBool::new(false),
        authorize_calls: AtomicUsize::new(0),
        crash_on_second_authorize: AtomicBool::new(false),
        dispatched_snapshots: Mutex::new(Vec::new()),
    };
    let outcome2 = program
        .execute(
            &mut store,
            &run2.run_id,
            &inputs,
            &policy,
            &execution,
            &host2,
        )
        .unwrap();
    assert_eq!(outcome2, RunOutcome::Succeeded(json!({"summary": "v2"})));
}

#[path = "concurrency.rs"]
mod concurrency;

#[path = "rejected_output.rs"]
mod rejected_output;

#[test]
fn input_selected_max_cost_usd_enforces_bound_input_ceiling_on_run_and_replay() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs {
    budget_usd: Int<1..200>
  }
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: in.budget_usd }
  agent worker {
    provider: env.local
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["hello"], max_tokens: 8, on_overflow: fail }
  step first = agent.run(agent: worker, context: ctx)
  step second = agent.run(agent: worker, context: ctx)
  outputs { blockers: second.blockers }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new();
    let trust_doc = fixture.trust_document();
    let trust = VerifiedTrust::verify(&trust_doc, &fixture.anchor(), NOW).unwrap();
    let program = pinned(dir.path(), Some(SOURCE));
    let inputs = json!({"budget_usd": 40});
    let policy = json!({});
    let exec_pin = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "fixture-boot".into(),
            boot_ms: 0,
            utc_lower_ms: NOW,
            utc_upper_ms: NOW,
        },
        max_slew_ppm: 100_500,
        // Host run ceiling is 200 USD (matching the range max), so only the bound
        // input (40 USD) will cap the second 25 USD attempt (25 + 25 = 50 > 40).
        run_ceiling: Allowance {
            cost_microusd: 200_000_000,
            tokens: 100,
        },
        operations: BTreeMap::new(),
        providers: BTreeMap::from([(
            "local".into(),
            OperationPin {
                adapter_digest: digest('b'),
                authority_instance_id: "fixture-provider".into(),
                kind: DispatchKind::Provider,
                ceiling: Allowance {
                    cost_microusd: 25_000_000,
                    tokens: 16,
                },
            },
        )]),
    };
    let run_ctx = program
        .execution_context(run(&trust, false), &inputs, &policy, &exec_pin)
        .unwrap();
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    start(
        &mut store,
        &fixture,
        &run_ctx,
        &Admission {
            trust: &trust,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );

    struct BudgetHost<'a> {
        trust: VerifiedTrust,
        pin: &'a ExecutionPolicy,
        cancellation: AtomicBool,
        dispatched: AtomicU32,
    }
    impl Adapter for BudgetHost<'_> {
        fn dispatch(&self, _call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
            self.dispatched.fetch_add(1, Ordering::Relaxed);
            Ok(json!({"blockers": 0, "summary": "ok"}))
        }
    }
    impl Host for BudgetHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.trust
        }
        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: ClockEvidence {
                    boot_id: "fixture-boot".into(),
                    boot_ms: 10,
                    utc_lower_ms: NOW + 10,
                    utc_upper_ms: NOW + 10,
                },
                observed_utc_ms: NOW + 10,
            })
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancellation
        }
        fn adapter(&self, _call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            Ok((self, &self.pin.providers["local"]))
        }
        fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
            Ok(())
        }
    }

    let host = BudgetHost {
        trust,
        pin: &exec_pin,
        cancellation: AtomicBool::new(false),
        dispatched: AtomicU32::new(0),
    };
    // First attempt (25 USD) completes; second attempt (25 USD -> 50 USD total) exceeds 40 USD!
    let err = program
        .execute(
            &mut store,
            &run_ctx.run_id,
            &inputs,
            &policy,
            &exec_pin,
            &host,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        ReduceError::Store(afl_engine::storage::Error::Budget)
    ));
    assert_eq!(host.dispatched.load(Ordering::Relaxed), 1);

    // Replay/resume on reopened store must STILL enforce the 40 USD ceiling and not re-dispatch step 1.
    drop(store);
    let mut reopened = Store::open(&store_path).unwrap();
    let replay_err = program
        .execute(
            &mut reopened,
            &run_ctx.run_id,
            &inputs,
            &policy,
            &exec_pin,
            &host,
        )
        .unwrap_err();
    assert!(matches!(
        replay_err,
        ReduceError::Store(afl_engine::storage::Error::Budget)
    ));
    assert_eq!(host.dispatched.load(Ordering::Relaxed), 1);
}

#[test]
fn provider_context_truncate_tail_admits_under_budget_and_truncates_oversized_tail() {
    const SOURCE_UNDER: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["short"], max_tokens: 6, on_overflow: truncate_tail }
  step report = agent.run(agent: worker, context: ctx)
  outputs { blockers: report.blockers }
}
"#;
    const SOURCE_OVER: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: [
      "head",
      "this-tail-is-way-too-long-and-must-be-truncated-deterministically",
      "dropped-completely"
    ],
    max_tokens: 6,
    on_overflow: truncate_tail
  }
  step report = agent.run(agent: worker, context: ctx)
  outputs { blockers: report.blockers }
}
"#;

    struct ContextCaptureHost<'a> {
        trust: VerifiedTrust,
        pin: &'a ExecutionPolicy,
        cancellation: AtomicBool,
        captured: Mutex<Option<Value>>,
    }
    impl Adapter for ContextCaptureHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
            *self.captured.lock().unwrap() = Some(call.arguments["context"].clone());
            Ok(json!({"blockers": 0, "summary": "ok"}))
        }
    }
    impl Host for ContextCaptureHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.trust
        }
        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: ClockEvidence {
                    boot_id: "fixture-boot".into(),
                    boot_ms: 10,
                    utc_lower_ms: NOW + 10,
                    utc_upper_ms: NOW + 10,
                },
                observed_utc_ms: NOW + 10,
            })
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancellation
        }
        fn adapter(&self, _call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            Ok((self, &self.pin.providers["local"]))
        }
        fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
            Ok(())
        }
    }

    let run_case = |source: &str| -> Value {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Fixture::new();
        let trust_doc = fixture.trust_document();
        let trust = VerifiedTrust::verify(&trust_doc, &fixture.anchor(), NOW).unwrap();
        let program = pinned(dir.path(), Some(source));
        let exec_pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "fixture-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::new(),
            providers: BTreeMap::from([(
                "local".into(),
                OperationPin {
                    adapter_digest: digest('c'),
                    authority_instance_id: "fixture-provider".into(),
                    kind: DispatchKind::Provider,
                    ceiling: Allowance {
                        cost_microusd: 100_000,
                        tokens: 16,
                    },
                },
            )]),
        };
        let run_ctx = program
            .execution_context(run(&trust, false), &json!({}), &json!({}), &exec_pin)
            .unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        start(
            &mut store,
            &fixture,
            &run_ctx,
            &Admission {
                trust: &trust,
                revoked: &BTreeSet::new(),
                now_ms: NOW,
            },
        );
        let host = ContextCaptureHost {
            trust,
            pin: &exec_pin,
            cancellation: AtomicBool::new(false),
            captured: Mutex::new(None),
        };
        let outcome = program
            .execute(
                &mut store,
                &run_ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap();
        assert!(matches!(outcome, RunOutcome::Succeeded(_)));
        host.captured
            .into_inner()
            .unwrap()
            .expect("captured context")
    };

    // Under budget: preserved untouched.
    let under = run_case(SOURCE_UNDER);
    assert_eq!(under["on_overflow"], "truncate_tail");
    assert_eq!(under["include"], json!(["short"]));

    // Oversized tail: deterministically truncated within max_tokens = 6.
    let over = run_case(SOURCE_OVER);
    assert_eq!(over["on_overflow"], "truncate_tail");
    let items = over["include"].as_array().unwrap();
    assert_eq!(items[0], "head");
    assert_eq!(items.len(), 2, "third item must be dropped: {items:?}");
    let truncated_second = items[1].as_str().unwrap();
    assert!(
        "this-tail-is-way-too-long-and-must-be-truncated-deterministically"
            .starts_with(truncated_second)
    );
    assert!(truncated_second.len() < 20);
}

#[test]
fn pool_placement_admits_remote_worker_holding_lock_and_refuses_failed_admission() {
    use afl_engine::pool::{
        DEFAULT_MIN_FREE_DISK_BYTES, Environment as PoolEnv, LaunchLock, Os, PlacementRequest,
        PoolDispatchMode, PoolError, PoolLease, PoolTarget, ResolvedPool, WorkerProbe,
        WorkerStatus, admit_pool_placement,
    };

    const SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    timeout: 1m
    placement: env.bench_pool
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["bench"], max_tokens: 8, on_overflow: fail }
  step report = agent.run(agent: worker, context: ctx)
  outputs { blockers: report.blockers }
}
"#;
    const ENV_TOML: &str = r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[pools.bench_pool]
os_targets = ["linux"]
worker_fingerprint = "hw:epyc-9354-linux-x86_64:rev4"
max_lanes = 8
max_shm_bytes = 17179869184
placement_labels = ["af-homelab-pool", "isolated-bench"]
dispatch_mode = "remote"
endpoint = "ssh://bench-01.homelab.lan"
worker_verifying_key = "O2onvM62pC1io6jQKm8Nc2UyFXcd4kOmOsBIoYtZ2ik="
min_free_disk_bytes = 12884901888
require_launch_lock = true
readiness_timeout_ms = 15000
"#;

    struct StaticProbe(WorkerStatus);
    impl WorkerProbe for StaticProbe {
        fn inspect(
            &self,
            _pool: &ResolvedPool<'_>,
        ) -> std::result::Result<WorkerStatus, PoolError> {
            Ok(self.0.clone())
        }
    }

    fn healthy_status() -> WorkerStatus {
        WorkerStatus {
            ready: true,
            reason: None,
            os: Os::Linux,
            worker_fingerprint: "hw:epyc-9354-linux-x86_64:rev4".into(),
            placement_labels: ["af-homelab-pool", "isolated-bench"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            active_lanes: 1,
            available_shm_bytes: 8 * 1024 * 1024 * 1024,
            free_disk_bytes: 64 * 1024 * 1024 * 1024,
        }
    }

    struct PoolHost<'a> {
        trust: VerifiedTrust,
        pin: &'a ExecutionPolicy,
        pool_env: PoolEnv,
        lock_dir: std::path::PathBuf,
        status: WorkerStatus,
        cancellation: AtomicBool,
        dispatched: AtomicU32,
        observed_target: Mutex<Option<PoolTarget>>,
        lock_busy_during_dispatch: AtomicBool,
    }

    impl Adapter for PoolHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
            self.dispatched.fetch_add(1, Ordering::Relaxed);
            assert_eq!(call.placement, Some("env.bench_pool"));
            let target = call
                .pool_target
                .clone()
                .expect("admitted pool target must reach adapter dispatch");
            *self.observed_target.lock().unwrap() = Some(target);
            // launch.lock must be held for the entire dispatch lifecycle.
            let busy = matches!(
                LaunchLock::try_acquire(&self.lock_dir, "bench_pool"),
                Err(PoolError::LaunchLockBusy { .. })
            );
            self.lock_busy_during_dispatch
                .store(busy, Ordering::Relaxed);
            Ok(json!({"blockers": 0, "summary": "dispatched-remote"}))
        }
    }

    impl Host for PoolHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.trust
        }
        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: ClockEvidence {
                    boot_id: "fixture-boot".into(),
                    boot_ms: 10,
                    utc_lower_ms: NOW + 10,
                    utc_upper_ms: NOW + 10,
                },
                observed_utc_ms: NOW + 10,
            })
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancellation
        }
        fn adapter(&self, _call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            Ok((self, &self.pin.providers["local"]))
        }
        fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
            Ok(())
        }
        fn admit_placement(
            &self,
            _run: &RunContext,
            _call: &Call<'_>,
            placement: &str,
        ) -> Result<PoolLease> {
            let probe = StaticProbe(self.status.clone());
            Ok(admit_pool_placement(
                &self.pool_env,
                &PlacementRequest::for_pool(placement),
                &self.lock_dir,
                &probe,
            )?)
        }
    }

    let make_run = |dir: &Path, status: WorkerStatus| {
        let fixture = Fixture::new();
        let trust_doc = fixture.trust_document();
        let trust = VerifiedTrust::verify(&trust_doc, &fixture.anchor(), NOW).unwrap();
        let program = pinned(dir, Some(SOURCE));
        let exec_pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "fixture-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::new(),
            providers: BTreeMap::from([(
                "local".into(),
                OperationPin {
                    adapter_digest: digest('d'),
                    authority_instance_id: "fixture-provider".into(),
                    kind: DispatchKind::Provider,
                    ceiling: Allowance {
                        cost_microusd: 100_000,
                        tokens: 16,
                    },
                },
            )]),
        };
        let run_ctx = program
            .execution_context(run(&trust, false), &json!({}), &json!({}), &exec_pin)
            .unwrap();
        let mut store = Store::create(dir.join("store.sqlite")).unwrap();
        start(
            &mut store,
            &fixture,
            &run_ctx,
            &Admission {
                trust: &trust,
                revoked: &BTreeSet::new(),
                now_ms: NOW,
            },
        );
        (program, store, run_ctx, exec_pin, trust, status)
    };

    // 1. Admitted remote pool execution: routes to remote endpoint and holds launch.lock during dispatch.
    let dir = tempfile::tempdir().unwrap();
    let (program, mut store, run_ctx, exec_pin, trust, status) =
        make_run(dir.path(), healthy_status());
    let host = PoolHost {
        trust,
        pin: &exec_pin,
        pool_env: PoolEnv::parse(ENV_TOML).unwrap(),
        lock_dir: dir.path().to_path_buf(),
        status,
        cancellation: AtomicBool::new(false),
        dispatched: AtomicU32::new(0),
        observed_target: Mutex::new(None),
        lock_busy_during_dispatch: AtomicBool::new(false),
    };
    let outcome = program
        .execute(
            &mut store,
            &run_ctx.run_id,
            &json!({}),
            &json!({}),
            &exec_pin,
            &host,
        )
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Succeeded(_)));
    assert_eq!(host.dispatched.load(Ordering::Relaxed), 1);
    assert!(host.lock_busy_during_dispatch.load(Ordering::Relaxed));
    let target = host.observed_target.into_inner().unwrap().unwrap();
    assert_eq!(target.pool_id, "bench_pool");
    assert_eq!(target.dispatch_mode, PoolDispatchMode::Remote);
    assert_eq!(
        target.endpoint.as_deref(),
        Some("ssh://bench-01.homelab.lan")
    );
    assert_eq!(target.worker_fingerprint, "hw:epyc-9354-linux-x86_64:rev4");
    // Lock must be released after dispatch finishes.
    assert!(LaunchLock::try_acquire(dir.path(), "bench_pool").is_ok());

    // 2. Refusal cases: readiness, held lock, fingerprint mismatch, capacity exhausted, disk floor.
    let mut not_ready = healthy_status();
    not_ready.ready = false;
    not_ready.reason = Some("draining".into());

    let mut wrong_fp = healthy_status();
    wrong_fp.worker_fingerprint = "hw:wrong:rev0".into();

    let mut full_lanes = healthy_status();
    full_lanes.active_lanes = 8;

    let mut low_disk = healthy_status();
    low_disk.free_disk_bytes = DEFAULT_MIN_FREE_DISK_BYTES - 1;

    for (label, bad_status, hold_lock) in [
        ("not_ready", not_ready, false),
        ("lock_busy", healthy_status(), true),
        ("fingerprint", wrong_fp, false),
        ("capacity", full_lanes, false),
        ("disk_floor", low_disk, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (program, mut store, run_ctx, exec_pin, trust, status) =
            make_run(dir.path(), bad_status);
        let _held = hold_lock.then(|| LaunchLock::try_acquire(dir.path(), "bench_pool").unwrap());
        let host = PoolHost {
            trust,
            pin: &exec_pin,
            pool_env: PoolEnv::parse(ENV_TOML).unwrap(),
            lock_dir: dir.path().to_path_buf(),
            status,
            cancellation: AtomicBool::new(false),
            dispatched: AtomicU32::new(0),
            observed_target: Mutex::new(None),
            lock_busy_during_dispatch: AtomicBool::new(false),
        };
        let err = program
            .execute(
                &mut store,
                &run_ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert_eq!(
            host.dispatched.load(Ordering::Relaxed),
            0,
            "{label}: adapter must not be dispatched on pool refusal"
        );
        match label {
            "not_ready" => assert!(matches!(
                err,
                ReduceError::Pool(PoolError::WorkerNotReady { .. })
            )),
            "lock_busy" => assert!(matches!(
                err,
                ReduceError::Pool(PoolError::LaunchLockBusy { .. })
            )),
            "fingerprint" => assert!(matches!(
                err,
                ReduceError::Pool(PoolError::WorkerFingerprintMismatch { .. })
            )),
            "capacity" => assert!(matches!(
                err,
                ReduceError::Pool(PoolError::CapacityExhausted { .. })
            )),
            "disk_floor" => assert!(matches!(
                err,
                ReduceError::Pool(PoolError::DiskFloorRefused { .. })
            )),
            _ => unreachable!(),
        }
    }
}

#[test]
fn cutover_checks_completed_decision_hook_trigger_scope_and_operation() {
    use af_contracts::canonical_json::canonicalize;
    use afl_engine::{
        migration::{commit_cutover, infer_restart_step},
        publication::{Check, GateEvidence},
        storage::RunFenceStatus,
    };

    const NOTIFY: &str = "@std/notify@1.send@1";
    const VERIFY: &str = "@af/review@1.verify_goal@1";
    const FRAME: &str = "fk1:loop@2/approve/$hook/loop@2/notify/alert";
    let hash = |b: &[u8]| {
        format!(
            "sha256:{}",
            Sha256::digest(b)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    };
    use afl_ir::Ir;
    use sha2::Sha256;
    let mut ir: Ir = serde_json::from_value(json!({
        "schema": "afl/ir@7", "afl_version": 1, "workflow_id": "tag_release",
        "ir_digest": "", "opt_mode": "none", "outputs": [], "opcodes": [], "edges": [],
        "inputs": [{"name": "repo", "type": {"kind": "scalar", "value": "Text"},
                     "range": null, "within": null, "default": null}]
    }))
    .unwrap();
    let typed = |expression, kind, value| {
        json!({
            "expression": expression, "ty": {"kind": kind, "value": value}
        })
    };
    let notify_args = json!({
        "recipient": typed(json!({"literal": [OWNER]}), "list", json!({"kind": "scalar", "value": "Principal"})),
        "message": typed(json!({"ref": "loop/message"}), "scalar", json!("Text"))
    });
    let review_args = json!({
        "goal": typed(json!({"ref": "loop/message"}), "scalar", json!("Text"))
    });
    ir.opcodes = serde_json::from_value(json!([
        {"path": "loop", "op": "revise", "operands": {
            "upper_bound": 4, "initial": {"expression":{"literal": 0}},
            "max_iterations": {"expression":{"literal": 4}}
        }},
        {"path": "loop/message", "op": "let", "operands": {"expression": {"ref": "in.repo"}}},
        {"path": "loop/notify", "op": "hook", "operands": {
            "event": "on_decision_requested", "target": "approve", "workflow": "tag_release"
        }},
        {"path": "loop/notify/alert", "op": "call", "operands": {
            "operation": NOTIFY, "args": notify_args, "timing": {"timeout_ms": 1},
            "result_type": {"kind": "scalar", "value": "Bool"}
        }},
        {"path": "loop/build", "op": "call", "operands": {"operation": "@std/exec@1.run@1"}},
        {"path": "loop/other", "op": "decide", "operands": {}},
        {"path": "loop/approve", "op": "decide", "operands": {}},
        {"path": "loop/advance", "op": "continue", "operands": {"expression": {"literal": 0}}},
        {"path": "after", "op": "call", "operands": {"operation": NOTIFY}}
    ]))
    .unwrap();
    ir.edges.clear();
    let ir_fixture = serde_json::to_value(ir).unwrap();

    let mut execution = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "boot".into(),
            boot_ms: 0,
            utc_upper_ms: 100,
            utc_lower_ms: 100,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
        operations: [(
            NOTIFY.into(),
            OperationPin {
                adapter_digest: format!("sha256:{}", "a".repeat(64)),
                authority_instance_id: "auth-1".into(),
                kind: DispatchKind::Local,
                ceiling: Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
            },
        )]
        .into(),
        providers: Default::default(),
    };

    execution.operations.insert(
        VERIFY.into(),
        afl_engine::reducer::execution::builtin_review(VERIFY).unwrap(),
    );

    for (case, execute) in [
        "valid",
        "missing-checkpoint",
        "trigger-outside-prefix",
        "wrong-pin",
        "wrong-operation",
        "wrong-authority",
        "wrong-repository",
        "wrong-recipient",
        "wrong-message",
        "missing-message",
        "wrong-message-missing-checkpoint",
        "malformed-checkpoint",
        "different-checkpoint-result",
        "missing-trigger",
        "not-a-decision",
        "wrong-target",
        "wrong-iteration",
        "spurious-epoch",
        "unknown-hook",
        "ordinary-unmapped",
        "review-valid",
        "review-missing-checkpoint",
        "review-missing-evidence",
        "review-conflicting-evidence",
        "review-wrong-goal",
    ]
    .into_iter()
    .flat_map(|case| [false, true].map(|execute| (case, execute)))
    {
        let valid = matches!(
            case,
            "valid" | "missing-checkpoint" | "review-valid" | "review-missing-checkpoint"
        );
        let review = case.starts_with("review-");
        let mut ir: Ir = serde_json::from_value(ir_fixture.clone()).unwrap();
        if review {
            ir.opcodes[3].operands = json!({
                "operation": VERIFY, "args": review_args, "timing": {"timeout_ms": 1}, "result_type": {"kind": "record", "value": {
                    "accepted": {"kind": "scalar", "value": "Bool"},
                    "evidence_digest": {"kind": "scalar", "value": "Digest"}
                }}
            });
        }
        let frame = match case {
            "missing-trigger" => "fk1:loop@2/notify/alert",
            "not-a-decision" => "fk1:loop@2/build/$hook/loop@2/notify/alert",
            "wrong-target" => "fk1:loop@2/other/$hook/loop@2/notify/alert",
            "wrong-iteration" => "fk1:loop@2/approve/$hook/loop@1/notify/alert",
            "spurious-epoch" => "fk1:loop@2/approve@0/$hook/loop@2/notify/alert",
            "unknown-hook" => "fk1:loop@2/approve/$hook/loop@2/unknown/alert",
            "ordinary-unmapped" => "fk1:unmapped",
            _ => FRAME,
        };
        let operation = if case == "wrong-operation" {
            "@std/exec@1.run@1"
        } else if review {
            VERIFY
        } else {
            NOTIFY
        };
        let boundary = if case == "trigger-outside-prefix" {
            "loop/approve"
        } else {
            "after"
        };
        let repository = if case == "wrong-repository" {
            "local/other"
        } else {
            REPO
        };

        let dir = tempdir().unwrap();
        let mut store = Store::create(dir.path().join("afl-store.sqlite")).unwrap();
        let fixture = Fixture::new();
        let trust =
            VerifiedTrust::verify(&fixture.trust_document(), &fixture.anchor(), NOW).unwrap();
        let revoked = BTreeSet::new();
        let inputs = json!({"repo": REPO});
        ir.ir_digest.clear();
        ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
        let pin_bytes = serde_json::to_vec(&json!({
            "schema": "afl/pin@1", "source": "workflow.afl", "env": "env.toml",
            "trust": "trust.toml", "policy": null, "source_digest": digest('a'),
            "ir_digest": ir.ir_digest, "closure_digest": digest('b'),
            "environment_digest": digest('c'), "trust_digest": trust.digest(),
            "trust_document_digest": digest('d'), "policy_digest": null
        }))
        .unwrap();
        let pin_id = hash(&pin_bytes);
        let run = RunContext {
            run_id: "source".into(),
            workflow: "tag_release".into(),
            pin_digest: pin_id.clone(),
            inputs_digest: hash(&canonicalize(&inputs).unwrap()),
            ..run(&trust, true)
        };
        approval::admit_local_actor(&mut store, run.clone(), &trust, &revoked, NOW).unwrap();
        let target = || {
            let (header, nonce, proof) = approval::prepare_migrated_local_actor(
                RunContext {
                    run_id: "target".into(),
                    ..run.clone()
                },
                &trust,
                &revoked,
                NOW,
            )
            .unwrap();
            afl_engine::migration::TargetRunAdmission {
                run_id: "target".into(),
                header,
                challenge: Some((nonce, proof)),
                authority: Some(Admission {
                    trust: &trust,
                    revoked: &revoked,
                    now_ms: NOW,
                }),
            }
        };
        let effect_pin = if case == "wrong-pin" {
            digest('e')
        } else {
            pin_id.clone()
        };
        let mut predecessors = Vec::new();
        for epoch in 0..=2 {
            let finished = [
                ("build", json!(true)),
                ("other", json!({"choice": "approve"})),
                ("approve", json!({"choice": "approve"})),
            ];
            for (path, value) in finished.into_iter().take(if epoch < 2 { 3 } else { 2 }) {
                let frame = FrameKey::new(format!("fk1:loop@{epoch}/{path}")).unwrap();
                let bytes = serde_json::to_vec(&json!({
                    "schema": "afl/structural-checkpoint@7",
                    "control": {"transition": "bind", "value": value}
                }))
                .unwrap();
                store.record_checkpoint("source", &frame, &bytes).unwrap();
                predecessors.push((frame, bytes));
            }
        }
        let identity = serde_json::to_vec(&json!([
            "afl/effect@1",
            effect_pin,
            "source",
            frame,
            operation
        ]))
        .unwrap();
        let effect_id = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(identity))
        );
        let mut effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".into(),
                effect_id: effect_id.clone(),
            },
            run_id: run.run_id.clone(),
            frame: FrameKey::new(frame).unwrap(),
            idempotency_key: effect_id,
            consumer: afl_engine::storage::ConsumerBinding {
                op_id: operation.into(),
                args_jcs: Vec::new(),
            },
        };
        if review {
            effect.key.authority_instance_id =
                execution.operations[VERIFY].authority_instance_id.clone();
        }
        if case == "wrong-authority" {
            effect.key.authority_instance_id = "other-authority".into();
        }
        effect.consumer.op_id = operation.into();
        let mut arguments = if review {
            json!({"goal": REPO})
        } else {
            json!({"recipient": [{"$principal": OWNER}], "message": REPO})
        };
        match case {
            "wrong-recipient" => {
                arguments["recipient"] = json!([{"$principal": "principal:other"}])
            }
            "wrong-message" | "wrong-message-missing-checkpoint" => {
                arguments["message"] = json!("different message");
            }
            "missing-message" => {
                arguments.as_object_mut().unwrap().remove("message");
            }
            "review-wrong-goal" => arguments["goal"] = json!("different goal"),
            _ => {}
        }
        effect.consumer.args_jcs = canonicalize(&json!({
            "business_args": arguments, "consumer_frame": frame, "git": null,
            "repository": repository, "workflow": "tag_release"
        }))
        .unwrap();
        assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
        let mut evidence_to_copy = None;
        let value = if review {
            let mut gate = GateEvidence {
                schema: "afl/publication-gate@1".into(),
                commit_sha: "a".repeat(40),
                diff_digest: format!("sha256:{}", "b".repeat(64)),
                checks: [(
                    "task".into(),
                    Check {
                        passed: true,
                        receipt_digest: format!("sha256:{}", "c".repeat(64)),
                    },
                )]
                .into(),
                review_digest: format!("sha256:{}", "d".repeat(64)),
                evaluation_digest: format!("sha256:{}", "e".repeat(64)),
            };
            let result =
                json!({"accepted": true, "evidence_digest": gate.evidence_digest().unwrap()});
            if case != "review-missing-evidence" {
                if case == "review-conflicting-evidence" {
                    gate.evaluation_digest = format!("sha256:{}", "f".repeat(64));
                }
                let evidence_frame = GateEvidence::review_frame(&effect.frame).unwrap();
                gate.record(&mut store, "source", &evidence_frame).unwrap();
                let bytes = store
                    .checkpoint("source", &evidence_frame)
                    .unwrap()
                    .unwrap();
                evidence_to_copy = Some((evidence_frame, bytes));
            }
            result
        } else {
            json!(true)
        };
        let completed = EffectState::Completed(canonicalize(&value).unwrap());
        store.record_reconciliation(&effect, &completed).unwrap();
        let checkpoint = format!(
            r#"{{"schema":"afl/structural-checkpoint@7","control":{{"transition":"bind","value":{value}}}}}"#
        ).into_bytes();
        if !matches!(
            case,
            "missing-checkpoint" | "review-missing-checkpoint" | "wrong-message-missing-checkpoint"
        ) {
            let saved: &[u8] = match case {
                "malformed-checkpoint" => b"true",
                "different-checkpoint-result" =>
                    br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":false}}"#,
                _ => &checkpoint,
            };
            store
                .record_checkpoint("source", &effect.frame, saved)
                .unwrap();
        }
        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: pin_id.clone(),
            new_pin_digest: pin_id.clone(),
            from_step: boundary.into(),
            fence_owner_id: "owner".into(),
        };
        if valid {
            assert_eq!(
                infer_restart_step(&store, "source", &ir, &ir).unwrap(),
                "after"
            );
        }
        let empty = json!({});
        let owners = Default::default();
        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: &pin_id,
            new_pin_digest: &pin_id,
            old_ir: &ir,
            old_pin_bytes: &pin_bytes,
            source_execution: Some(SourceExecution {
                binding: AdmittedExecution {
                    run: &run,
                    inputs: &inputs,
                    policy: &empty,
                    env: &empty,
                    execution: &execution,
                },
                owners: &owners,
                inputs_bytes: None,
            }),
            new_ir: &ir,
            new_pin_bytes: &pin_bytes,
            from_step: boundary,
            active_fence: None,
        };
        drop(store);
        let mut store = Store::open(dir.path().join("afl-store.sqlite")).unwrap();
        let result = if !execute {
            let pending =
                begin_cutover(&mut store, &request, &input, &target(), NOW + 100).unwrap();
            let active =
                enter_reconciling(&mut store, "migration", "owner", pending.fence_epoch, 101)
                    .unwrap();
            commit_cutover(
                &mut store,
                "migration",
                "owner",
                active.fence_epoch,
                &input,
                target(),
                NOW + 102,
            )
        } else {
            execute_cutover(&mut store, &request, &input, target(), NOW + 102)
        };
        if valid {
            assert_eq!(result.unwrap().record.state, CutoverState::Committed);
            let mut copied = predecessors;
            copied.push((effect.frame.clone(), checkpoint));
            copied.extend(evidence_to_copy);
            copied.sort();
            assert_eq!(store.list_checkpoints("target").unwrap(), copied);
        } else {
            assert!(
                if case == "ordinary-unmapped" {
                    matches!(result, Err(MigrationError::InvalidCheckpointLineage(_)))
                } else {
                    matches!(result, Err(MigrationError::InvalidEffectReplay(_)))
                },
                "{case} {frame}: {result:?}"
            );
            if matches!(
                case,
                "wrong-recipient"
                    | "wrong-message"
                    | "missing-message"
                    | "wrong-message-missing-checkpoint"
                    | "review-wrong-goal"
            ) {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("completed effect consumer binding")
                );
            }
            assert!(store.run("target").unwrap().is_none());
            assert!(store.list_checkpoints("target").unwrap().is_empty());
            assert!(store.list_run_effects("target").unwrap().is_empty());
            let fence = store.run_fence_status("source").unwrap();
            if case == "ordinary-unmapped" && execute {
                assert_eq!(fence, RunFenceStatus::Unfenced);
            } else {
                assert!(matches!(
                    fence,
                    RunFenceStatus::CutoverActive {
                        state: CutoverState::Reconciling,
                        ..
                    }
                ));
            }
        }
        assert_eq!(
            store.effect(&effect.key).unwrap(),
            Some((effect, completed))
        );
    }
}
