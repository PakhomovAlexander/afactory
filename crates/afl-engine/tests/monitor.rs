//! Integration tests for Stage 5A two-phase `MonitorEpoch` execution, crash recovery,
//! quiet-poll durability, external `until:` termination, and NTP slew + `err_remote` bounds.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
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
            Adapter, Allowance, Call, ClockEvidence, DispatchKind, ExecutionPolicy, Host,
            Observation, OperationPin,
        },
    },
    storage::{EffectRequest, FrameKey, MonitorPhase, Store},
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
        let body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"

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
                kind: DispatchKind::Local,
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
}

impl ScriptedAdapter {
    fn new(responses: Vec<Result<Value>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn call_frames(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Adapter for ScriptedAdapter {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
        self.calls.lock().unwrap().push(call.frame.as_str().into());
        let mut queue = self.responses.lock().unwrap();
        assert!(
            !queue.is_empty(),
            "unexpected dispatch for {} at {}",
            call.operation,
            call.frame.as_str()
        );
        queue.remove(0)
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
        Ok(Observation::Completed(queue.remove(0)?))
    }
}

struct MonitorHost<'a> {
    trust: &'a VerifiedTrust,
    pin: &'a ExecutionPolicy,
    boot_ms: AtomicU64,
    utc_offset_ms: AtomicU64,
    cancel: AtomicBool,
    watch: ScriptedAdapter,
    notify: ScriptedAdapter,
    contract: Option<ClockContract>,
    external_until_at_poll: Option<u64>,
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
            boot_ms: AtomicU64::new(0),
            utc_offset_ms: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            watch: ScriptedAdapter::new(watch_responses),
            notify: ScriptedAdapter::new(notify_responses),
            contract: None,
            external_until_at_poll: None,
        }
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.boot_ms.fetch_add(delta_ms, Ordering::SeqCst);
        self.utc_offset_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Host for MonitorHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        self.trust
    }

    fn clock(&self) -> Result<ClockEvidence> {
        let boot_ms = self.boot_ms.load(Ordering::SeqCst);
        let utc_delta = self.utc_offset_ms.load(Ordering::SeqCst) as i64;
        Ok(ClockEvidence {
            boot_id: self.pin.origin.boot_id.clone(),
            boot_ms,
            utc_upper_ms: self.pin.origin.utc_upper_ms + utc_delta,
        })
    }

    fn revoked(&self) -> Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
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
            NOTIFY_OP => &self.notify,
            _ => return Err(ReduceError::AdapterUnavailable(call.operation.into())),
        };
        Ok((adapter, pin))
    }

    fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
        Ok(())
    }

    fn clock_contract(&self, operation: &str) -> Option<ClockContract> {
        if operation == WATCH_OP {
            self.contract
        } else {
            None
        }
    }

    fn monitor_until_external(&self, _monitor_path: &str, poll_count: u64) -> Result<Option<bool>> {
        Ok(self
            .external_until_at_poll
            .map(|target| poll_count >= target))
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
fn quiet_poll_durability_and_schedule_anchor_survive_crash_and_restart() {
    let dir = private_tempdir();
    let fixture = TrustFixture::new();
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);

    // Validate compiled IR against schemas/afl-ir-v3.json using AF_WORKSPACE_ROOT fallback.
    let schema_path = workspace_root().join("schemas/afl-ir-v3.json");
    let schema_json: Value =
        serde_json::from_str(&fs::read_to_string(&schema_path).unwrap()).unwrap();
    let validator = jsonschema::validator_for(&schema_json).unwrap();
    let ir_value = serde_json::to_value(program.ir()).unwrap();
    assert!(
        validator.is_valid(&ir_value),
        "IR must satisfy afl-ir-v3.json"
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
    let trust =
        VerifiedTrust::verify(&fixture.document("watch_pr"), &fixture.anchor(), NOW_MS).unwrap();
    let program = compile_program(dir.path(), ON_DIFF_SOURCE);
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
        "watch_pr",
        "run-ext-until",
        &inputs,
        &policy,
        &pin,
    );

    // Poll 0 baseline "v0", then Poll 1 quiet "v0" with external until firing at poll_count >= 1.
    let mut host = MonitorHost::new(
        &trust,
        &pin,
        vec![Ok(issue_payload("v0")), Ok(issue_payload("v0"))],
        vec![],
    );
    host.external_until_at_poll = Some(1);

    let out0 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert!(matches!(out0, Outcome::WaitingMonitor(w) if w.poll_count == 1));

    host.advance_ms(10_000);
    let out1 = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
        .unwrap();
    assert_eq!(out1, Outcome::Succeeded(json!({"done": true})));
    assert!(host.notify.call_frames().is_empty());
}

#[test]
fn slew_aware_clock_and_err_remote_enforce_retention_and_wall_deadlines() {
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

    // 4. Slew-inflated boot elapsed exceeding max_wall (20m = 1_200_000ms) fails closed even when
    // raw boot elapsed (1_100_000ms) is below max_wall (1_100_000 + err_local(1_100_000, 100_500) > 1_200_000).
    let host_wall = MonitorHost::new(&trust, &pin, vec![], vec![]);
    host_wall.advance_ms(1_100_000);
    let err_wall = program
        .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host_wall)
        .unwrap_err();
    assert!(matches!(err_wall, ReduceError::Deadline));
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
