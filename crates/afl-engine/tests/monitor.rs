//! Integration tests for Stage 5A two-phase `MonitorEpoch` execution, crash recovery,
//! quiet-poll durability, external `until:` termination, and NTP slew + `err_remote` bounds.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    time::Duration,
};

use afl_engine::{
    approval::{self, KeyQuorum, Proof, RunContext, TrustAnchor, VerifiedTrust},
    reducer::{
        Error as ReduceError, Outcome, Program, Result,
        clock::{
            ClockContract, MIN_LINUX_SLEW_PPM, RetentionCheckInput, check_retention_safety,
            effective_local_ppm, err_local, err_remote,
        },
        execution::{
            Adapter, Allowance, Call, ClockEvidence, DecisionResponse, DispatchKind,
            ExecutionPolicy, Host, Observation, OperationPin, PublicationAdapter, PublicationCall,
            SuspendInitiateOutcome,
        },
    },
    storage::{EffectRequest, EffectState, FrameKey, MonitorPhase, Store, SuspendWaitRecord},
};
use afl_ir::package::{self, LockMode};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};

const NOW_MS: i64 = 1_796_000_000_000;
const REPO: &str = "org/app";
const ALICE: &str = "principal:alice@example.test";
const WATCH_OP: &str = "@af/github@2.fetch_issue@2";
const NOTIFY_OP: &str = "@std/notify@1.send@1";

fn workspace_root() -> PathBuf {
    if let Some(root) = std::env::var_os("AF_WORKSPACE_ROOT") {
        return PathBuf::from(root);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn private_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn digest_of(ch: char) -> String {
    format!("sha256:{}", ch.to_string().repeat(64))
}

fn pubkey(key: &SigningKey) -> String {
    format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    )
}

fn sign_proof(signer: &str, key: &SigningKey, bytes: &[u8]) -> Proof {
    Proof {
        signer: signer.into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(key.sign(bytes).to_bytes())
        ),
    }
}

struct TrustFixture {
    root: SigningKey,
    admin: SigningKey,
    alice: SigningKey,
}

impl TrustFixture {
    fn new() -> Self {
        Self {
            root: SigningKey::from_bytes(&[11; 32]),
            admin: SigningKey::from_bytes(&[12; 32]),
            alice: SigningKey::from_bytes(&[22; 32]),
        }
    }

    fn anchor(&self) -> TrustAnchor {
        let quorum = |name: &str, key: &SigningKey| KeyQuorum {
            keys: BTreeMap::from([(name.into(), pubkey(key))]),
            threshold: 1,
        };
        TrustAnchor {
            minimum_serial: 1,
            roots: quorum("root", &self.root),
            policy_admins: quorum("admin", &self.admin),
        }
    }

    fn document(&self, workflow: &str) -> String {
        self.document_with_expiry(workflow, "2027-06-01T00:00:00Z")
    }

    fn document_with_expiry(&self, workflow: &str, expiry: &str) -> String {
        let body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "{expiry}"

[principals."{ALICE}"]
pubkey = "{}"

[owners]
maintainers = ["{ALICE}"]

[identity_directory]

[requester_delegates]

[packages."@af/github@2"]
allowed_ops = ["fetch_issue"]
allowed_effect_classes = ["read_only"]
protected_paths = []

[packages."@std/notify@1"]
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]
protected_paths = []

[workflows.{workflow}]
repositories = ["{REPO}"]
allowed_ops = ["{WATCH_OP}", "{NOTIFY_OP}"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
            pubkey(&self.alice),
        );
        let bytes = VerifiedTrust::signing_bytes(&body).unwrap();
        let root_sig = sign_proof("root", &self.root, &bytes);
        let admin_sig = sign_proof("admin", &self.admin, &bytes);
        format!(
            r#"root_signatures = [{{ signer = "root", signature = "{}" }}]
policy_admin_signatures = [{{ signer = "admin", signature = "{}" }}]
{body}"#,
            root_sig.signature, admin_sig.signature
        )
    }
}

fn compile_program(dir: &Path, source: &str) -> Program {
    let file = dir.join("workflow.afl");
    fs::write(&file, source).unwrap();
    let loaded = package::load(&file, LockMode::Generate).unwrap();
    fs::write(dir.join("afl.lock"), loaded.lock_bytes()).unwrap();
    Program::compile(
        &package::load(&file, LockMode::Check).unwrap(),
        "workflow.afl",
    )
    .unwrap()
}

fn default_pin(max_slew_ppm: u32) -> ExecutionPolicy {
    let mut operations = BTreeMap::new();
    for (op, ch) in [(WATCH_OP, 'a'), (NOTIFY_OP, 'b')] {
        operations.insert(
            op.into(),
            OperationPin {
                adapter_digest: digest_of(ch),
                authority_instance_id: format!("auth-{op}"),
                kind: if op == WATCH_OP {
                    DispatchKind::ReadOnlyObservation
                } else {
                    DispatchKind::Local
                },
                ceiling: Allowance {
                    cost_microusd: 10,
                    tokens: 10,
                },
            },
        );
    }
    ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "boot-monitor-1".into(),
            boot_ms: 0,
            utc_upper_ms: NOW_MS,
            utc_lower_ms: NOW_MS,
        },
        max_slew_ppm,
        run_ceiling: Allowance {
            cost_microusd: 1000,
            tokens: 1000,
        },
        operations,
        providers: BTreeMap::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn admit_run(
    store: &mut Store,
    fixture: &TrustFixture,
    trust: &VerifiedTrust,
    program: &Program,
    workflow: &str,
    run_id: &str,
    inputs: &Value,
    policy: &Value,
    pin: &ExecutionPolicy,
) -> RunContext {
    let base = RunContext {
        run_id: run_id.into(),
        workflow: workflow.into(),
        repository: REPO.into(),
        pin_digest: digest_of('1'),
        trust_digest: trust.digest().to_owned(),
        trust_serial: trust.serial(),
        inputs_digest: digest_of('2'),
        started_by: ALICE.into(),
        on_behalf_of: ALICE.into(),
    };
    let run = program
        .execution_context(base, inputs, policy, pin)
        .unwrap();
    let revoked = BTreeSet::new();
    let challenge =
        approval::issue_auth_challenge(store, run.clone(), trust, &revoked, NOW_MS).unwrap();
    let response = sign_proof(ALICE, &fixture.alice, &challenge.signing_bytes().unwrap());
    approval::admit_requester(
        store,
        &run,
        challenge.nonce(),
        &response,
        trust,
        &revoked,
        NOW_MS,
    )
    .unwrap();
    run
}

struct ScriptedAdapter {
    responses: Mutex<Vec<Result<Value>>>,
    calls: Mutex<Vec<String>>,
    timeouts: Mutex<Vec<Duration>>,
    usage: Option<Allowance>,
}

impl ScriptedAdapter {
    fn new(responses: Vec<Result<Value>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
            timeouts: Mutex::new(Vec::new()),
            usage: None,
        }
    }

    fn call_frames(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Adapter for ScriptedAdapter {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
        self.calls.lock().unwrap().push(call.frame.as_str().into());
        self.timeouts.lock().unwrap().push(call.timeout);
        let mut queue = self.responses.lock().unwrap();
        assert!(
            !queue.is_empty(),
            "unexpected dispatch for {} at {}",
            call.operation,
            call.frame.as_str()
        );
        queue.remove(0)
    }

    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> Result<(Value, Option<Allowance>)> {
        self.dispatch(call, effect).map(|value| (value, self.usage))
    }

    fn reconcile(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Observation> {
        let mut queue = self.responses.lock().unwrap();
        if queue.is_empty() {
            return Ok(Observation::Unknown);
        }
        self.calls
            .lock()
            .unwrap()
            .push(format!("reconcile:{}", call.frame.as_str()));
        match queue.remove(0) {
            Err(ReduceError::WatchReadFailed(_)) => Ok(Observation::ReadFailed),
            result => result.map(Observation::Completed),
        }
    }

    fn initiate_suspend_wait(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        _wait: &SuspendWaitRecord,
    ) -> Result<SuspendInitiateOutcome> {
        self.dispatch(call, effect)
            .map(|_| SuspendInitiateOutcome::Suspended)
    }
}

struct MonitorHost<'a> {
    trust: &'a VerifiedTrust,
    pin: &'a ExecutionPolicy,
    boot_id: Mutex<String>,
    boot_ms: AtomicU64,
    utc_offset_ms: AtomicI64,
    utc_lower_override: Option<i64>,
    cancel: AtomicBool,
    watch: ScriptedAdapter,
    notify: ScriptedAdapter,
    contract: Option<ClockContract>,
    settled_targets: Mutex<BTreeSet<String>>,
    settlement_unavailable: bool,
    decision_response: Mutex<Option<DecisionResponse>>,
    decision_advance_ms: u64,
    revoked_principals: BTreeSet<String>,
    decision_hook: Option<&'a (dyn Fn() + Sync)>,
    publication_requested: Option<AtomicBool>,
    fail_authorize_at: Mutex<Option<&'static str>>,
}

impl<'a> MonitorHost<'a> {
    fn new(
        trust: &'a VerifiedTrust,
        pin: &'a ExecutionPolicy,
        watch_responses: Vec<Result<Value>>,
        notify_responses: Vec<Result<Value>>,
    ) -> Self {
        Self {
            trust,
            pin,
            boot_id: Mutex::new(pin.origin.boot_id.clone()),
            boot_ms: AtomicU64::new(pin.origin.boot_ms),
            utc_offset_ms: AtomicI64::new(0),
            utc_lower_override: None,
            cancel: AtomicBool::new(false),
            watch: ScriptedAdapter::new(watch_responses),
            notify: ScriptedAdapter::new(notify_responses),
            contract: None,
            settled_targets: Mutex::new(BTreeSet::new()),
            settlement_unavailable: false,
            decision_response: Mutex::new(None),
            decision_advance_ms: 0,
            revoked_principals: BTreeSet::new(),
            decision_hook: None,
            publication_requested: None,
            fail_authorize_at: Mutex::new(None),
        }
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.boot_ms.fetch_add(delta_ms, Ordering::SeqCst);
        self.utc_offset_ms
            .fetch_add(i64::try_from(delta_ms).unwrap(), Ordering::SeqCst);
    }

    fn reboot(&self, new_boot_id: &str, utc_offset_ms: i64) {
        *self.boot_id.lock().unwrap() = new_boot_id.to_owned();
        self.boot_ms.store(0, Ordering::SeqCst);
        self.utc_offset_ms.store(utc_offset_ms, Ordering::SeqCst);
    }

    fn with_watch_usage(mut self) -> Self {
        self.watch.usage = Some(Allowance {
            cost_microusd: 2,
            tokens: 1,
        });
        self
    }

    fn mark_settled(&self, name: &str) {
        self.settled_targets.lock().unwrap().insert(name.to_owned());
    }
}

impl Host for MonitorHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        self.trust
    }

    fn clock(&self) -> Result<afl_engine::reducer::execution::ClockSample> {
        let boot_ms = self.boot_ms.load(Ordering::SeqCst);
        let utc_delta = self.utc_offset_ms.load(Ordering::SeqCst);
        Ok(afl_engine::reducer::execution::ClockSample {
            observed_utc_ms: self.pin.origin.utc_upper_ms + utc_delta,
            evidence: ClockEvidence {
                boot_id: self.boot_id.lock().unwrap().clone(),
                boot_ms,
                utc_upper_ms: self.pin.origin.utc_upper_ms + utc_delta,
                utc_lower_ms: self
                    .utc_lower_override
                    .unwrap_or(self.pin.origin.utc_lower_ms + utc_delta),
            },
        })
    }

    fn revoked(&self) -> Result<BTreeSet<String>> {
        if self
            .publication_requested
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(ReduceError::HostUnavailable("revocations".into()));
        }
        Ok(self.revoked_principals.clone())
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancel
    }

    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
        let pin = self
            .pin
            .operations
            .get(call.operation)
            .ok_or_else(|| ReduceError::AdapterUnavailable(call.operation.into()))?;
        let adapter: &dyn Adapter = match call.operation {
            WATCH_OP => &self.watch,
            NOTIFY_OP | "@af/git@1.tag@1" => &self.notify,
            _ => return Err(ReduceError::AdapterUnavailable(call.operation.into())),
        };
        Ok((adapter, pin))
    }

    fn authorize(&self, _run: &RunContext, call: &Call<'_>) -> Result<()> {
        let mut fail_at = self.fail_authorize_at.lock().unwrap();
        if *fail_at == Some(call.frame.as_str()) {
            *fail_at = None;
            return Err(ReduceError::Invalid("one-time authorization failure"));
        }
        Ok(())
    }

    fn publication(&self, _: &Call<'_>) -> Option<&dyn PublicationAdapter> {
        let requested = self.publication_requested.as_ref()?;
        requested.store(true, Ordering::SeqCst);
        Some(self)
    }

    fn decision(&self, _prepared: &approval::PreparedDecision) -> Result<Option<DecisionResponse>> {
        if let Some(hook) = self.decision_hook {
            hook();
        }
        let response = self.decision_response.lock().unwrap().take();
        if self.decision_advance_ms != 0 {
            self.advance_ms(self.decision_advance_ms);
        }
        Ok(response)
    }

    fn clock_contract(&self, operation: &str) -> Option<ClockContract> {
        if operation == WATCH_OP {
            self.contract
        } else {
            None
        }
    }

    fn settled_observation(&self, name: &str) -> Result<bool> {
        if self.settlement_unavailable {
            return Err(ReduceError::SettlementUnavailable(name.into()));
        }
        Ok(self.settled_targets.lock().unwrap().contains(name))
    }
}

impl PublicationAdapter for MonitorHost<'_> {
    fn prepare(
        &self,
        _: &mut Store,
        _: &PublicationCall<'_>,
        _: approval::DecisionSpec,
        _: &approval::Admission<'_>,
        _: i64,
        _: bool,
    ) -> Result<approval::PreparedDecision> {
        panic!("unavailable revocations must stop publication preflight")
    }

    fn check_pending_consumer(
        &self,
        _: &afl_engine::publication::PendingConsumer<'_>,
    ) -> Result<()> {
        panic!("unavailable revocations must stop the pending consumer check")
    }

    fn publish(
        &self,
        _: &mut Store,
        _: &PublicationCall<'_>,
        _: afl_engine::publication::Approval<'_>,
        _: &approval::Admission<'_>,
    ) -> Result<Value> {
        panic!("unavailable revocations must stop publication dispatch")
    }
}

fn issue_payload(title: &str) -> Value {
    json!({
        "author": ALICE,
        "editors": [ALICE],
        "title": title,
        "requirements_ref": format!("artifact://req/{title}")
    })
}

const ON_DIFF_SOURCE: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify

workflow watch_pr {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits {
    max_active_wall: 10m
    max_wall: 20m
  }
  monitor issue_watch {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 2
    until: ev.title == "ready"
    on_exhaust: escalate("issue never became ready")
    on_event(ev) {
      step notify_one = call notify.send@1(recipient: policy.maintainers, message: "seen:" + ev.title, timeout: 30s)
      step notify_two = call notify.send@1(recipient: policy.maintainers, message: "ack:" + ev.title, timeout: 30s)
    }
  }
  outputs { done: true }
}
"#;

#[test]
fn notify_binds_union_input_as_text() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust = VerifiedTrust::verify(&fixture.document("union_notice"), &fixture.anchor(), NOW_MS)
        .unwrap();
    let program = compile_program(
        dir.path(),
        r#"afl 1
import "@std/notify@1" as notify
workflow union_notice {
  inputs { message_text: Identifier | Text }
  limits { max_active_wall: 1m, max_wall: 2m }
  step notice = call notify.send@1(
    recipient: policy.maintainers, message: in.message_text, timeout: 30s
  )
  outputs { done: true }
}
"#,
    );
    let pin = default_pin(100_500);
    let inputs = json!({"message_text": {"type": {"kind": "scalar", "value": "Identifier"}, "value": "notice"}});
    let policy = json!({"maintainers": [ALICE]});
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "union_notice",
        "run-notice",
        &inputs,
        &policy,
        &pin,
    );
    let host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
    assert_eq!(
        program
            .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
            .unwrap(),
        Outcome::Succeeded(json!({"done": true}))
    );
    let effects = store.list_run_effects(&run.run_id).unwrap();
    assert_eq!(effects.len(), 1);
    let arguments: Value = serde_json::from_slice(&effects[0].request.consumer.args_jcs).unwrap();
    assert_eq!(arguments["business_args"]["message"], "notice");
}

#[test]
fn admitted_run_metadata_survives_reopening_the_store() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("metadata"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(
        dir.path(),
        r#"afl 1
workflow metadata {
  inputs {
    id: Identifier = run.id
    starter: Principal = run.started_by
    requester: Principal = run.requested_by
  }
  limits { max_active_wall: 1m, max_wall: 2m }
  outputs {
    direct: { id: run.id, starter: run.started_by, requester: run.requested_by }
    bound: { id: in.id, starter: in.starter, requester: in.requester }
  }
}
"#,
    );
    let pin = default_pin(100_500);
    let empty = json!({});
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run_id = "run-metadata";
    let run = admit_run(
        &mut store, &fixture, &trust, &program, "metadata", run_id, &empty, &empty, &pin,
    );
    let host = MonitorHost::new(&trust, &pin, vec![], vec![]);
    let execute =
        |store: &mut Store| program.execute(store, &run.run_id, &empty, &empty, &pin, &host);
    let expected = Outcome::Succeeded(json!({
        "direct": {"id": run_id, "starter": ALICE, "requester": ALICE},
        "bound": {"id": run_id, "starter": ALICE, "requester": ALICE},
    }));
    assert_eq!(execute(&mut store).unwrap(), expected);
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(execute(&mut store).unwrap(), expected);
}

#[test]
fn publication_sample_preserves_unavailable_revocations() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let mut store = Store::create(dir.path().join("store")).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-publication-revocations",
        &inputs,
        &policy,
        &pin,
    );
    let mut host = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("ready"))],
        vec![],
    );
    host.publication_requested = Some(AtomicBool::new(false));
    assert!(matches!(
        program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host),
        Ok(Outcome::WaitingMonitor(_))
    ));
    host.advance_ms(10_000);
    assert!(matches!(
        program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host),
        Err(ReduceError::HostUnavailable(source)) if source == "revocations"
    ));
}

#[test]
fn quiet_poll_durability_and_schedule_anchor_survive_crash_and_restart() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);

    // Validate compiled IR against schemas/afl-ir-v7.json using AF_WORKSPACE_ROOT fallback.
    let schema_path = workspace_root().join("schemas/afl-ir-v7.json");
    let schema_json: Value =
        serde_json::from_str(&fs::read_to_string(&schema_path).unwrap()).unwrap();
    let validator = jsonschema::validator_for(&schema_json).unwrap();
    let ir_value = serde_json::to_value(program.ir()).unwrap();
    assert!(
        validator.is_valid(&ir_value),
        "IR must satisfy afl-ir-v7.json"
    );

    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-quiet-1",
        &inputs,
        &policy,
        &pin,
    );

    // Poll 0 (baseline at t=0): returns "v0", commits (poll_count=1, last_poll_digest, next_poll_at=10s).
    let host1 = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    let out1 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host1)
        .unwrap();
    let Outcome::WaitingMonitor(wait1) = out1 else {
        panic!("expected WaitingMonitor after baseline poll 0, got {out1:?}");
    };
    assert_eq!(wait1.poll_count, 1);
    assert_eq!(wait1.diff_epoch, 0);
    assert_eq!(wait1.next_poll_at.next_poll_boot_ns, 10_000 * 1_000_000);
    assert_eq!(host1.watch.call_frames(), vec!["fk1:issue_watch#poll@0"]);
    drop(store);

    // Crash & reopen mid-`every` (t = 4s < 10s): must NOT hot-loop or re-poll!
    let mut store2 = Store::open(&store_path).unwrap();
    let host2 = MonitorHost::new(&trust, &pin, vec![], vec![]);
    host2.advance_ms(4_000);
    let out2 = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host2)
        .unwrap();
    assert!(matches!(out2, Outcome::WaitingMonitor(w) if w.poll_count == 1));
    assert!(host2.watch.call_frames().is_empty());

    // Advance to t = 10s: poll 1 returns identical "v0" (quiet poll!).
    let host3 = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    host3.advance_ms(10_000);
    let out3 = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host3)
        .unwrap();
    let Outcome::WaitingMonitor(wait3) = out3 else {
        panic!("expected WaitingMonitor after quiet poll 1, got {out3:?}");
    };
    assert_eq!(wait3.poll_count, 2);
    assert_eq!(wait3.diff_epoch, 0);
    assert_eq!(wait3.next_poll_at.next_poll_boot_ns, 20_000 * 1_000_000);
    assert_eq!(host3.watch.call_frames(), vec!["fk1:issue_watch#poll@1"]);
    assert!(host3.notify.call_frames().is_empty());
    drop(store2);

    // Crash & reopen at t = 20s: poll 2 returns diff "ready" -> Phase 2 runs -> until: satisfied!
    let mut store3 = Store::open(&store_path).unwrap();
    let epoch_before = store3
        .monitor_epoch(&run.run_id, &FrameKey::new("fk1:issue_watch").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(epoch_before.poll_count, 2);
    assert_eq!(epoch_before.phase, MonitorPhase::Phase1Idle);
    assert!(epoch_before.last_poll_digest.is_some());

    let host4 = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("ready"))],
        vec![Ok(json!({})), Ok(json!({}))],
    );
    host4.advance_ms(20_000);
    let out4 = program
        .execute(&mut store3, &run.run_id, &inputs, &policy, &pin, &host4)
        .unwrap();
    assert_eq!(out4, Outcome::Succeeded(json!({"done": true})));
    // Poll 0 and poll 1 were NEVER re-evaluated; only poll 2 ran!
    assert_eq!(host4.watch.call_frames(), vec!["fk1:issue_watch#poll@2"]);
    assert_eq!(
        host4.notify.call_frames(),
        vec![
            "fk1:issue_watch@0/on_event/notify_one",
            "fk1:issue_watch@0/on_event/notify_two",
        ]
    );
}

#[test]
fn completed_monitor_epochs_restore_teardown_registrations_after_reopen() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let source = ON_DIFF_SOURCE.replace(
        "    on_event(ev) {",
        r#"    on_event(ev) {
      obligation archive_event(on: always) {
        let recorded_title = ev.title
      }
      hook final_notice on_drain() for watch_pr {
        step deliver = call notify.send@1(recipient: policy.maintainers, message: ev.title, timeout: 30s)
      }"#,
    )
    .replace("max_active_wall: 10m", "max_active_wall: 15m");
    let program = compile_program(dir.path(), &source);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-epoch-registrations",
        &inputs,
        &policy,
        &pin,
    );
    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![
            Ok(issue_payload("v0")),
            Ok(issue_payload("queued")),
            Ok(issue_payload("ready")),
        ],
        (0..6).map(|_| Ok(json!({}))).collect(),
    );
    let execute =
        |store: &mut Store| program.execute(store, &run.run_id, &inputs, &policy, &pin, &host);
    assert!(
        matches!(execute(&mut store).unwrap(), Outcome::WaitingMonitor(w) if w.diff_epoch == 0)
    );
    host.advance_ms(10_000);
    assert!(
        matches!(execute(&mut store).unwrap(), Outcome::WaitingMonitor(w) if w.diff_epoch == 1)
    );
    drop(store);

    let mut store = Store::open(&path).unwrap();
    host.advance_ms(10_000);
    assert_eq!(
        execute(&mut store).unwrap(),
        Outcome::Succeeded(json!({"done": true}))
    );
    for index in [0, 1] {
        let frame =
            FrameKey::new(format!("fk1:issue_watch@{index}/on_event/archive_event")).unwrap();
        assert_eq!(
            store.obligation_settled(&run.run_id, &frame).unwrap(),
            Some(true)
        );
    }
    assert_eq!(
        host.notify.call_frames(),
        [
            "fk1:issue_watch@0/on_event/notify_one",
            "fk1:issue_watch@0/on_event/notify_two",
            "fk1:issue_watch@1/on_event/notify_one",
            "fk1:issue_watch@1/on_event/notify_two",
            "fk1:$drain/$hook/issue_watch@0/on_event/final_notice/deliver",
            "fk1:$drain/$hook/issue_watch@1/on_event/final_notice/deliver",
        ]
    );
}

#[test]
fn crash_during_phase2_resumes_exactly_once_without_repolling_phase1() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 7});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-phase2-crash",
        &inputs,
        &policy,
        &pin,
    );

    // Poll 0 (baseline "v0") at t=0.
    let host0 = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    let out0 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host0)
        .unwrap();
    assert!(matches!(out0, Outcome::WaitingMonitor(_)));

    // Poll 1 at t=10s: returns diff "ready" -> atomically commits Phase2Running ->
    // `notify_one` succeeds, then `notify_two` fails (simulating crash mid-Phase-2!).
    let host1 = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("ready"))],
        vec![
            Ok(json!({})),
            Err(ReduceError::Invalid("simulated mid-phase2 crash")),
        ],
    );
    host1.advance_ms(10_000);
    let err = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host1)
        .unwrap_err();
    assert!(matches!(err, ReduceError::UncertainDispatch { .. }));

    // Verify durable Phase2Running state in SQLite!
    let monitor_fk = FrameKey::new("fk1:issue_watch").unwrap();
    let saved = store
        .monitor_epoch(&run.run_id, &monitor_fk)
        .unwrap()
        .unwrap();
    assert_eq!(saved.phase, MonitorPhase::Phase2Running);
    assert_eq!(saved.poll_count, 2);
    assert_eq!(saved.diff_epoch, 0);
    assert!(saved.ev_payload_ref.is_some());
    assert!(saved.ev_payload.is_some());
    drop(store);

    // Reopen store and resume: Phase 1 MUST NOT re-poll (`watch` has 0 scripted responses),
    // `notify_one` MUST NOT re-run (already checkpointed), and `notify_two` reconciles once!
    let mut store2 = Store::open(&store_path).unwrap();
    let host2 = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
    host2.advance_ms(11_000);
    let out2 = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host2)
        .unwrap();
    assert_eq!(out2, Outcome::Succeeded(json!({"done": true})));
    assert!(host2.watch.call_frames().is_empty());
    assert_eq!(
        host2.notify.call_frames(),
        vec!["reconcile:fk1:issue_watch@0/on_event/notify_two"]
    );
}

#[test]
fn external_until_terminates_immediately_on_quiet_poll() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust = VerifiedTrust::verify(
        &fixture.document("watch_settled"),
        &fixture.anchor(),
        NOW_MS,
    )
    .unwrap();
    let settled_source = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github

workflow watch_settled {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits {
    max_active_wall: 10m
    max_wall: 20m
  }
  monitor issue_watch {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 2
    until: settled("pr_merged")
    on_exhaust: escalate("issue never settled")
  }
  outputs { done: true }
}
"#;
    let program = compile_program(dir.path(), settled_source);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 9});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_settled",
        "run-ext-until",
        &inputs,
        &policy,
        &pin,
    );

    // Poll 0 baseline "v0" with "pr_merged" unsettled -> waits.
    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("v0"))],
        vec![],
    );
    let out0 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert!(matches!(out0, Outcome::WaitingMonitor(w) if w.poll_count == 1));

    // Mark "pr_merged" durably settled before quiet poll 1 -> terminates immediately!
    host.mark_settled("pr_merged");
    host.advance_ms(10_000);
    let out1 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert_eq!(out1, Outcome::Succeeded(json!({"done": true})));
    assert!(host.notify.call_frames().is_empty());

    // A monitor WITHOUT `until:` MUST NOT be prematurely completed even if the host has settled observations!
    let no_until_source = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github

workflow watch_no_until {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits {
    max_active_wall: 10m
    max_wall: 20m
  }
  monitor issue_watch {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 1
    max_events: 1
    on_exhaust: escalate("no until clause")
  }
  outputs { done: true }
}
"#;
    let dir2 = private_tempdir();
    let trust2 = VerifiedTrust::verify(
        &fixture.document("watch_no_until"),
        &fixture.anchor(),
        NOW_MS,
    )
    .unwrap();
    let program2 = compile_program(dir2.path(), no_until_source);
    let mut store2 = Store::create(dir2.path().join("store2.sqlite")).unwrap();
    let run2 = admit_run(
        &mut store2,
        &fixture,
        &trust2,
        &program2,
        "watch_no_until",
        "run-no-until",
        &inputs,
        &policy,
        &pin,
    );
    let host2 = MonitorHost::new(
        &trust2,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("v0"))],
        vec![],
    );
    host2.mark_settled("pr_merged");
    host2.mark_settled("issue_watch");
    let wait = program2
        .execute(&mut store2, &run2.run_id, &inputs, &policy, &pin, &host2)
        .unwrap();
    assert!(matches!(wait, Outcome::WaitingMonitor(w) if w.poll_count == 1));
    host2.advance_ms(10_000);
    let final_out = program2
        .execute(&mut store2, &run2.run_id, &inputs, &policy, &pin, &host2)
        .unwrap();
    assert_eq!(final_out, Outcome::Escalated("no until clause".into()));
}

#[test]
fn slew_aware_clock_and_err_remote_enforce_retention_deadlines() {
    // 1. Verify exact §7.2 arithmetic: err_local and err_remote = ceil(d * rho / (1 - rho)).
    let rho_local = effective_local_ppm(0, 0).unwrap();
    if cfg!(target_os = "linux") {
        assert_eq!(rho_local, MIN_LINUX_SLEW_PPM);
    }
    assert_eq!(err_local(1_000, 100_500).unwrap(), 112);
    assert_eq!(err_remote(10_000, 50_000).unwrap(), 527);

    // 2. Verify exact boundary of check_retention_safety: span + err_remote(span) < min_retention_ms.
    let contract = ClockContract {
        max_clock_rate_error_ppm: 50_000,
        max_skew_ms: 500,
        worst_accept_delay_ms: 250,
        timestamp_granularity_ms: 250,
        min_retention_ms: 100_000,
    };
    let report = check_retention_safety(&RetentionCheckInput {
        cursor_utc_ms: NOW_MS,
        now_utc_hi_ms: NOW_MS + 5_000,
        active_bound_ms: 1_000,
        suspend_timeout_ms: 0,
        poll_jitter_ms: 1_000,
        reconcile_grace_ms: 500,
        rho_local_ppm: 100_500,
        contract,
    })
    .unwrap();
    assert!(report.total_ms < contract.min_retention_ms);

    // At the exact boundary min_retention_ms == total_ms, it MUST fail closed with Deadline!
    let tight_contract = ClockContract {
        min_retention_ms: report.total_ms,
        ..contract
    };
    assert!(matches!(
        check_retention_safety(&RetentionCheckInput {
            cursor_utc_ms: NOW_MS,
            now_utc_hi_ms: NOW_MS + 5_000,
            active_bound_ms: 1_000,
            suspend_timeout_ms: 0,
            poll_jitter_ms: 1_000,
            reconcile_grace_ms: 500,
            rho_local_ppm: 100_500,
            contract: tight_contract,
        }),
        Err(ReduceError::Deadline)
    ));

    // 3. Live monitor execution with a tight ClockContract fails closed with Error::Deadline!
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 11});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-slew-retention",
        &inputs,
        &policy,
        &pin,
    );

    let mut host = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    // Active bound (60s) + 2*every (20s) inflated by slew + err_remote > 50s retention -> Deadline!
    host.contract = Some(ClockContract {
        max_clock_rate_error_ppm: 50_000,
        max_skew_ms: 1_000,
        worst_accept_delay_ms: 500,
        timestamp_granularity_ms: 500,
        min_retention_ms: 50_000,
    });
    let err = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap_err();
    assert!(matches!(err, ReduceError::Deadline));
}

#[test]
fn crash_before_diff_commit_reconciles_without_redispatch_and_exhaustion_escalates() {
    // 1. Crash in Phase 1 before diff commit: poll@1 dispatch fails after claiming launch,
    //    leaving `monitor_epochs` in `phase1_idle` at `poll_count = 1`. On reopen & resume,
    //    `dispatch_watch_call` reconciles poll@1 without re-dispatching, atomically commits
    //    Phase-1 -> Phase-2, and runs on_event exactly once!
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 55});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store-before-commit.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-before-diff-commit",
        &inputs,
        &policy,
        &pin,
    );

    // Complete baseline poll 0.
    let host0 = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    let out0 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host0)
        .unwrap();
    assert!(matches!(out0, Outcome::WaitingMonitor(w) if w.poll_count == 1));

    // Poll 1 at t=10s crashes mid-dispatch BEFORE commit_monitor_diff.
    let host_crash = MonitorHost::new(
        &trust,
        &pin,
        vec![Err(ReduceError::Invalid("simulated pre-diff-commit crash"))],
        vec![],
    );
    host_crash.advance_ms(10_000);
    let err = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host_crash)
        .unwrap_err();
    assert!(matches!(err, ReduceError::UncertainDispatch { .. }));

    // Verify monitor_epochs is still in Phase1Idle at poll_count = 1.
    let saved = store
        .monitor_epoch(&run.run_id, &FrameKey::new("fk1:issue_watch").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(saved.phase, MonitorPhase::Phase1Idle);
    assert_eq!(saved.poll_count, 1);
    drop(store);

    // Reopen and resume at t=10s: poll@1 reconciles (not re-dispatched!), commits
    // Phase-1 -> Phase-2 atomically, runs on_event, and succeeds!
    let mut store2 = Store::open(&store_path).unwrap();
    let host1 = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("ready"))],
        vec![Ok(json!({})), Ok(json!({}))],
    );
    host1.advance_ms(10_000);
    let out1 = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host1)
        .unwrap();
    assert_eq!(out1, Outcome::Succeeded(json!({"done": true})));
    assert_eq!(
        host1.watch.call_frames(),
        vec!["reconcile:fk1:issue_watch#poll@1"]
    );
    assert_eq!(
        host1.notify.call_frames(),
        vec![
            "fk1:issue_watch@0/on_event/notify_one",
            "fk1:issue_watch@0/on_event/notify_two",
        ]
    );

    // 2. Exhaustion after `max_polls` (3) quiet polls escalates with on_exhaust reason.
    let store_path_ex = dir.path().join("store-exhaust.sqlite");
    let mut store_ex = Store::create(&store_path_ex).unwrap();
    let run_ex = admit_run(
        &mut store_ex,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-exhaust",
        &inputs,
        &policy,
        &pin,
    );
    let host_ex = MonitorHost::new(
        &trust,
        &pin,
        vec![
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
        ],
        vec![],
    );
    for poll in 0..3u64 {
        let out = program
            .execute(
                &mut store_ex,
                &run_ex.run_id,
                &inputs,
                &policy,
                &pin,
                &host_ex,
            )
            .unwrap();
        assert!(matches!(out, Outcome::WaitingMonitor(w) if w.poll_count == poll + 1));
        host_ex.advance_ms(10_000);
    }
    let final_out = program
        .execute(
            &mut store_ex,
            &run_ex.run_id,
            &inputs,
            &policy,
            &pin,
            &host_ex,
        )
        .unwrap();
    assert_eq!(
        final_out,
        Outcome::Escalated("issue never became ready".into())
    );
    assert!(host_ex.notify.call_frames().is_empty());
}

#[test]
fn reboot_resumes_waiting_monitor_via_utc_fallback_and_enforces_max_wall() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let mut pin = default_pin(100_500);
    pin.origin.utc_upper_ms = 10_000;
    pin.origin.utc_lower_ms = 9_999;
    let inputs = json!({"repo": REPO, "issue_number": 77});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store-reboot.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-reboot",
        &inputs,
        &policy,
        &pin,
    );

    // Poll 0 baseline on initial boot ("boot-monitor-1") at t=0.
    let host0 =
        MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]).with_watch_usage();
    let out0 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host0)
        .unwrap();
    assert!(
        matches!(&out0, Outcome::WaitingMonitor(w) if w.poll_count == 1
        && w.next_poll_at.next_poll_utc_ms == 10_000 + 11_118)
    );
    drop(store);

    let accounting = || {
        rusqlite::Connection::open(&store_path)
            .unwrap()
            .query_row(
                "SELECT count(*), sum(reserved_cost_microusd), sum(reserved_tokens),
                        sum(cost_microusd), sum(tokens)
                 FROM operation_attempts JOIN effects USING (run_id, authority_id, effect_id)
                 WHERE op_id = ?1",
                [WATCH_OP],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(accounting(), (1, 10, 10, 2, 1));

    // A slow boot clock can need 11,118 ms of UTC to cover 10,000 boot ms.
    // The corrected UTC upper bound reaches that deadline first. Only the
    // lower bound can authorize the next poll.
    let mut store2 = Store::open(&store_path).unwrap();
    let host_early = MonitorHost::new(&trust, &pin, vec![], vec![]);
    host_early.advance_ms(11_118);
    host_early.boot_ms.store(9_999, Ordering::SeqCst);
    let slow = program
        .execute(
            &mut store2,
            &run.run_id,
            &inputs,
            &policy,
            &pin,
            &host_early,
        )
        .unwrap();
    assert_eq!(slow, out0);
    assert!(host_early.watch.call_frames().is_empty());
    assert!(host_early.notify.call_frames().is_empty());
    assert_eq!(accounting(), (1, 10, 10, 2, 1));
    drop(store2);

    let mut store2 = Store::open(&store_path).unwrap();
    let host_backwards = MonitorHost::new(&trust, &pin, vec![], vec![]);
    host_backwards.reboot("boot-monitor-backwards", -1);
    let backwards = program
        .execute(
            &mut store2,
            &run.run_id,
            &inputs,
            &policy,
            &pin,
            &host_backwards,
        )
        .unwrap();
    assert_eq!(backwards, out0);
    assert!(host_backwards.watch.call_frames().is_empty());
    assert!(host_backwards.notify.call_frames().is_empty());
    assert_eq!(accounting(), (1, 10, 10, 2, 1));
    drop(store2);

    let mut store2 = Store::open(&store_path).unwrap();
    host_early.reboot("boot-monitor-2", 11_118);
    let out_early = program
        .execute(
            &mut store2,
            &run.run_id,
            &inputs,
            &policy,
            &pin,
            &host_early,
        )
        .unwrap();
    assert_eq!(out_early, out0);
    assert!(host_early.watch.call_frames().is_empty());
    assert!(host_early.notify.call_frames().is_empty());
    assert_eq!(accounting(), (1, 10, 10, 2, 1));

    drop(store2);
    let mut store2 = Store::open(&store_path).unwrap();
    let host_due =
        MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]).with_watch_usage();
    host_due.reboot("boot-monitor-2", 11_119);
    let out_due = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host_due)
        .unwrap();
    assert!(
        matches!(out_due, Outcome::WaitingMonitor(w) if w.poll_count == 2
        && w.next_poll_at.next_poll_boot_ns == 20_000_000_000
        && w.next_poll_at.next_poll_utc_ms == 10_000 + 22_235)
    );
    assert_eq!(host_due.watch.call_frames(), vec!["fk1:issue_watch#poll@1"]);
    assert_eq!(accounting(), (2, 20, 20, 4, 2));

    // Resume late enough to skip the 30s cadence. The 40s slot uses the slew
    // margin for the entire 40s offset from the original anchor.
    let host_delayed =
        MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]).with_watch_usage();
    host_delayed.reboot("boot-monitor-2", 35_000);
    let out_delayed = program
        .execute(
            &mut store2,
            &run.run_id,
            &inputs,
            &policy,
            &pin,
            &host_delayed,
        )
        .unwrap();
    assert!(
        matches!(&out_delayed, Outcome::WaitingMonitor(w) if w.poll_count == 3
        && w.next_poll_at.next_poll_boot_ns == 40_000_000_000
        && w.next_poll_at.next_poll_utc_ms == 10_000 + 44_470)
    );
    assert_eq!(
        host_delayed.watch.call_frames(),
        vec!["fk1:issue_watch#poll@2"]
    );
    assert_eq!(accounting(), (3, 30, 30, 6, 3));
    drop(store2);

    let mut store2 = Store::open(&store_path).unwrap();
    let host_due = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("ready"))],
        vec![Ok(json!({})), Ok(json!({}))],
    )
    .with_watch_usage();
    host_due.reboot("boot-monitor-3", 44_470);
    let waiting = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host_due)
        .unwrap();
    assert_eq!(waiting, out_delayed);
    assert_eq!(accounting(), (3, 30, 30, 6, 3));
    assert!(host_due.watch.call_frames().is_empty());
    assert!(host_due.notify.call_frames().is_empty());
    host_due.advance_ms(1);
    let out_due = program
        .execute(&mut store2, &run.run_id, &inputs, &policy, &pin, &host_due)
        .unwrap();
    assert_eq!(out_due, Outcome::Succeeded(json!({"done": true})));
    assert_eq!(host_due.watch.call_frames(), vec!["fk1:issue_watch#poll@3"]);
    assert_eq!(accounting(), (4, 40, 40, 8, 4));
    let phase2_deliveries = host_due.notify.call_frames().len();
    assert_eq!(phase2_deliveries, 2);
    let db = rusqlite::Connection::open(&store_path).unwrap();
    let mut effects = db
        .prepare(
            "SELECT effect_id FROM effects WHERE run_id = ?1 AND op_id = ?2 ORDER BY frame_key",
        )
        .unwrap();
    let invocations = effects
        .query_map([run.run_id.as_str(), WATCH_OP], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(invocations.len(), 4);
    eprintln!(
        "reboot monitor origin_upper_ms=10000 backwards_upper_ms=9999 utc_offsets_ms=11118,11119,44470 at_boundary=waiting,poll,waiting final=succeeded poll_count=4 watch_invocations={} phase2_deliveries={phase2_deliveries} invocation_ids={invocations:?}",
        invocations.len()
    );
}

#[test]
fn pending_monitor_uses_original_wall_deadline_on_both_boot_paths() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(
        dir.path(),
        &ON_DIFF_SOURCE.replace("timeout: 1m", "timeout: 2m"),
    );
    let mut pin = default_pin(100_500);
    pin.origin.boot_ms = 500;
    let inputs = json!({"repo": REPO, "issue_number": 77});
    let policy = json!({"allowed_repos": [REPO]});

    for (reboot, boundary, timeout_at_1100000) in
        [(false, 1_200_000, 100_000), (true, 1_334_075, 120_000)]
    {
        let store_path = dir.path().join(format!("store-wall-{reboot}.sqlite"));
        let mut store = Store::create(&store_path).unwrap();
        let run = admit_run(
            &mut store, &fixture, &trust, &program, "watch_pr", "run-wall", &inputs, &policy, &pin,
        );
        let initial = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
        let out = program
            .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &initial)
            .unwrap();
        assert!(matches!(out, Outcome::WaitingMonitor(w) if w.poll_count == 1));
        drop(store);

        for (offset, timeout) in [
            (1_100_000, Some(timeout_at_1100000)),
            (boundary - 1, Some(1)),
            (boundary, None),
            (boundary + 1, None),
        ] {
            let mut store = Store::open(&store_path).unwrap();
            let host = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
            if reboot {
                host.reboot(&format!("boot-at-{offset}"), offset);
            } else {
                host.advance_ms(u64::try_from(offset).unwrap());
                // A wall-clock step does not consume the sleep-aware boot allowance.
                host.utc_offset_ms.fetch_add(30_000, Ordering::SeqCst);
            }
            let result = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
            if let Some(timeout) = timeout {
                let poll = if offset == 1_100_000 { 1 } else { 2 };
                assert!(
                    matches!(result.unwrap(), Outcome::WaitingMonitor(w) if w.poll_count == poll + 1)
                );
                assert_eq!(
                    host.watch.call_frames(),
                    [format!("fk1:issue_watch#poll@{poll}")]
                );
                assert_eq!(
                    *host.watch.timeouts.lock().unwrap(),
                    [Duration::from_millis(timeout)]
                );
            } else {
                assert!(matches!(result, Err(ReduceError::Deadline)));
                assert!(host.watch.call_frames().is_empty());
            }
            assert!(host.notify.call_frames().is_empty());
        }

        // After the observed deadline, reopen with a clock that would have been
        // within the original allowance on either boot path.
        let mut store = Store::open(&store_path).unwrap();
        let rolled_back = MonitorHost::new(&trust, &pin, vec![], vec![]);
        if reboot {
            rolled_back.reboot("boot-after-wall-expiry", 1_100_000);
        } else {
            rolled_back.advance_ms(1_100_000);
        }
        assert!(matches!(
            program.execute(
                &mut store,
                &run.run_id,
                &inputs,
                &policy,
                &pin,
                &rolled_back
            ),
            Err(ReduceError::Deadline)
        ));
        assert!(rolled_back.watch.call_frames().is_empty());
        assert!(rolled_back.notify.call_frames().is_empty());
        eprintln!(
            "wall deadline reboot={reboot} offset_ms=1100000 watch_timeout_ms={timeout_at_1100000} boundary_ms={boundary} before=one_poll_at_1ms exact=deadline after=deadline rollback_after_reopen=deadline"
        );
    }
}

#[test]
fn pending_monitor_carries_wall_time_already_spent_across_reboots() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(
        dir.path(),
        &ON_DIFF_SOURCE.replace("timeout: 1m", "timeout: 2m"),
    );
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 77});
    let policy = json!({"allowed_repos": [REPO]});
    let path = dir.path().join("store-wall-reboots.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-wall-reboots",
        &inputs,
        &policy,
        &pin,
    );
    let initial = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("v0"))],
        vec![],
    );
    let execute = |store: &mut Store, host: &MonitorHost<'_>| {
        program.execute(store, &run.run_id, &inputs, &policy, &pin, host)
    };
    assert!(matches!(
        execute(&mut store, &initial).unwrap(),
        Outcome::WaitingMonitor(_)
    ));
    initial.advance_ms(1_100_000);
    let pending = execute(&mut store, &initial).unwrap();
    let Outcome::WaitingMonitor(wait) = &pending else {
        panic!("expected a pending monitor");
    };
    assert_eq!(wait.poll_count, 2);
    assert_eq!(
        initial.watch.timeouts.lock().unwrap().last(),
        Some(&Duration::from_millis(100_000))
    );
    let due_offset = wait.next_poll_at.next_poll_utc_ms - NOW_MS + 1;
    drop(store);

    let reboot = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    reboot.reboot("reboot-wall-1", 1_100_000);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(execute(&mut store, &reboot).unwrap(), pending);
    assert!(reboot.watch.call_frames().is_empty());
    drop(store);

    reboot.boot_ms.store(99_999, Ordering::SeqCst);
    reboot.utc_offset_ms.store(due_offset, Ordering::SeqCst);
    let mut store = Store::open(&path).unwrap();
    let before = execute(&mut store, &reboot).unwrap();
    let Outcome::WaitingMonitor(before_wait) = before else {
        panic!("expected a pending monitor");
    };
    assert_eq!(before_wait.poll_count, 3);
    assert_eq!(reboot.watch.call_frames(), ["fk1:issue_watch#poll@2"]);
    assert_eq!(
        *reboot.watch.timeouts.lock().unwrap(),
        [Duration::from_millis(1)]
    );
    assert!(reboot.notify.call_frames().is_empty());
    drop(store);

    for (boot, uptime, utc_offset) in [
        ("reboot-wall-2", 1, -1),
        ("reboot-wall-2", 2, -1),
        (
            "reboot-wall-3",
            0,
            before_wait.next_poll_at.next_poll_utc_ms - NOW_MS + 1,
        ),
    ] {
        let mut store = Store::open(&path).unwrap();
        let expired = MonitorHost::new(&trust, &pin, vec![], vec![]);
        expired.reboot(boot, utc_offset);
        expired.boot_ms.store(uptime, Ordering::SeqCst);
        assert!(matches!(
            execute(&mut store, &expired),
            Err(ReduceError::Deadline)
        ));
        assert!(expired.watch.call_frames().is_empty());
        assert!(expired.notify.call_frames().is_empty());
        assert_eq!(
            store
                .monitor_epoch(&run.run_id, &wait.frame_key)
                .unwrap()
                .unwrap()
                .poll_count,
            3
        );
    }
    eprintln!(
        "durable wall elapsed_ms=1100000 remaining_ms=100000 after_reopen=waiting before_expiry_watch_timeout_ms=1 next_reboot=deadline after_boundary=deadline due_after_second_reboot=deadline"
    );
}

#[test]
fn pending_monitor_refuses_invalid_clocks_and_expired_signed_trust_after_reboot() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust = VerifiedTrust::verify(
        &fixture.document_with_expiry("watch_pr", "2026-11-30T00:55:05Z"),
        &fixture.anchor(),
        NOW_MS,
    )
    .unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 77});
    let policy = json!({"allowed_repos": [REPO]});
    let store_path = dir.path().join("store-guardrails.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-guardrails",
        &inputs,
        &policy,
        &pin,
    );
    let initial = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("v0"))], vec![]);
    let out = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &initial)
        .unwrap();
    let Outcome::WaitingMonitor(wait) = out else {
        panic!("expected a pending monitor");
    };
    drop(store);

    for (boot, offset, lower) in [
        ("", 0, None),
        ("boot-negative", 0, Some(-1)),
        ("boot-inverted", 0, Some(NOW_MS + 1)),
        ("boot-overflow", i64::MAX - NOW_MS, None),
        ("boot-expired", 100_000, None),
        ("boot-rollback-expired", 11_119, None),
    ] {
        let mut store = Store::open(&store_path).unwrap();
        let mut host = MonitorHost::new(&trust, &pin, vec![], vec![]);
        host.reboot(boot, offset);
        host.utc_lower_override = lower;
        let result = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
        if boot.ends_with("-expired") {
            // The first upper bound expires trust. A later boot's lower upper bound
            // cannot revive it even when the original cadence is due.
            assert!(matches!(
                result,
                Err(ReduceError::Approval(approval::Error::Trust(
                    "trust expired"
                )))
            ));
        } else {
            assert!(matches!(result, Err(ReduceError::Deadline)));
        }
        assert!(host.watch.call_frames().is_empty());
        assert!(host.notify.call_frames().is_empty());
        let epoch = store
            .monitor_epoch(&run.run_id, &wait.frame_key)
            .unwrap()
            .unwrap();
        assert_eq!(epoch.poll_count, 1);
        assert_eq!(epoch.next_poll_at, Some(wait.next_poll_at.clone()));
    }
    eprintln!(
        "signed trust expires at UTC offset 105000 with conservative upper bound from offset 100000; reopened boot at due offset 11119 still refused"
    );
}

#[test]
fn retention_cursor_advances_across_polls_and_fails_on_stale_gap() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let source = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github

workflow watch_pr {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits {
    max_active_wall: 10m
    max_wall: 20m
  }
  monitor issue_watch {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 10s)
    mode: on_diff
    every: 10s
    max_polls: 5
    max_events: 2
    until: ev.title == "ready"
    on_exhaust: escalate("exhausted")
  }
  outputs { done: true }
}
"#;
    let program = compile_program(dir.path(), source);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 88});
    let policy = json!({"allowed_repos": [REPO]});
    let mut store = Store::create(dir.path().join("store-cursor.sqlite")).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-cursor-fresh",
        &inputs,
        &policy,
        &pin,
    );

    // Active bound = 10s, 2*every = 20s -> inflated ~33.4s + c_op 1s = 34.4s.
    // With 10s gap between polls: span ~44.4s + err_remote(5%) ~46.7s < 55s min_retention_ms!
    // After 5 polls (total age from creation = 50s + 34.4s = 84.4s > 55s!), it MUST still succeed
    // because cursor_utc_ms advances on every durable poll!
    let contract = ClockContract {
        max_clock_rate_error_ppm: 50_000,
        max_skew_ms: 500,
        worst_accept_delay_ms: 250,
        timestamp_granularity_ms: 250,
        min_retention_ms: 55_000,
    };
    let mut host = MonitorHost::new(
        &trust,
        &pin,
        vec![
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
            Ok(issue_payload("v0")),
            Ok(issue_payload("ready")),
        ],
        vec![],
    );
    host.contract = Some(contract);

    for poll in 0..5u64 {
        let out = program
            .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
            .unwrap();
        assert!(matches!(out, Outcome::WaitingMonitor(w) if w.poll_count == poll + 1));
        host.advance_ms(10_000);
    }
    // Total elapsed from monitor creation is now 50s, well past min_retention_ms when combined
    // with active_bound + 2*every, yet gap since poll 4 cursor is only 10s -> succeeds!
    let out_final = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert_eq!(out_final, Outcome::Succeeded(json!({"done": true})));

    // Now verify that a STALE gap exceeding min_retention_ms since the last poll still fails closed!
    let mut store_stale = Store::create(dir.path().join("store-stale.sqlite")).unwrap();
    let run_stale = admit_run(
        &mut store_stale,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-cursor-stale",
        &inputs,
        &policy,
        &pin,
    );
    let mut host_stale = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("v0"))],
        vec![],
    );
    host_stale.contract = Some(contract);
    let out0 = program
        .execute(
            &mut store_stale,
            &run_stale.run_id,
            &inputs,
            &policy,
            &pin,
            &host_stale,
        )
        .unwrap();
    assert!(matches!(out0, Outcome::WaitingMonitor(w) if w.poll_count == 1));
    // Stall for 30s (> remaining retention budget of ~20s) -> must fail closed with Deadline!
    host_stale.advance_ms(30_000);
    let err = program
        .execute(
            &mut store_stale,
            &run_stale.run_id,
            &inputs,
            &policy,
            &pin,
            &host_stale,
        )
        .unwrap_err();
    assert!(matches!(err, ReduceError::Deadline));
}

#[test]
fn approval_freshness_rejects_expiry_between_raw_utc_and_conservative_utc_hi() {
    check_approval_expiry(false, ApprovalResume::OnResume);
}

#[test]
fn decision_expiring_between_clock_samples_finishes_teardown() {
    check_approval_expiry(false, ApprovalResume::DuringResponse);
}

#[test]
fn structural_decision_expiring_during_host_response_is_cancelled() {
    check_approval_expiry(true, ApprovalResume::DuringResponse);
}

#[test]
fn decision_waits_and_replays_with_union_bytes_and_size_bindings() {
    check_approval_expiry(true, ApprovalResume::TypedBindings);
}

#[test]
fn revoked_approver_does_not_mask_decision_expiry() {
    for structural in [true, false] {
        check_approval_expiry(
            structural,
            ApprovalResume::Revoked {
                advance_ms: 100_000,
                expected: Outcome::Cancelled("decide_expired".into()),
            },
        );
    }
}

#[test]
fn revoked_approver_escalates_before_decision_expiry() {
    for structural in [true, false] {
        check_approval_expiry(
            structural,
            ApprovalResume::Revoked {
                advance_ms: 1,
                expected: Outcome::Escalated("decide_unsatisfiable_escalated".into()),
            },
        );
    }
}

#[test]
fn endorsement_consumed_while_the_host_is_asked_is_reconciled() {
    check_approval_expiry(false, ApprovalResume::ConcurrentEndorsement);
}

#[test]
fn structural_response_replays_consumption_committed_during_the_callback() {
    check_approval_expiry(true, ApprovalResume::ConcurrentEndorsement);
}

#[test]
fn decision_response_replays_expiry_committed_during_the_callback() {
    check_approval_expiry(
        false,
        ApprovalResume::ConcurrentExpiry {
            at_consumer: false,
            changed_choice: false,
        },
    );
}

#[test]
fn verified_decision_replays_only_a_competing_expiry_checkpoint() {
    for reason in ["decide_expired", "other_cancellation"] {
        check_approval_expiry(false, ApprovalResume::ConcurrentCheckpoint(reason));
    }
}

#[test]
fn call_replays_expiry_committed_during_the_endorsement_callback() {
    check_approval_expiry(
        false,
        ApprovalResume::ConcurrentExpiry {
            at_consumer: true,
            changed_choice: false,
        },
    );
}

#[test]
fn call_replays_expiry_before_checking_a_different_endorsement_choice() {
    check_approval_expiry(
        false,
        ApprovalResume::ConcurrentExpiry {
            at_consumer: true,
            changed_choice: true,
        },
    );
}

#[test]
fn an_uncheckpointed_effect_denial_requires_a_fresh_receipt() {
    check_approval_expiry(false, ApprovalResume::UncheckpointedDenial);
}

#[test]
fn decision_expiry_restores_completed_request_hook_registrations() {
    check_approval_expiry(false, ApprovalResume::HookRegistrations);
}

#[test]
fn revoked_approver_does_not_mask_decision_binding_error() {
    check_approval_expiry(false, ApprovalResume::MismatchedSpec);
}

#[test]
fn expired_approval_refuses_a_changed_consumer() {
    check_approval_expiry(false, ApprovalResume::MismatchedConsumer);
}

enum ApprovalResume {
    OnResume,
    DuringResponse,
    TypedBindings,
    Revoked {
        advance_ms: u64,
        expected: Outcome,
    },
    MismatchedSpec,
    MismatchedConsumer,
    ConcurrentEndorsement,
    ConcurrentExpiry {
        at_consumer: bool,
        changed_choice: bool,
    },
    ConcurrentCheckpoint(&'static str),
    UncheckpointedDenial,
    HookRegistrations,
}

fn check_approval_expiry(structural: bool, resume: ApprovalResume) {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let bob = SigningKey::from_bytes(&[33; 32]);
    let bob_principal = "principal:bob@example.test";
    let body = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"

[principals."{ALICE}"]
pubkey = "{}"

[principals."{bob_principal}"]
pubkey = "{}"

[owners]
maintainers = ["{ALICE}", "{bob_principal}"]

[identity_directory]

[requester_delegates]

[packages."@af/git@1"]
allowed_ops = ["tag"]
allowed_effect_classes = ["reconcilable_mutation"]
protected_paths = []

[packages."@std/notify@1"]
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]
protected_paths = []

[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]
protected_paths = []

[workflows.gated_tag]
repositories = ["{REPO}"]
allowed_ops = ["@af/git@1.tag@1", "{NOTIFY_OP}", "@std/control@1.decide@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
        pubkey(&fixture.alice),
        pubkey(&bob),
    );
    let bytes = VerifiedTrust::signing_bytes(&body).unwrap();
    let root_sig = sign_proof("root", &fixture.root, &bytes);
    let admin_sig = sign_proof("admin", &fixture.admin, &bytes);
    let trust_doc = format!(
        r#"root_signatures = [{{ signer = "root", signature = "{}" }}]
policy_admin_signatures = [{{ signer = "admin", signature = "{}" }}]
{body}"#,
        root_sig.signature, admin_sig.signature
    );
    let trust = VerifiedTrust::verify(&trust_doc, &fixture.anchor(), NOW_MS).unwrap();

    let source = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow gated_tag {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    target_sha: git.Sha
  }
  limits {
    max_active_wall: 10m
    max_wall: 20m
  }
  hook drained on_drain() for gated_tag {
    let drain_witness = true
  }
  obligation finish(on: always) {
    step finish_notice = call notify.send@1(
      recipient: policy.maintainers, message: "obligation", timeout: 30s
    )
  }
  cleanup(on: always) {
    let cleanup_witness = true
  }
  hook failed on_error(target: gate) for gated_tag { let marker = "handled" }
  step gate = decide(
    choice: ["approve", "reject"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    expires: 105s,
    bind: [in.repo, in.target_sha]
  )
  require gate is "approve" else cancel("declined")
  step tag = call git.tag@1(
    repo: in.repo,
    sha: in.target_sha,
    endorse_with: gate,
    timeout: 30s
  )
  outputs { done: true }
}
"#;
    let source = if structural {
        let (before_tag, _) = source.split_once("  step tag =").unwrap();
        format!("{before_tag}  outputs {{ done: true }}\n}}\n")
    } else {
        source.to_owned()
    };
    let source = if matches!(resume, ApprovalResume::TypedBindings) {
        source
            .replace("    target_sha: git.Sha", "    target_sha: git.Sha\n    selected: Int | Text\n    data: Bytes\n    length: Size")
            .replace("bind: [in.repo, in.target_sha]", "bind: [in.selected, in.data, in.length]")
    } else {
        source
    };
    let hook_registrations = matches!(resume, ApprovalResume::HookRegistrations);
    let source = if hook_registrations {
        source.replace(
            "  step gate = decide(",
            r#"  hook requested on_decision_requested(target: gate) for gated_tag {
    step request_notice = call notify.send@1(recipient: policy.maintainers, message: "requested", timeout: 30s)
    obligation after_request(on: always) {
      let witness = true
    }
  }
  step gate = decide("#,
        )
    } else {
        source
    };
    let program = compile_program(dir.path(), &source);
    let mut pin = default_pin(100_500);
    pin.operations.insert(
        "@af/git@1.tag@1".into(),
        OperationPin {
            adapter_digest: digest_of('c'),
            authority_instance_id: "auth-git-tag".into(),
            kind: DispatchKind::RemoteMutation,
            ceiling: Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        },
    );
    let mut inputs = json!({"repo": REPO, "target_sha": "a".repeat(40)});
    if matches!(resume, ApprovalResume::TypedBindings) {
        inputs["selected"] = json!(7);
        inputs["data"] = json!("AQI");
        inputs["length"] = json!(2);
    }
    let policy = json!({"allowed_repos": [REPO], "maintainers": [ALICE, bob_principal]});
    let store_path = dir.path().join("store-approval.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let path_to = |name: &str| {
        program
            .ir()
            .opcodes
            .iter()
            .find(|op| op.path.rsplit('/').next() == Some(name))
            .unwrap()
            .path
            .as_str()
    };
    let obligation_frame = FrameKey::new("fk1:finish").unwrap();
    let cleanup_frame = FrameKey::new(format!("fk1:{}", path_to("cleanup_witness"))).unwrap();
    let cases: &[(&str, bool, bool)] = match &resume {
        ApprovalResume::DuringResponse if structural => &[
            ("run-expiry-between-samples", false, true),
            ("run-expiry-during-empty-decision", false, false),
        ],
        ApprovalResume::DuringResponse => &[
            ("run-expiry-between-samples", false, true),
            ("run-expiry-during-empty-decision", false, false),
            ("run-expiry-during-empty-endorsement", true, false),
        ],
        ApprovalResume::OnResume => &[
            ("run-approval-slew", false, true),
            ("run-expired-consumer-no-response", true, false),
            ("run-expired-consumer-with-response", true, true),
        ],
        ApprovalResume::Revoked { .. } => &[("run-revoked-approver", false, false)],
        ApprovalResume::TypedBindings => &[("run-typed-bindings", false, false)],
        ApprovalResume::MismatchedSpec => &[("run-mismatched-spec", false, false)],
        ApprovalResume::MismatchedConsumer => &[
            ("run-mismatched-consumer-no-response", false, false),
            ("run-mismatched-consumer-with-response", false, true),
        ],
        ApprovalResume::ConcurrentEndorsement if structural => {
            &[("run-concurrent-structural", false, true)]
        }
        ApprovalResume::ConcurrentEndorsement => &[("run-concurrent-endorsement", true, false)],
        ApprovalResume::ConcurrentExpiry {
            at_consumer: false, ..
        } => &[("run-race-decision-expiry", false, true)],
        ApprovalResume::ConcurrentExpiry {
            at_consumer: true,
            changed_choice: true,
        } => &[("run-race-call-expiry-different-choice", true, true)],
        ApprovalResume::ConcurrentExpiry {
            at_consumer: true,
            changed_choice: false,
        } => &[
            ("run-race-call-expiry-without-response", true, false),
            ("run-race-call-expiry-with-response", true, true),
        ],
        ApprovalResume::ConcurrentCheckpoint(_) => &[("run-race-checkpoint", false, true)],
        ApprovalResume::UncheckpointedDenial => &[("run-expired-denial", false, false)],
        ApprovalResume::HookRegistrations => &[("run-expired-hook", false, false)],
    };
    for &(run_id, checkpoint_choice, supply_response) in cases {
        let run = admit_run(
            &mut store,
            &fixture,
            &trust,
            &program,
            "gated_tag",
            run_id,
            &inputs,
            &policy,
            &pin,
        );
        let execute = |store: &mut Store, host: &MonitorHost<'_>| {
            program.execute(store, &run.run_id, &inputs, &policy, &pin, host)
        };
        let mismatched_consumer = matches!(resume, ApprovalResume::MismatchedConsumer);
        let key = if mismatched_consumer || matches!(resume, ApprovalResume::MismatchedSpec) {
            let prepared = approval::prepare(
                &mut store,
                &approval::DecisionSpec {
                    run_id: run.run_id.clone(),
                    frame: FrameKey::new(format!("fk1:{}", path_to("gate"))).unwrap(),
                    step_id: "gate".into(),
                    expires_at_ms: NOW_MS + 105_000,
                    choices: BTreeSet::from(["approve".into(), "reject".into()]),
                    authorized_choices: BTreeSet::from(["approve".into()]),
                    quorum: approval::Quorum {
                        group: "maintainers".into(),
                        k: 1,
                    },
                    require_groups: BTreeSet::new(),
                    all_of_groups: BTreeSet::new(),
                    exclude_principals: BTreeSet::new(),
                    prompt_digest: digest_of('1'),
                    consumer: approval::Consumer {
                        frame: FrameKey::new(format!("fk1:{}", path_to("tag"))).unwrap(),
                        op_id: "@af/git@1.tag@1".into(),
                        args: if mismatched_consumer {
                            BTreeMap::from([
                                ("repo".into(), approval::Bindable::Text(REPO.into())),
                                ("sha".into(), approval::Bindable::Text("b".repeat(40))),
                            ])
                        } else {
                            BTreeMap::new()
                        },
                        git: None,
                        memory_snapshots: Vec::new(),
                    },
                },
                &approval::Admission {
                    trust: &trust,
                    revoked: &BTreeSet::new(),
                    now_ms: NOW_MS,
                },
            )
            .unwrap();
            if !mismatched_consumer {
                let mut host = MonitorHost::new(&trust, &pin, vec![], vec![]);
                host.revoked_principals.insert(bob_principal.into());
                host.advance_ms(100_000);
                assert!(matches!(
                    execute(&mut store, &host),
                    Err(ReduceError::Approval(approval::Error::Binding))
                ));
                continue;
            }
            // Restore the approved choice so replay reaches the consumer.
            let key = prepared.key().unwrap();
            let checkpoint = json!({
                "schema": "afl/structural-checkpoint@7",
                "control": {
                    "transition": "bind",
                    "value": {"choice": "approve", "$nonce": key.nonce}
                }
            });
            store
                .record_checkpoint(
                    run_id,
                    &key.frame,
                    &serde_json::to_vec(&checkpoint).unwrap(),
                )
                .unwrap();
            key
        } else {
            let notifications = if hook_registrations {
                vec![Ok(json!({}))]
            } else {
                vec![]
            };
            let host = MonitorHost::new(&trust, &pin, vec![], notifications);
            let Outcome::Waiting(key) = execute(&mut store, &host).unwrap() else {
                panic!("expected a waiting decision");
            };
            // Waiting is not a failure: neither the start nor a repeated execution fires `on_error`.
            assert!(
                matches!(execute(&mut store, &host).unwrap(), Outcome::Waiting(same) if same == key)
            );
            let error_hook = FrameKey::new("fk1:gate/$on_error/$hook/failed/marker").unwrap();
            assert!(store.checkpoint(run_id, &error_hook).unwrap().is_none());
            if hook_registrations {
                let notice = format!("{}/$hook/{}", key.frame.as_str(), path_to("request_notice"));
                assert_eq!(host.notify.call_frames(), [notice]);
            }
            key
        };
        if hook_registrations {
            let obligation = FrameKey::new(format!(
                "{}/$hook/{}",
                key.frame.as_str(),
                path_to("after_request")
            ))
            .unwrap();
            assert_eq!(
                store.obligation_settled(run_id, &obligation).unwrap(),
                Some(false)
            );
            let mut resumed = Store::open(&store_path).unwrap();
            let host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
            host.advance_ms(100_000);
            assert_eq!(
                execute(&mut resumed, &host).unwrap(),
                Outcome::Cancelled("decide_expired".into())
            );
            assert_eq!(
                host.notify.call_frames(),
                [format!("fk1:{}", path_to("finish_notice"))]
            );
            assert_eq!(
                resumed.obligation_settled(run_id, &obligation).unwrap(),
                Some(true)
            );
            continue;
        }
        if let ApprovalResume::Revoked {
            advance_ms,
            expected,
        } = &resume
        {
            let mut host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
            host.revoked_principals.insert(bob_principal.into());
            host.advance_ms(*advance_ms);
            assert_eq!(&execute(&mut store, &host).unwrap(), expected);
            assert_eq!(
                host.notify.call_frames(),
                [format!("fk1:{}", path_to("finish_notice"))]
            );
            continue;
        }
        let (prepared, _) = approval::inspect(&store, &key).unwrap();
        if matches!(resume, ApprovalResume::TypedBindings) {
            let signed = String::from_utf8(prepared.signing_bytes("approve").unwrap()).unwrap();
            assert!(
                signed.contains(
                    r#"\"bindings\":[{\"$b64u\":\"AQI\"},{\"$i64\":\"2\"},{\"$i64\":\"7\"}]"#
                ),
                "{signed}"
            );
            let mut reopened = Store::open(&store_path).unwrap();
            let host = MonitorHost::new(&trust, &pin, vec![], vec![]);
            assert_eq!(
                execute(&mut reopened, &host).unwrap(),
                Outcome::Waiting(key)
            );
            continue;
        }
        let respond = |choice: &str| {
            let signing_bytes = prepared.signing_bytes(choice).unwrap();
            DecisionResponse {
                choice: choice.into(),
                receipt: approval::SignedDecision {
                    schema: "afl/signed-decision@3".into(),
                    signatures: vec![sign_proof(bob_principal, &bob, &signing_bytes)],
                    canonical_preimage_jcs: String::from_utf8(signing_bytes).unwrap(),
                },
            }
        };
        if matches!(resume, ApprovalResume::UncheckpointedDenial) {
            let denial = respond("reject");
            let signed =
                af_contracts::canonical_json::canonicalize(&json!(denial.receipt)).unwrap();
            // The process stopped after `Store::deny_decision`, before the frame was written.
            let db = rusqlite::Connection::open(&store_path).unwrap();
            let denied = db
                .execute(
                    "UPDATE decisions SET revoked = 2, denial_receipt = ?1 WHERE nonce = ?2",
                    rusqlite::params![signed, key.nonce],
                )
                .unwrap();
            assert_eq!(denied, 1);
            assert_eq!(
                approval::inspect(&store, &key).unwrap().1,
                afl_engine::storage::DecisionStatus::Denied
            );
            let host = MonitorHost::new(&trust, &pin, vec![], vec![]);
            host.advance_ms(100_000);
            assert!(matches!(
                execute(&mut store, &host),
                Err(ReduceError::Approval(approval::Error::Expired))
            ));
            assert!(store.checkpoint(run_id, &key.frame).unwrap().is_none());
            continue;
        }
        let response = || respond("approve");
        if let ApprovalResume::ConcurrentCheckpoint(reason) = resume {
            let commit = || {
                // Install just the competing checkpoint so the pending response can
                // still verify and this attempt reaches the conflicting write.
                let checkpoint = json!({
                    "schema": "afl/structural-checkpoint@7",
                    "control": {"transition": "cancelled", "value": reason},
                });
                let bytes = serde_json::to_vec(&checkpoint).unwrap();
                Store::open(&store_path)
                    .unwrap()
                    .record_checkpoint(run_id, &key.frame, &bytes)
                    .unwrap();
            };
            let mut host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
            host.decision_hook = Some(&commit);
            *host.decision_response.lock().unwrap() = Some(response());
            let result = execute(&mut store, &host);
            if reason == "decide_expired" {
                assert_eq!(result.unwrap(), Outcome::Cancelled(reason.into()));
                assert_eq!(
                    store.obligation_settled(run_id, &obligation_frame).unwrap(),
                    Some(true)
                );
            } else {
                assert!(matches!(
                    result,
                    Err(ReduceError::Store(afl_engine::storage::Error::Conflict(
                        "checkpoint"
                    )))
                ));
            }
            continue;
        }
        if checkpoint_choice {
            let host = MonitorHost::new(&trust, &pin, vec![], vec![]);
            *host.decision_response.lock().unwrap() = Some(response());
            assert!(matches!(
                execute(&mut store, &host),
                Err(ReduceError::DecisionRequired(path)) if path == "gate"
            ));
        }
        if let ApprovalResume::ConcurrentExpiry {
            at_consumer,
            changed_choice,
        } = resume
        {
            if changed_choice {
                let host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
                *host.decision_response.lock().unwrap() = Some(respond("reject"));
                assert!(matches!(
                    execute(&mut store, &host),
                    Err(ReduceError::Invalid("decision choice changed"))
                ));
            }
            let expected = Outcome::Cancelled("decide_expired".into());
            let expire = || {
                let mut concurrent = Store::open(&store_path).unwrap();
                let host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
                host.advance_ms(100_000);
                assert_eq!(execute(&mut concurrent, &host).unwrap(), expected);
            };
            let mut host = MonitorHost::new(&trust, &pin, vec![], vec![]);
            host.decision_hook = Some(&expire);
            host.decision_advance_ms = 100_000;
            *host.decision_response.lock().unwrap() = supply_response.then(|| {
                let mut vote = if changed_choice {
                    respond("reject")
                } else {
                    response()
                };
                if !at_consumer {
                    // A settled decision must ignore the late answer before checking its binding.
                    vote.receipt.canonical_preimage_jcs.clear();
                }
                vote
            });
            assert_eq!(execute(&mut store, &host).unwrap(), expected);
            assert!(host.notify.call_frames().is_empty());
            assert_eq!(
                approval::inspect(&store, &key).unwrap().1,
                afl_engine::storage::DecisionStatus::Revoked
            );
            assert!(approval::inspect_receipt(&store, &key).unwrap().is_none());
            continue;
        }
        if matches!(resume, ApprovalResume::ConcurrentEndorsement) {
            if structural {
                let consume = || {
                    let mut concurrent_store = Store::open(&store_path).unwrap();
                    let vote = response();
                    let outcome = approval::apply_structural_decision(
                        &mut concurrent_store,
                        &key,
                        &vote.choice,
                        &vote.receipt,
                        &approval::Admission {
                            trust: &trust,
                            revoked: &BTreeSet::new(),
                            now_ms: prepared.expires_at_ms() - 1,
                        },
                    )
                    .unwrap();
                    assert!(matches!(outcome, approval::Outcome::Approved(_)));
                };
                let mut host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
                host.decision_hook = Some(&consume);
                host.decision_advance_ms = 100_000;
                *host.decision_response.lock().unwrap() = Some(response());
                assert_eq!(
                    execute(&mut store, &host).unwrap(),
                    Outcome::Succeeded(json!({"done": true}))
                );
                continue;
            }
            let tag_frame = format!("fk1:{}", path_to("tag"));
            let consume = || {
                let mut concurrent_store = Store::open(&store_path).unwrap();
                let host = MonitorHost::new(
                    &trust,
                    &pin,
                    vec![],
                    vec![Err(ReduceError::Invalid("tag dispatch interrupted"))],
                );
                *host.decision_response.lock().unwrap() = Some(response());
                let sent = execute(&mut concurrent_store, &host);
                assert!(
                    matches!(
                        &sent,
                        Err(ReduceError::UncertainDispatch { frame, .. }) if *frame == tag_frame
                    ),
                    "{sent:?}"
                );
            };
            let mut host = MonitorHost::new(
                &trust,
                &pin,
                vec![],
                vec![Err(ReduceError::Invalid("tag reconciliation interrupted"))],
            );
            host.decision_hook = Some(&consume);
            host.decision_advance_ms = 100_000;
            let asked = execute(&mut store, &host);
            assert!(
                matches!(&asked, Err(ReduceError::DecisionRequired(path)) if path == path_to("gate")),
                "{asked:?}"
            );
            assert!(host.notify.call_frames().is_empty());
            host.decision_hook = None;
            assert!(matches!(
                execute(&mut store, &host),
                Err(ReduceError::UncertainDispatch { frame, .. }) if frame == tag_frame
            ));
            assert_eq!(
                host.notify.call_frames(),
                [format!("reconcile:{tag_frame}")]
            );
            continue;
        }
        let mut host = MonitorHost::new(
            &trust,
            &pin,
            vec![],
            vec![Err(ReduceError::Invalid("obligation interrupted"))],
        );
        // Conservative UTC has expired the decision while raw UTC is still inside its TTL.
        if matches!(resume, ApprovalResume::DuringResponse) {
            // Cross the deadline after preparation and before verification.
            host.decision_advance_ms = 100_000;
        } else {
            host.advance_ms(100_000);
        }
        *host.decision_response.lock().unwrap() = supply_response.then(response);
        let result = execute(&mut store, &host);
        if mismatched_consumer {
            assert!(
                matches!(
                    &result,
                    Err(ReduceError::Approval(approval::Error::Binding))
                ),
                "{result:?}"
            );
            assert!(host.notify.call_frames().is_empty());
            assert!(store.list_run_effects(run_id).unwrap().is_empty());
            continue;
        }
        assert!(matches!(
            result,
            Err(ReduceError::UncertainDispatch { frame, .. }) if frame == format!("fk1:{}", path_to("finish_notice"))
        ));
        assert!(store.checkpoint(run_id, &cleanup_frame).unwrap().is_none());
        assert_eq!(
            store.obligation_settled(run_id, &obligation_frame).unwrap(),
            Some(false)
        );
        let mut resumed = Store::open(&store_path).unwrap();
        let host = MonitorHost::new(&trust, &pin, vec![], vec![Ok(json!({}))]);
        host.advance_ms(100_000);
        assert_eq!(
            execute(&mut resumed, &host).unwrap(),
            Outcome::Cancelled("decide_expired".into())
        );
        assert_eq!(
            host.notify.call_frames(),
            [format!("reconcile:fk1:{}", path_to("finish_notice"))]
        );
        assert_eq!(
            resumed
                .obligation_settled(run_id, &obligation_frame)
                .unwrap(),
            Some(true)
        );
        assert!(
            resumed
                .checkpoint(run_id, &cleanup_frame)
                .unwrap()
                .is_some()
        );
        let drain_frame =
            FrameKey::new(format!("fk1:$drain/$hook/{}", path_to("drain_witness"))).unwrap();
        assert!(resumed.checkpoint(run_id, &drain_frame).unwrap().is_some());
        assert!(approval::inspect_receipt(&resumed, &key).unwrap().is_none());
        assert_eq!(
            approval::inspect(&resumed, &key).unwrap().1,
            afl_engine::storage::DecisionStatus::Revoked
        );
    }
}

#[test]
fn only_a_verified_refusal_of_a_call_ends_the_run() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("refusal"), &fixture.anchor(), NOW_MS).unwrap();
    let source = r#"afl 1
import "@std/notify@1" as notify

workflow refusal {
  limits { max_active_wall: 10m, max_wall: 20m }
  obligation finish(on: always) {
    let witness = true
  }
  step notice = call notify.send@1(recipient: policy.maintainers, message: "body", timeout: 30s)
  outputs { done: true }
}
"#;
    let program = compile_program(dir.path(), source);
    let pin = default_pin(100_500);
    let inputs = json!({});
    let policy = json!({"maintainers": [ALICE]});
    let obligation = FrameKey::new("fk1:finish").unwrap();
    let refused = |source| ReduceError::NotDispatched(Box::new(source));
    let mismatch = ReduceError::Invalid("stored patch does not match");
    let unavailable = ReduceError::HostUnavailable("stored patch".into());
    for (run_id, error, ends) in [
        ("run-refused", refused(mismatch), true),
        ("run-unavailable", refused(unavailable), false),
        ("run-unknown", ReduceError::Invalid("lost"), false),
    ] {
        let mut store = Store::create(dir.path().join(format!("{run_id}.sqlite"))).unwrap();
        let run = admit_run(
            &mut store, &fixture, &trust, &program, "refusal", run_id, &inputs, &policy, &pin,
        );
        // The second answer would confirm the call when a resume reconciles it.
        let host = MonitorHost::new(&trust, &pin, vec![], vec![Err(error), Ok(json!({}))]);
        let result = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
        assert_eq!(
            store.obligation_settled(run_id, &obligation).unwrap(),
            Some(ends)
        );
        if ends {
            assert!(
                matches!(
                    result,
                    Err(ReduceError::Invalid("stored patch does not match"))
                ),
                "{result:?}"
            );
            continue;
        }
        assert!(
            matches!(&result, Err(ReduceError::UncertainDispatch { frame, .. }) if frame == "fk1:notice"),
            "{result:?}"
        );
        assert_eq!(
            program
                .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
                .unwrap(),
            Outcome::Succeeded(json!({"done": true}))
        );
        assert_eq!(
            store.obligation_settled(run_id, &obligation).unwrap(),
            Some(true)
        );
    }
}

const INTERRUPTED_TEARDOWN_SOURCE: &str = r#"afl 1
import "@af/github@2" as github
import "@std/notify@1" as notify

workflow refusal {
  limits { max_active_wall: 10m, max_wall: 20m }
  obligation finish(on: error) {
    step notice = call notify.send@1(recipient: policy.maintainers, message: "obligation", timeout: 30s)
  }
  BODY
  outputs { done: true }
}
"#;

/// Fails the main body, interrupts its teardown, and resumes with a host that would accept the
/// failed step. The step must stay failed, untouched, while the teardown finishes.
fn check_failed_body_stays_failed(
    body: &str,
    frame: &str,
    refused_by_host: bool,
    watch: Vec<Result<Value>>,
    notify: Vec<Result<Value>>,
    recorded: bool,
) {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("refusal"), &fixture.anchor(), NOW_MS).unwrap();
    let source = INTERRUPTED_TEARDOWN_SOURCE.replace("BODY", body);
    let program = compile_program(dir.path(), &source);
    let pin = default_pin(100_500);
    let inputs = json!({});
    let policy = json!({"maintainers": [ALICE]});
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run_id = "run-failed-body";
    let run = admit_run(
        &mut store, &fixture, &trust, &program, "refusal", run_id, &inputs, &policy, &pin,
    );
    let obligation = FrameKey::new("fk1:finish").unwrap();
    let record = FrameKey::new("fk1:$teardown/$body").unwrap();

    let mut responses = notify;
    responses.push(Err(ReduceError::Invalid("obligation interrupted")));
    let host = MonitorHost::new(&trust, &pin, watch, responses);
    if refused_by_host {
        *host.fail_authorize_at.lock().unwrap() =
            Some(Box::leak(frame.to_owned().into_boxed_str()));
    }
    let interrupted = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
    assert!(
        matches!(&interrupted, Err(ReduceError::UncertainDispatch { frame, .. }) if frame == "fk1:finish/notice"),
        "{interrupted:?}"
    );
    assert_eq!(
        store.obligation_settled(run_id, &obligation).unwrap(),
        Some(false)
    );
    assert_eq!(
        store.checkpoint(run_id, &record).unwrap().is_some(),
        recorded
    );
    drop(store);

    // Any call at the failed step would now succeed.
    let mut store = Store::open(&path).unwrap();
    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("ready"))],
        vec![Ok(json!({})), Ok(json!({}))],
    );
    let error = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap_err();
    assert_eq!(host.watch.call_frames(), Vec::<String>::new());
    assert_eq!(
        host.notify.call_frames(),
        ["reconcile:fk1:finish/notice"],
        "{error:?}"
    );
    assert_eq!(
        store.obligation_settled(run_id, &obligation).unwrap(),
        Some(true)
    );
    assert_eq!(
        matches!(&error, ReduceError::TeardownFailure { frame: failed, .. } if failed.as_str() == frame),
        recorded,
        "{error:?}"
    );
}

fn refused_body() -> Result<Value> {
    Err(ReduceError::NotDispatched(Box::new(ReduceError::Invalid(
        "body refused",
    ))))
}

const BODY_NOTICE: &str = r#"step body_notice = call notify.send@1(recipient: policy.maintainers, message: "body", timeout: 30s)"#;

#[test]
fn an_unauthorized_main_call_is_not_dispatched_after_an_interrupted_teardown() {
    check_failed_body_stays_failed(BODY_NOTICE, "fk1:body_notice", true, vec![], vec![], true);
}

#[test]
fn a_refused_main_call_is_not_repeated_after_an_interrupted_teardown() {
    check_failed_body_stays_failed(
        BODY_NOTICE,
        "fk1:body_notice",
        false,
        vec![],
        vec![refused_body()],
        true,
    );
}

#[test]
fn a_refused_suspend_wait_does_not_suspend_after_an_interrupted_teardown() {
    check_failed_body_stays_failed(
        r#"step body_notice = call notify.send@1(recipient: policy.maintainers, message: "body", execution_mode: "suspend_wait", suspend_timeout: 5m, timeout: 30s)"#,
        "fk1:body_notice",
        false,
        vec![],
        vec![refused_body()],
        true,
    );
}

#[test]
fn a_refused_monitor_poll_is_not_repeated_after_an_interrupted_teardown() {
    check_failed_body_stays_failed(
        r#"monitor issue_watch {
    watch: github.fetch_issue@2(repo: "org/app", issue_number: 42, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 2
    until: ev.title == "ready"
    on_exhaust: escalate("issue never became ready")
    on_event(ev) { let seen = ev.title }
  }"#,
        "fk1:issue_watch#poll@0",
        false,
        vec![refused_body()],
        vec![],
        true,
    );
}

#[test]
fn a_refused_monitor_poll_stays_failed_when_a_reboot_delays_the_next_poll() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("refusal"), &fixture.anchor(), NOW_MS).unwrap();
    let source = INTERRUPTED_TEARDOWN_SOURCE.replace(
        "BODY",
        r#"monitor issue_watch {
    watch: github.fetch_issue@2(repo: "org/app", issue_number: 42, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 2
    until: ev.title == "ready"
    on_exhaust: escalate("issue never became ready")
    on_event(ev) { let seen = ev.title }
  }"#,
    );
    let program = compile_program(dir.path(), &source);
    let pin = default_pin(100_500);
    let inputs = json!({});
    let policy = json!({"maintainers": [ALICE]});
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let run_id = "run-failed-poll-reboot";
    let run = admit_run(
        &mut store, &fixture, &trust, &program, "refusal", run_id, &inputs, &policy, &pin,
    );
    // The third watch answer would let the failed poll succeed.
    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![
            Ok(issue_payload("open")),
            refused_body(),
            Ok(issue_payload("ready")),
        ],
        vec![
            Err(ReduceError::Invalid("obligation interrupted")),
            Ok(json!({})),
        ],
    );
    let waiting = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert!(
        matches!(&waiting, Outcome::WaitingMonitor(wait) if wait.poll_count == 1),
        "{waiting:?}"
    );

    // The same boot passes the monotonic schedule and reaches the refused poll.
    host.advance_ms(10_000);
    let interrupted = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
    assert!(
        matches!(&interrupted, Err(ReduceError::UncertainDispatch { frame, .. }) if frame == "fk1:finish/notice"),
        "{interrupted:?}"
    );
    let watched = host.watch.call_frames();
    assert_eq!(watched.len(), 2, "{watched:?}");

    // The new boot has only the later UTC schedule, by which this poll is not due yet.
    host.reboot("boot-2", 10_000);
    let error = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap_err();
    assert!(
        matches!(&error, ReduceError::TeardownFailure { frame, .. } if frame.as_str() == "fk1:issue_watch#poll@1"),
        "{error:?}"
    );
    assert_eq!(host.watch.call_frames(), watched);
    assert_eq!(
        store
            .obligation_settled(run_id, &FrameKey::new("fk1:finish").unwrap())
            .unwrap(),
        Some(true)
    );
}

#[test]
fn a_failed_expression_fails_again_without_a_record() {
    check_failed_body_stays_failed(
        "let large = 9223372036854775807\n  let overflow = large + 1",
        "fk1:overflow",
        false,
        vec![],
        vec![],
        false,
    );
}

#[test]
fn an_unconfirmed_obligation_reconcile_can_resume() {
    check_unconfirmed_obligation(&[
        "dispatch interrupted",
        "reconcile interrupted",
        "typed operation value",
    ]);
}

#[test]
fn invalid_first_obligation_result_can_be_reconciled() {
    check_unconfirmed_obligation(&["typed operation value"]);
}

fn check_unconfirmed_obligation(failures: &[&'static str]) {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("teardown"), &fixture.anchor(), NOW_MS).unwrap();
    let source = r#"afl 1
import "@std/notify@1" as notify

workflow teardown {
  limits { max_active_wall: 10m, max_wall: 20m }
  obligation finish(on: always) {
    step notice = call notify.send@1(recipient: policy.maintainers, message: "obligation", timeout: 30s)
  }
  cleanup(on: always) {
    let cleanup_witness = true
  }
  outputs { done: true }
}
"#;
    let program = compile_program(dir.path(), source);
    let pin = default_pin(100_500);
    let inputs = json!({});
    let policy = json!({"maintainers": [ALICE]});
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "teardown",
        "run-teardown",
        &inputs,
        &policy,
        &pin,
    );
    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![],
        failures
            .iter()
            .map(|&failure| match failure {
                "typed operation value" => Ok(json!(false)),
                _ => Err(ReduceError::Invalid(failure)),
            })
            .chain(std::iter::once(Ok(json!({}))))
            .collect(),
    );
    let execute =
        |store: &mut Store| program.execute(store, &run.run_id, &inputs, &policy, &pin, &host);
    let cleanup = program
        .ir()
        .opcodes
        .iter()
        .find(|op| op.path.ends_with("/cleanup_witness"))
        .unwrap();
    let cleanup_frame = FrameKey::new(format!("fk1:{}", cleanup.path)).unwrap();
    for &expected in failures {
        assert!(matches!(
            execute(&mut store),
            Err(ReduceError::UncertainDispatch { frame, source })
                if frame == "fk1:finish/notice"
                    && matches!(source.as_ref(), ReduceError::Invalid(reason) if *reason == expected)
        ));
        assert!(matches!(
            store.list_run_effects(&run.run_id).unwrap().as_slice(),
            [effect] if effect.state == EffectState::Ambiguous
        ));
        assert!(
            store
                .checkpoint(&run.run_id, &cleanup_frame)
                .unwrap()
                .is_none()
        );
    }
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        execute(&mut store).unwrap(),
        Outcome::Succeeded(json!({"done": true}))
    );
    assert_eq!(
        host.notify.call_frames(),
        std::iter::once("fk1:finish/notice")
            .chain(std::iter::repeat_n(
                "reconcile:fk1:finish/notice",
                failures.len(),
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        store
            .obligation_settled(&run.run_id, &FrameKey::new("fk1:finish").unwrap())
            .unwrap(),
        Some(true)
    );
    assert!(
        store
            .checkpoint(&run.run_id, &cleanup_frame)
            .unwrap()
            .is_some()
    );
}

#[test]
fn interrupted_cleanup_keeps_the_earlier_obligation_failure() {
    check_interrupted_teardown(false, false);
}

#[test]
fn interrupted_teardown_restores_registrations_from_the_failed_obligation() {
    check_interrupted_teardown(true, false);
}

#[test]
fn interrupted_teardown_keeps_both_trapped_obligations() {
    check_interrupted_teardown(true, true);
}

fn check_interrupted_teardown(nested: bool, two_traps: bool) {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("teardown"), &fixture.anchor(), NOW_MS).unwrap();
    let source = r#"afl 1
import "@std/notify@1" as notify

workflow teardown {
  inputs { n: Int }
  limits { max_active_wall: 10m, max_wall: 20m }
  obligation a(on: always) {
    let witness = true
  }
  obligation b(on: always) {
    let witness = a.settled || (in.n + 1 == 0)
  }
  cleanup(on: always) {
    step notice = call notify.send@1(recipient: policy.maintainers, message: "cleanup", timeout: 30s)
  }
  outputs { done: true }
}
"#;
    let source = if nested {
        source.replace(
            "  obligation b(on: always) {\n",
            r#"  obligation b(on: always) {
    obligation inner(on: always) {
      step notice = call notify.send@1(recipient: policy.maintainers, message: "nested", timeout: 30s)
    }
"#,
        )
    } else {
        source.to_owned()
    };
    let source = if two_traps {
        source
            .replace(
                "    let witness = a.settled || (in.n + 1 == 0)",
                r#"    step witness = call notify.send@1(recipient: policy.maintainers, message: "retry probe", timeout: 30s)"#,
            )
            .replace(
                "  cleanup(on: always) {",
                "  obligation c(on: always) {\n    let trap = in.n + 1\n  }\n  cleanup(on: always) {",
            )
    } else {
        source
    };
    let program = compile_program(dir.path(), &source);
    let pin = default_pin(100_500);
    let inputs = json!({"n": i64::MAX});
    let policy = json!({"maintainers": [ALICE]});
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "teardown",
        "run-teardown-failure",
        &inputs,
        &policy,
        &pin,
    );
    let mut responses = vec![
        Err(ReduceError::Invalid("dispatch interrupted")),
        Ok(json!({})),
    ];
    if nested {
        responses.push(Ok(json!({})));
    }
    if two_traps {
        // Let b finish if it is incorrectly retried after the first trap.
        responses.push(Ok(json!({})));
    }
    let host = MonitorHost::new(&trust, &pin, vec![], responses);
    if two_traps {
        *host.fail_authorize_at.lock().unwrap() = Some("fk1:b/witness");
    }
    let execute =
        |store: &mut Store| program.execute(store, &run.run_id, &inputs, &policy, &pin, &host);
    assert!(matches!(
        execute(&mut store),
        Err(ReduceError::UncertainDispatch { frame, .. })
            if !nested || frame == "fk1:b/inner/notice"
    ));
    assert!(host.fail_authorize_at.lock().unwrap().is_none());
    let a = FrameKey::new("fk1:a").unwrap();
    let b = FrameKey::new("fk1:b").unwrap();
    assert_eq!(
        store.obligation_settled(&run.run_id, &a).unwrap(),
        Some(!nested)
    );
    assert_eq!(
        store.obligation_settled(&run.run_id, &b).unwrap(),
        Some(false)
    );
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let first = if two_traps { "c" } else { "b" };
    for _ in 0..2 {
        assert!(matches!(
            execute(&mut store),
            Err(ReduceError::TeardownFailure { frame, message })
                if frame.as_str() == format!("fk1:{first}")
                    && message == format!("required AFL obligation `{first}` did not settle")
        ));
        assert_eq!(
            store.obligation_settled(&run.run_id, &b).unwrap(),
            Some(false)
        );
    }
    let witness = FrameKey::new("fk1:b/witness").unwrap();
    assert!(store.checkpoint(&run.run_id, &witness).unwrap().is_none());
    if two_traps {
        let calls = host.notify.call_frames();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[..2],
            ["fk1:b/inner/notice", "reconcile:fk1:b/inner/notice"]
        );
    }
    if nested {
        let inner = FrameKey::new("fk1:b/inner").unwrap();
        assert_eq!(
            store.obligation_settled(&run.run_id, &inner).unwrap(),
            Some(true)
        );
    }
    let effects = store.list_run_effects(&run.run_id).unwrap();
    assert_eq!(effects.len(), if nested { 2 } else { 1 });
    assert!(
        effects
            .iter()
            .all(|effect| matches!(&effect.state, EffectState::Completed(_)))
    );
}

#[test]
fn unavailable_settlement_defers_monitor_teardown_until_resume() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let source = ON_DIFF_SOURCE
        .replace(
            "  monitor issue_watch {",
            "  cleanup(on: always) {\n    let cleanup_witness = true\n  }\n  monitor issue_watch {",
        )
        .replace("ev.title == \"ready\"", "settled(\"ready\")");
    let program = compile_program(dir.path(), &source);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let path = dir.path().join("store");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-settlement-unavailable",
        &inputs,
        &policy,
        &pin,
    );
    let witness = program
        .ir()
        .opcodes
        .iter()
        .find(|op| op.path.ends_with("/cleanup_witness"))
        .unwrap();
    let frame = FrameKey::new(format!("fk1:{}", witness.path)).unwrap();
    let mut host = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("v0"))],
        vec![],
    );
    let execute = |store: &mut Store, host: &MonitorHost<'_>| {
        program.execute(store, &run.run_id, &inputs, &policy, &pin, host)
    };
    host.settlement_unavailable = true;
    assert!(matches!(
        execute(&mut store, &host),
        Err(ReduceError::SettlementUnavailable(name)) if name == "ready"
    ));
    assert!(store.checkpoint(&run.run_id, &frame).unwrap().is_none());
    drop(store);

    let mut store = Store::open(&path).unwrap();
    host.settlement_unavailable = false;
    assert!(matches!(
        execute(&mut store, &host).unwrap(),
        Outcome::WaitingMonitor(_)
    ));
    host.mark_settled("ready");
    host.advance_ms(10_000);
    assert_eq!(
        execute(&mut store, &host).unwrap(),
        Outcome::Succeeded(json!({"done": true}))
    );
    assert!(store.checkpoint(&run.run_id, &frame).unwrap().is_some());
}

#[test]
fn delayed_resume_preserves_the_completed_watch_cursor_and_skips_elapsed_slots() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let source = ON_DIFF_SOURCE
        .replace("timeout: 1m", "timeout: 10s")
        .replace("ev.title == \"ready\"", "settled(\"ready\")");
    let program = compile_program(dir.path(), &source);
    let mut pin = default_pin(100_500);
    pin.origin.utc_lower_ms -= 20;
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let path = dir.path().join("delayed.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-delayed",
        &inputs,
        &policy,
        &pin,
    );
    let contract = ClockContract {
        max_clock_rate_error_ppm: 50_000,
        max_skew_ms: 500,
        worst_accept_delay_ms: 250,
        timestamp_granularity_ms: 250,
        min_retention_ms: 55_000,
    };
    let mut host = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("same"))], vec![]);
    host.contract = Some(contract);
    // The missing settlement source interrupts Phase 1 after the watch effect commits.
    host.settlement_unavailable = true;
    let err = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap_err();
    assert!(matches!(err, ReduceError::SettlementUnavailable(name) if name == "ready"));
    let frame = FrameKey::new("fk1:issue_watch").unwrap();
    assert_eq!(
        store
            .monitor_epoch(&run.run_id, &frame)
            .unwrap()
            .unwrap()
            .poll_count,
        0
    );
    assert_eq!(host.watch.call_frames(), vec!["fk1:issue_watch#poll@0"]);
    drop(store);

    let mut store = Store::open(&path).unwrap();
    let mut host = MonitorHost::new(&trust, &pin, vec![], vec![]);
    host.contract = Some(contract);
    host.advance_ms(25_000);
    let outcome = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert!(matches!(outcome, Outcome::WaitingMonitor(wait)
        if wait.poll_count == 1 && wait.next_poll_at.next_poll_boot_ns == 30_000_000_000));
    let epoch = store.monitor_epoch(&run.run_id, &frame).unwrap().unwrap();
    assert_eq!(epoch.cursor_utc_ms, Some(NOW_MS - 20));
    assert!(host.watch.call_frames().is_empty());

    host.advance_ms(5_000);
    let err = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap_err();
    assert!(matches!(err, ReduceError::Deadline));
    assert!(host.watch.call_frames().is_empty());
}

#[test]
fn watch_retry_requires_definitive_failure_and_keeps_backoff_across_restart() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let source =
        ON_DIFF_SOURCE.replace("timeout: 1m", "timeout: 30s, retries: 1, retry_backoff: 2s");
    let program = compile_program(dir.path(), &source);
    let pin = default_pin(100_500);
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let path = dir.path().join("retry.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-retry",
        &inputs,
        &policy,
        &pin,
    );

    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![Err(ReduceError::Invalid("interrupted"))],
        vec![],
    );
    assert!(matches!(
        program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host),
        Err(ReduceError::UncertainDispatch { .. })
    ));
    assert!(matches!(
        program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host),
        Err(ReduceError::UnknownOutcome(_))
    ));
    assert_eq!(host.watch.call_frames(), vec!["fk1:issue_watch#poll@0"]);

    let host = MonitorHost::new(
        &trust,
        &pin,
        vec![Err(ReduceError::Connector(af_connector::Error::Remote(
            "fixture".into(),
        )))],
        vec![],
    );
    let outcome = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert!(matches!(outcome, Outcome::WaitingMonitor(wait)
        if wait.poll_count == 0 && wait.next_poll_at.next_poll_boot_ns == 2_000_000_000));
    assert_eq!(
        host.watch.call_frames(),
        vec!["reconcile:fk1:issue_watch#poll@0"]
    );
    drop(store);

    let mut store = Store::open(&path).unwrap();
    let host = MonitorHost::new(&trust, &pin, vec![Ok(issue_payload("same"))], vec![]);
    host.advance_ms(1_999);
    assert!(matches!(
        program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host).unwrap(),
        Outcome::WaitingMonitor(wait) if wait.poll_count == 0
    ));
    assert!(host.watch.call_frames().is_empty());
    host.advance_ms(1);
    let outcome = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert!(matches!(outcome, Outcome::WaitingMonitor(wait)
        if wait.poll_count == 1 && wait.next_poll_at.next_poll_boot_ns == 10_000_000_000));
    assert_eq!(host.watch.call_frames(), vec!["fk1:issue_watch#poll@0"]);
    let db = rusqlite::Connection::open(path).unwrap();
    let attempts: i64 = db
        .query_row("SELECT count(*) FROM operation_attempts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(attempts, 2);
}

#[test]
fn monitor_dispatch_requires_a_pinned_observation() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
    let mut pin = default_pin(100_500);
    pin.operations.get_mut(WATCH_OP).unwrap().kind = DispatchKind::Local;
    let inputs = json!({"repo": REPO, "issue_number": 42});
    let policy = json!({"allowed_repos": [REPO]});
    let mut store = Store::create(dir.path().join("refused.sqlite")).unwrap();
    let run = admit_run(
        &mut store,
        &fixture,
        &trust,
        &program,
        "watch_pr",
        "run-unsafe-pin",
        &inputs,
        &policy,
        &pin,
    );
    let host = MonitorHost::new(&trust, &pin, vec![], vec![]);
    assert!(matches!(
        program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host),
        Err(ReduceError::Invalid("pinned watch operation declaration"))
    ));
    assert!(host.watch.call_frames().is_empty());
}
