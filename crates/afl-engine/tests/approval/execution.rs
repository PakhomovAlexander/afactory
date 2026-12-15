use super::*;
use af_connector::{Connector, Operation, protocol, schema_digest};
use afl_engine::reducer::{
    Error as ReduceError, Outcome as RunOutcome, Program, Result, SourceExecution,
    execution::{
        Adapter, AdmittedExecution, Allowance, Call, ClockEvidence, ClockSample, DecisionResponse,
        DispatchKind, ExecutionPolicy, Host, Observation, OperationPin, builtin_review,
    },
};
use afl_engine::{
    migration::{
        CutoverRequest, MigrationError, RecoveryAction, VerificationInput, abort_cutover,
        begin_cutover, enter_reconciling, execute_cutover, recover_migration,
    },
    storage::{CutoverState, EffectRequest, Error as StoreError},
};
use afl_ir::package::{self, LockMode};
use sha2::Digest as _;
use std::{
    cell::Cell,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::process::ExitStatusExt,
    process::{Child, Command, Stdio},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

const REMOTE: &str = "@af/git@1.tag@1";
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
    checks: Cell<u32>,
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
            checks: Cell::new(0),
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
        match self.mode {
            "elapsed" => clock.boot_ms += 360_001,
            "late" => clock.boot_ms += 130_000,
            "rebooted" => clock.boot_id = "fixture-reboot".into(),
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
        }
        Ok(revoked)
    }
    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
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
        self.checks.set(self.checks.get() + 1);
        // Admission checks the decision target and then the call. This third
        // check is the launch veto after the reservation transaction commits.
        if call.operation == REMOTE && self.mode == "before" && self.checks.get() == 3 {
            self.pause("reserved");
        }
        Ok(())
    }

    fn decision(&self, prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
        if self.mode == "pending" {
            return Ok(None);
        }
        let choice = if self.mode == "deny" { "no" } else { "ok" };
        Ok(Some(DecisionResponse {
            choice: choice.into(),
            receipt: signed(prepared, choice, |bytes| {
                vec![proof(MAINTAINER, &SigningKey::from_bytes(&[4; 32]), bytes)]
            }),
        }))
    }
}

impl Adapter for TestHost<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Value> {
        if let Some(mode) = self.mode.strip_prefix("review-") {
            return review_response(call, mode);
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

    fn reconcile(&self, _: &Call<'_>, effect: &EffectRequest) -> Result<Observation> {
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
        .args(["--exact", "execution::crash_worker", "--nocapture"])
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
        assert_eq!(host.checks.get(), if already_completed { 0 } else { 3 });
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
        for (bad_header, challenge) in [
            (header.clone(), None),
            (
                header.clone(),
                Some((foreign_nonce.clone(), foreign_proof.clone())),
            ),
            (foreign_header, Some((foreign_nonce, foreign_proof))),
            (wrong_inputs, Some((inputs_nonce, inputs_proof))),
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
    use std::cell::RefCell;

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
        authorized: RefCell<Vec<Vec<AgentMemoryBinding>>>,
        dispatched: RefCell<Vec<Vec<AgentMemoryBinding>>>,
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
                .borrow_mut()
                .push(call.memory_bindings.clone());
            Ok(())
        }
    }

    impl Adapter for MemoryCapturingHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _: &EffectRequest) -> Result<Value> {
            self.dispatched
                .borrow_mut()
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
        authorized: RefCell::new(Vec::new()),
        dispatched: RefCell::new(Vec::new()),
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

    let dispatched = host.dispatched.borrow();
    assert_eq!(dispatched.len(), 2);
    assert_eq!(dispatched[0], expected_reader);
    assert_eq!(dispatched[1], expected_reader_kv);

    // Every authorize call (admission + launch veto) also saw the resolved bindings.
    let authorized = host.authorized.borrow();
    assert!(authorized.len() >= 2);
    assert!(authorized.contains(&expected_reader));
    assert!(authorized.contains(&expected_reader_kv));
}

#[test]
fn agent_memory_snapshot_is_captured_before_reservation_and_replayed_on_resume() {
    use afl_engine::{reducer::execution::AgentMemorySnapshot, storage::MemoryScopeKey};
    use std::cell::{Cell, RefCell};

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
        authorize_calls: Cell<usize>,
        crash_on_second_authorize: Cell<bool>,
        dispatched_snapshots: RefCell<Vec<Vec<AgentMemorySnapshot>>>,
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
            let count = self.authorize_calls.get() + 1;
            self.authorize_calls.set(count);
            // The 1st authorize runs BEFORE reserve_operation; the 2nd runs RIGHT AFTER
            // reserve_operation and BEFORE claim_launch — inject a crash here.
            if self.crash_on_second_authorize.get() && count == 2 {
                return Err(ReduceError::Invalid("simulated crash after reservation"));
            }
            Ok(())
        }
    }

    impl Adapter for CrashAfterReserveHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
            self.dispatched_snapshots
                .borrow_mut()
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
        authorize_calls: Cell::new(0),
        crash_on_second_authorize: Cell::new(true),
        dispatched_snapshots: RefCell::new(Vec::new()),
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
    assert!(host1.dispatched_snapshots.borrow().is_empty());

    // Another run updates entity memory from "v1" to "v2" BEFORE Run 1 resumes.
    store
        .memory_kv_put(&ent_scope, "shared_kv", br#""status""#, br#""v2""#)
        .unwrap();

    // Resume Run 1: it MUST replay the reserved "v1" snapshot, NOT live "v2".
    host1.crash_on_second_authorize.set(false);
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
        let dispatched = host1.dispatched_snapshots.borrow();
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
        authorize_calls: Cell::new(0),
        crash_on_second_authorize: Cell::new(false),
        dispatched_snapshots: RefCell::new(Vec::new()),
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
    use super::publication::hash;
    use afl_ir::Ir;
    use sha2::Sha256;
    let mut ir: Ir = serde_json::from_value(json!({
        "schema": "afl/ir@3", "afl_version": 1, "workflow_id": "tag_release",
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
        let trust = Fixture::new().trust();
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
                    "schema": "afl/structural-checkpoint@5",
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
            r#"{{"schema":"afl/structural-checkpoint@5","control":{{"transition":"bind","value":{value}}}}}"#
        ).into_bytes();
        if !matches!(
            case,
            "missing-checkpoint" | "review-missing-checkpoint" | "wrong-message-missing-checkpoint"
        ) {
            let saved: &[u8] = match case {
                "malformed-checkpoint" => b"true",
                "different-checkpoint-result" =>
                    br#"{"schema":"afl/structural-checkpoint@5","control":{"transition":"bind","value":false}}"#,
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
