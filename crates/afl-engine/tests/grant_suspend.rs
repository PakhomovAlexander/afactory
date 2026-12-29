use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    time::Duration,
};

struct SyncCell<T>(Mutex<T>);

impl<T> SyncCell<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    fn borrow(&self) -> std::sync::MutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn borrow_mut(&self) -> std::sync::MutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn replace(&self, value: T) -> T {
        std::mem::replace(&mut *self.borrow_mut(), value)
    }

    fn take(&self) -> T
    where
        T: Default,
    {
        self.replace(T::default())
    }
}

use afl_engine::{
    approval::{self, KeyQuorum, RunContext, TrustAnchor, VerifiedTrust},
    reducer::{
        Error as ReduceError, Outcome as RunOutcome, Program, Result as ReduceResult,
        execution::{
            Adapter, AdmittedExecution, Allowance, Call, ClockEvidence, ClockSample,
            DecisionResponse, DispatchKind, ExecutionPolicy, Host, Observation, OperationPin,
            SuspendInitiateOutcome, SuspendResumeOutcome,
        },
    },
    storage::{
        DecisionStatus, EffectKey, EffectRequest, EffectState, Error as StorageError, FrameKey,
        GrantChargeOutcome, GrantChargeRequest, GrantRecord, InitiateSuspendWait, RunHeader, Store,
        SuspendProbeUsage, SuspendWaitPhase,
    },
};
use afl_ir::package::{self, LockMode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use tempfile::tempdir;

const NOW: i64 = 1_796_000_000_000;
const REPO: &str = "PakhomovAlexander/afactory";
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OWNER: &str = "principal:owner@example.test";
const MAINTAINER: &str = "principal:maintainer@example.test";
const SECOND: &str = "principal:second@example.test";
const FETCH_PR_OP: &str = "@af/git@1.fetch_pr@1";
const MERGE_OP: &str = "@af/git@1.merge@1";
const TAG_OP: &str = "@af/git@1.tag@1";
const NOTIFY_OP: &str = "@std/notify@1.send@1";
const CHECKOUT_OP: &str = "@af/git@1.checkout_worktree@1";

fn digest(ch: char) -> String {
    format!("sha256:{}", std::iter::repeat_n(ch, 64).collect::<String>())
}

fn pubkey(key: &SigningKey) -> String {
    format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    )
}

fn sign(key: &SigningKey, bytes: &[u8]) -> String {
    format!(
        "ed25519:{}",
        URL_SAFE_NO_PAD.encode(key.sign(bytes).to_bytes())
    )
}

fn compile(dir: &Path, source: &str) -> Program {
    let file = dir.join("workflow.afl");
    fs::write(&file, source).unwrap();
    let generated = package::load(&file, LockMode::Generate).unwrap();
    fs::write(dir.join("afl.lock"), generated.lock_bytes()).unwrap();
    let loaded = package::load(&file, LockMode::Pinned(generated.closure_digest())).unwrap();
    Program::compile(&loaded, "workflow.afl").unwrap()
}

fn open_store_with_run(run_id: &str) -> (tempfile::TempDir, std::path::PathBuf, Store) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store
        .record_run(
            run_id,
            &RunHeader {
                pin_digest: digest('1'),
                bytes: b"header".to_vec(),
            },
        )
        .unwrap();
    (dir, path, store)
}

fn make_trust(workflow: &str, quorum: &str, delegation: &str) -> VerifiedTrust {
    trust_with_git_operations(workflow, quorum, delegation, &[])
}

fn trust_with_git_operations(
    workflow: &str,
    quorum: &str,
    delegation: &str,
    additional: &[(&str, &str)],
) -> VerifiedTrust {
    let mut operations = vec![TAG_OP, NOTIFY_OP, CHECKOUT_OP, afl_ir::ISSUE_GRANT_OP];
    let mut git_operations = vec!["tag", "checkout_worktree"];
    for &(name, operation) in additional {
        operations.push(operation);
        git_operations.push(name);
    }
    let root = SigningKey::from_bytes(&[1u8; 32]);
    let admin = SigningKey::from_bytes(&[2u8; 32]);
    let owner = SigningKey::from_bytes(&[3u8; 32]);
    let maintainer = SigningKey::from_bytes(&[4u8; 32]);
    let anchor = TrustAnchor {
        minimum_serial: 1,
        roots: KeyQuorum {
            threshold: 1,
            keys: BTreeMap::from([("root".into(), pubkey(&root))]),
        },
        policy_admins: KeyQuorum {
            threshold: 1,
            keys: BTreeMap::from([("admin".into(), pubkey(&admin))]),
        },
    };
    let body = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"

[principals."{OWNER}"]
pubkey = "{}"

[principals."{MAINTAINER}"]
pubkey = "{}"

[principals."{SECOND}"]
pubkey = "{}"

[owners]
owners = ["{OWNER}", "{MAINTAINER}"]
approvers = ["{MAINTAINER}", "{SECOND}"]

[workflows.{workflow}]
repositories = ["{REPO}"]
allowed_ops = {operations:?}
allow_self_approval = false
quorum_group = "{quorum}"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."@af/git@1"]
allowed_ops = {git_operations:?}
allowed_effect_classes = ["read_only", "reconcilable_mutation"]

[packages."@std/notify@1"]
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]

[packages."@std/control@1"]
allowed_ops = ["issue_grant"]
allowed_effect_classes = ["pure"]

{delegation}
"#,
        pubkey(&owner),
        pubkey(&maintainer),
        pubkey(&SigningKey::from_bytes(&[5; 32])),
    );
    let bytes = VerifiedTrust::signing_bytes(&body).unwrap();
    let doc = format!(
        "{body}\n[[root_signatures]]\nsigner = \"root\"\nsignature = \"{}\"\n\n[[policy_admin_signatures]]\nsigner = \"admin\"\nsignature = \"{}\"\n",
        sign(&root, &bytes),
        sign(&admin, &bytes),
    );
    VerifiedTrust::verify(&doc, &anchor, NOW).unwrap()
}

fn admit_run(
    store: &mut Store,
    trust: &VerifiedTrust,
    run_id: &str,
    workflow: &str,
    pin_digest: &str,
) -> RunContext {
    let run = RunContext {
        run_id: run_id.into(),
        workflow: workflow.into(),
        repository: REPO.into(),
        pin_digest: pin_digest.into(),
        inputs_digest: digest('b'),
        trust_digest: trust.digest().into(),
        trust_serial: trust.serial(),
        started_by: OWNER.into(),
        on_behalf_of: OWNER.into(),
    };
    let owner_key = SigningKey::from_bytes(&[3u8; 32]);
    let revoked = BTreeSet::new();
    let challenge =
        approval::issue_auth_challenge(store, run.clone(), trust, &revoked, NOW).unwrap();
    let proof = approval::Proof {
        signer: OWNER.into(),
        signature: sign(&owner_key, &challenge.signing_bytes().unwrap()),
    };
    approval::admit_requester(store, &run, challenge.nonce(), &proof, trust, &revoked, NOW)
        .unwrap();
    run
}

fn default_policy() -> ExecutionPolicy {
    let op_pin = |kind| OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "stage5b-auth".into(),
        kind,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 1,
        },
    };
    ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "boot-1".into(),
            boot_ms: 1_000,
            utc_upper_ms: NOW,
            utc_lower_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 1_000,
            tokens: 100,
        },
        operations: BTreeMap::from([
            (TAG_OP.into(), op_pin(DispatchKind::RemoteMutation)),
            (NOTIFY_OP.into(), op_pin(DispatchKind::Local)),
            (CHECKOUT_OP.into(), op_pin(DispatchKind::Local)),
        ]),
        providers: BTreeMap::new(),
    }
}

#[derive(Clone, Copy)]
enum ProbeFault {
    Error,
    Interrupt,
}

struct MockAdapter {
    dispatches: AtomicUsize,
    notify_messages: SyncCell<Vec<String>>,
    fail_notify: AtomicBool,
    refused_message: SyncCell<Option<String>>,
    initiate_fail_once: AtomicBool,
    prepare_calls: AtomicUsize,
    poll_calls: AtomicUsize,
    reconcile_calls: AtomicUsize,
    reconcile_timeouts: SyncCell<Vec<Duration>>,
    probe_faults: SyncCell<VecDeque<ProbeFault>>,
    reconcile_result: SyncCell<Option<Value>>,
    poll_result: SyncCell<Option<Value>>,
}

impl Default for MockAdapter {
    fn default() -> Self {
        Self {
            dispatches: AtomicUsize::new(0),
            notify_messages: SyncCell::new(Vec::new()),
            fail_notify: AtomicBool::new(false),
            refused_message: SyncCell::new(None),
            initiate_fail_once: AtomicBool::new(false),
            prepare_calls: AtomicUsize::new(0),
            poll_calls: AtomicUsize::new(0),
            reconcile_calls: AtomicUsize::new(0),
            reconcile_timeouts: SyncCell::new(Vec::new()),
            probe_faults: SyncCell::new(VecDeque::new()),
            reconcile_result: SyncCell::new(None),
            poll_result: SyncCell::new(None),
        }
    }
}

impl Adapter for MockAdapter {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> ReduceResult<Value> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        match call.operation {
            NOTIFY_OP => {
                if self.fail_notify.load(Ordering::SeqCst)
                    && call.arguments["message"].as_str() == Some("obligation_settled")
                {
                    return Err(ReduceError::Invalid("injected obligation failure"));
                }
                if let Some(msg) = call.arguments["message"].as_str() {
                    self.notify_messages.borrow_mut().push(msg.to_owned());
                }
                Ok(json!({}))
            }
            FETCH_PR_OP => Ok(json!({
                "title": "fixture PR",
                "changed_files_summary": "src/lib.rs",
                "diff_ref": format!("artifact:{}@text/x-diff:1", digest('e')),
                "base_branch": "main",
                "base_sha": SHA,
                "diff_digest": digest('e'),
                "contributors": [OWNER],
                "touches_protected_paths": false,
            })),
            CHECKOUT_OP => Ok(json!({
                "worktree_ref": format!("artifact:{}@application/octet-stream:1", digest('1')),
                "tree_ref": format!("artifact:{}@application/octet-stream:1", digest('2')),
                "base_sha": SHA,
                "empty_diff_ref": format!("artifact:{}@text/x-diff:0", digest('3')),
                "empty_diff_digest": digest('e'),
            })),
            TAG_OP => Ok(json!({ "commit_sha": SHA })),
            other => Err(ReduceError::AdapterUnavailable(other.into())),
        }
    }

    fn reconcile(&self, call: &Call<'_>, _effect: &EffectRequest) -> ReduceResult<Observation> {
        self.reconcile_calls.fetch_add(1, Ordering::SeqCst);
        self.reconcile_timeouts.borrow_mut().push(call.timeout);
        let fault = self.probe_faults.borrow_mut().pop_front();
        match fault {
            Some(ProbeFault::Error) => return Err(ReduceError::Invalid("injected probe failure")),
            Some(ProbeFault::Interrupt) => panic!("injected interruption inside reserved probe"),
            None => {}
        }
        if let Some(value) = self.reconcile_result.borrow().clone() {
            Ok(Observation::Completed(value))
        } else {
            Ok(Observation::Unknown)
        }
    }

    fn prepare_suspend_wait(
        &self,
        _call: &Call<'_>,
        _wait: &afl_engine::storage::SuspendWaitRecord,
    ) -> ReduceResult<()> {
        self.prepare_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn initiate_suspend_wait(
        &self,
        _call: &Call<'_>,
        _effect: &EffectRequest,
        _wait: &afl_engine::storage::SuspendWaitRecord,
    ) -> ReduceResult<SuspendInitiateOutcome> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        if self.initiate_fail_once.swap(false, Ordering::SeqCst) {
            return Err(ReduceError::Invalid("simulated crash during Initiating"));
        }
        Ok(SuspendInitiateOutcome::Suspended)
    }

    fn poll_suspend_wait(
        &self,
        _call: &Call<'_>,
        _effect: &EffectRequest,
        _wait: &afl_engine::storage::SuspendWaitRecord,
    ) -> ReduceResult<SuspendResumeOutcome> {
        self.poll_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(value) = self.poll_result.borrow().clone() {
            Ok(SuspendResumeOutcome::Completed(value))
        } else {
            Ok(SuspendResumeOutcome::Pending)
        }
    }
}

fn delegated(workflow: &str, group: &str) -> String {
    format!(
        r#"
[grants.{workflow}.tag_grant]
authority_group = "{group}"
allowed_ops = ["{TAG_OP}"]
max_sends = 2
scope_keys = ["repo"]
"#
    )
}

struct MockHost {
    trust: VerifiedTrust,
    policy: ExecutionPolicy,
    clock: SyncCell<ClockEvidence>,
    adapter: MockAdapter,
    cancel: AtomicBool,
    authorizations: AtomicUsize,
    tag_lookups: AtomicUsize,
    changed_tag_declaration: Option<OperationPin>,
    response: SyncCell<Option<DecisionResponse>>,
    answer_delay_ms: AtomicI64,
    /// Runs once while the host is being asked for a decision.
    during_answer: SyncCell<Option<Box<dyn FnOnce() + Send>>>,
}

impl MockHost {
    fn new(workflow: &str) -> Self {
        Self::with_trust(make_trust(
            workflow,
            "owners",
            &delegated(workflow, "owners"),
        ))
    }

    fn with_trust(trust: VerifiedTrust) -> Self {
        let policy = default_policy();
        let clock = policy.origin.clone();
        Self {
            trust,
            policy,
            clock: SyncCell::new(clock),
            adapter: MockAdapter::default(),
            cancel: AtomicBool::new(false),
            authorizations: AtomicUsize::new(0),
            tag_lookups: AtomicUsize::new(0),
            changed_tag_declaration: None,
            response: SyncCell::new(None),
            answer_delay_ms: AtomicI64::new(0),
            during_answer: SyncCell::new(None),
        }
    }
}

impl Host for MockHost {
    fn trust(&self) -> &VerifiedTrust {
        &self.trust
    }

    fn clock(&self) -> ReduceResult<ClockSample> {
        let evidence = self.clock.borrow().clone();
        Ok(ClockSample {
            observed_utc_ms: evidence.utc_upper_ms,
            evidence,
        })
    }

    fn revoked(&self) -> ReduceResult<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancel
    }

    fn adapter(&self, call: &Call<'_>) -> ReduceResult<(&dyn Adapter, &OperationPin)> {
        let pin = self
            .policy
            .operations
            .get(call.operation)
            .ok_or_else(|| ReduceError::AdapterUnavailable(call.operation.into()))?;
        // The lookup before reservation matches. The adapter selected for
        // suspend-wait dispatch can have a different live declaration.
        if call.operation == TAG_OP
            && self.tag_lookups.fetch_add(1, Ordering::SeqCst) % 2 == 1
            && let Some(changed) = &self.changed_tag_declaration
        {
            return Ok((&self.adapter, changed));
        }
        Ok((&self.adapter, pin))
    }

    fn decision(
        &self,
        _prepared: &approval::PreparedDecision,
    ) -> ReduceResult<Option<DecisionResponse>> {
        self.clock.borrow_mut().utc_upper_ms += self.answer_delay_ms.load(Ordering::Relaxed);
        if let Some(run) = self.during_answer.take() {
            run();
        }
        Ok(self
            .response
            .borrow()
            .as_ref()
            .map(|response| DecisionResponse {
                choice: response.choice.clone(),
                receipt: response.receipt.clone(),
            }))
    }

    fn git_subject(&self, call: &Call<'_>) -> ReduceResult<approval::GitSubject> {
        if call.operation != MERGE_OP {
            return Err(ReduceError::Invalid("live cumulative Git subject"));
        }
        Ok(approval::GitSubject {
            repository: REPO.into(),
            base: SHA.into(),
            head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            cumulative_diff_digest: digest('e'),
            changed_paths: vec!["src/lib.rs".into()],
        })
    }

    fn authorize(&self, _run: &RunContext, call: &Call<'_>) -> ReduceResult<()> {
        self.authorizations.fetch_add(1, Ordering::SeqCst);
        if let Some(refused) = self.adapter.refused_message.borrow().as_deref()
            && call.arguments["message"] == refused
        {
            return Err(ReduceError::Invalid(
                "simulated interruption before cleanup launch",
            ));
        }
        Ok(())
    }
}

#[test]
fn grant_ledger_enforces_max_sends_idempotent_retry_and_expiry() {
    let (_dir, _path, mut store) = open_store_with_run("run-grant-1");
    let grant_frame = FrameKey::new("fk1:tag_grant").unwrap();
    store
        .record_grant(&GrantRecord {
            run_id: "run-grant-1".into(),
            frame: grant_frame.clone(),
            grant_name: "tag_grant".into(),
            authority_json: br#"{"kind":"owner_group","group":"owners"}"#.to_vec(),
            scope_jcs: br#"{"repo":"PakhomovAlexander/afactory"}"#.to_vec(),
            targets_json: br#"["@af/git@1.tag@1"]"#.to_vec(),
            max_sends: 2,
            expires_at_ms: NOW + 60_000,
        })
        .unwrap();

    let k1 = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-1".into(),
    };
    let f1 = FrameKey::new("fk1:loop@0/tag").unwrap();
    assert_eq!(
        store
            .charge_grant(&GrantChargeRequest {
                key: &k1,
                run_id: "run-grant-1",
                grant_frame: &grant_frame,
                call_frame: &f1,
                op_id: TAG_OP,
                now_ms: NOW,
            })
            .unwrap(),
        GrantChargeOutcome::Charged {
            used: 1,
            max_sends: 2
        }
    );
    // Retrying the exact same (authority_instance_id, effect_id) must NOT charge a second send.
    assert_eq!(
        store
            .charge_grant(&GrantChargeRequest {
                key: &k1,
                run_id: "run-grant-1",
                grant_frame: &grant_frame,
                call_frame: &f1,
                op_id: TAG_OP,
                now_ms: NOW + 1_000,
            })
            .unwrap(),
        GrantChargeOutcome::Replayed {
            used: 1,
            max_sends: 2
        }
    );

    let k2 = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-2".into(),
    };
    let f2 = FrameKey::new("fk1:loop@1/tag").unwrap();
    assert_eq!(
        store
            .charge_grant(&GrantChargeRequest {
                key: &k2,
                run_id: "run-grant-1",
                grant_frame: &grant_frame,
                call_frame: &f2,
                op_id: TAG_OP,
                now_ms: NOW + 2_000,
            })
            .unwrap(),
        GrantChargeOutcome::Charged {
            used: 2,
            max_sends: 2
        }
    );
    assert_eq!(
        store.grant_usage("run-grant-1", &grant_frame).unwrap(),
        Some((2, 2))
    );

    // 3rd distinct effect exhausts the bounded grant ledger.
    let k3 = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-3".into(),
    };
    let f3 = FrameKey::new("fk1:loop@2/tag").unwrap();
    assert!(matches!(
        store.charge_grant(&GrantChargeRequest {
            key: &k3,
            run_id: "run-grant-1",
            grant_frame: &grant_frame,
            call_frame: &f3,
            op_id: TAG_OP,
            now_ms: NOW + 3_000,
        }),
        Err(StorageError::GrantExhausted)
    ));

    // Past expires_at_ms fails closed with GrantExpired.
    assert!(matches!(
        store.charge_grant(&GrantChargeRequest {
            key: &k3,
            run_id: "run-grant-1",
            grant_frame: &grant_frame,
            call_frame: &f3,
            op_id: TAG_OP,
            now_ms: NOW + 60_000,
        }),
        Err(StorageError::GrantExpired)
    ));
}

#[test]
fn suspend_wait_deadline_clamping_boot_and_utc_anchors() {
    let (_dir, _path, mut store) = open_store_with_run("run-sw-clamp");
    let frame_a = FrameKey::new("fk1:wait_a").unwrap();
    let key_a = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-a".into(),
    };
    let req_a = EffectRequest {
        key: key_a.clone(),
        run_id: "run-sw-clamp".into(),
        frame: frame_a.clone(),
        idempotency_key: "eff-a".into(),
        consumer: afl_engine::storage::ConsumerBinding {
            op_id: NOTIFY_OP.into(),
            args_jcs: b"{}".to_vec(),
        },
    };
    let _ = store.reserve_effect(&req_a).unwrap();

    // Case 1: Early suspension — suspended_at + suspend_timeout < deadline_anchor.
    let init_a = store
        .initiate_suspend_wait(&InitiateSuspendWait {
            key: &key_a,
            run_id: "run-sw-clamp",
            frame: &frame_a,
            op_id: NOTIFY_OP,
            host_wait_token: "wt1:a",
            boot_id: "boot-1",
            deadline_anchor_boot_ms: 10_000,
            deadline_anchor_utc_hi_ms: NOW + 10_500,
            reconcile_active_bound_ms: 2_000,
            reconcile_timeout_ms: 1_000,
            reconcile_cancel_grace_ms: 0,
        })
        .unwrap();
    assert_eq!(init_a.phase, SuspendWaitPhase::Initiating);

    let susp_a = store
        .mark_suspend_wait_suspended(
            &key_a,
            &ClockEvidence {
                boot_id: "boot-1".into(),
                boot_ms: 1_000,
                utc_upper_ms: NOW + 1_000,
                utc_lower_ms: NOW + 1_000,
            },
            3_000,
            300,
        )
        .unwrap();
    assert_eq!(susp_a.phase, SuspendWaitPhase::Suspended);
    assert_eq!(susp_a.suspend_deadline_boot_ms, Some(4_000));
    assert_eq!(susp_a.suspend_deadline_utc_hi_ms, Some(NOW + 4_300));

    // Case 2: Late suspension — suspended_at + suspend_timeout > deadline_anchor -> clamped to anchor!
    let frame_b = FrameKey::new("fk1:wait_b").unwrap();
    let key_b = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-b".into(),
    };
    let req_b = EffectRequest {
        key: key_b.clone(),
        run_id: "run-sw-clamp".into(),
        frame: frame_b.clone(),
        idempotency_key: "eff-b".into(),
        consumer: afl_engine::storage::ConsumerBinding {
            op_id: NOTIFY_OP.into(),
            args_jcs: b"{}".to_vec(),
        },
    };
    let _ = store.reserve_effect(&req_b).unwrap();
    store
        .initiate_suspend_wait(&InitiateSuspendWait {
            key: &key_b,
            run_id: "run-sw-clamp",
            frame: &frame_b,
            op_id: NOTIFY_OP,
            host_wait_token: "wt1:b",
            boot_id: "boot-1",
            deadline_anchor_boot_ms: 10_000,
            deadline_anchor_utc_hi_ms: NOW + 10_500,
            reconcile_active_bound_ms: 2_000,
            reconcile_timeout_ms: 1_000,
            reconcile_cancel_grace_ms: 0,
        })
        .unwrap();
    let susp_b = store
        .mark_suspend_wait_suspended(
            &key_b,
            &ClockEvidence {
                boot_id: "boot-1".into(),
                boot_ms: 8_000,
                utc_upper_ms: NOW + 8_000,
                utc_lower_ms: NOW + 8_000,
            },
            5_000,
            500,
        )
        .unwrap();
    assert_eq!(susp_b.suspend_deadline_boot_ms, Some(10_000));
    assert_eq!(susp_b.suspend_deadline_utc_hi_ms, Some(NOW + 10_500));
}

#[test]
fn grant_exhaustion_fires_on_exhaust_hook_and_enforces_scope() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow grant_exhaust_wf {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits {
    max_active_wall: 20m
    max_wall: 1h
    max_cost_usd: 1
  }
  hook notify_exhaust on_exhaust(target: tag_grant) for grant_exhaust_wf {
    step alert = call notify.send@1(recipient: policy.owners, message: "grant_exhausted_hook", timeout: 30s)
  }
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: 1, timeout: 1m)
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 2
    expires: 30m
  }
  step loop_tags = revise(initial: { n: 0 }, max_iterations: 3, on_exhaust: emit_state) state {
    step t = call git.tag@1(repo: in.repo, sha: wt.base_sha, grant: tag_grant, timeout: 1m)
    continue { n: state.n + 1 }
  }
  outputs { count: loop_tags.n }
}
"#;
    let program = compile(dir.path(), source);
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let host = MockHost::new("grant_exhaust_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-exhaust",
        "grant_exhaust_wf",
        &program.ir().ir_digest,
    );
    let inputs = json!({ "repo": REPO });
    let policy = json!({ "allowed_repos": [REPO] });
    let env = json!({});

    let outcome = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host.policy,
            },
            &host,
        )
        .unwrap();

    assert_eq!(outcome, RunOutcome::Escalated("grant_exhausted".into()));
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        &["grant_exhausted_hook"]
    );
    let grant_frame = FrameKey::new("fk1:tag_grant").unwrap();
    assert_eq!(
        store.grant_usage("run-exhaust", &grant_frame).unwrap(),
        Some((2, 2))
    );
}

#[test]
fn interrupted_teardown_keeps_the_obligation_of_a_trapping_exhaust_hook() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow exhaust_obligation_wf {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    divisor: Int
  }
  limits {
    max_active_wall: 20m
    max_wall: 1h
    max_cost_usd: 1
  }
  hook register on_exhaust(target: tag_grant) for exhaust_obligation_wf {
    obligation finish(on: always) {
      step settle = call notify.send@1(recipient: policy.owners, message: "obligation_settled", timeout: 30s)
    }
    let trap = 1 / in.divisor
  }
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: 1, timeout: 1m)
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 1
    expires: 30m
  }
  step first = call git.tag@1(repo: in.repo, sha: wt.base_sha, grant: tag_grant, timeout: 1m)
  step second = call git.tag@1(repo: in.repo, sha: first.commit_sha, grant: tag_grant, timeout: 1m)
  outputs { commit: second.commit_sha }
}
"#;
    let program = compile(dir.path(), source);
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let host = MockHost::new("exhaust_obligation_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-exhaust-obligation",
        "exhaust_obligation_wf",
        &program.ir().ir_digest,
    );
    let inputs = json!({ "repo": REPO, "divisor": 0 });
    let resume = |store: &mut Store| resume_suspend_workflow(&program, store, &run, &host, &inputs);

    host.adapter.fail_notify.store(true, Ordering::SeqCst);
    let interrupted = resume(&mut store).unwrap_err();
    assert!(interrupted.stops_teardown(), "{interrupted:?}");
    assert_eq!(store.unsettled_obligations(&run.run_id).unwrap().len(), 1);

    // The resumed run fires the hook again, which restores the obligation for the teardown.
    *host.adapter.reconcile_result.borrow_mut() = Some(json!({}));
    let failed = resume(&mut store).unwrap_err();
    assert!(!failed.stops_teardown(), "{failed:?}");
    assert!(store.unsettled_obligations(&run.run_id).unwrap().is_empty());
}

#[test]
fn obligation_settlement_enforcement_and_drain_hook() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@std/notify@1" as notify

workflow obligation_wf {
  limits {
    max_active_wall: 5m
    max_wall: 10m
    max_cost_usd: 1
  }
  hook on_dr on_drain() for obligation_wf {
    step alert = call notify.send@1(recipient: policy.owners, message: "drained", timeout: 30s)
  }
  obligation release_lock(on: always) {
    step rel = call notify.send@1(recipient: policy.owners, message: "obligation_settled", timeout: 30s)
  }
  let before = release_lock.settled
  outputs { before: before }
}
"#;
    let program = compile(dir.path(), source);

    // 1. Happy path: on_drain fires, obligation runs and settles durably.
    let store_path = dir.path().join("store-ok.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let host = MockHost::new("obligation_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-ob-ok",
        "obligation_wf",
        &program.ir().ir_digest,
    );
    let outcome = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &json!({}),
                policy: &json!({}),
                env: &json!({}),
                execution: &host.policy,
            },
            &host,
        )
        .unwrap();
    assert_eq!(outcome, RunOutcome::Succeeded(json!({ "before": false })));
    assert_eq!(
        store
            .obligation_settled("run-ob-ok", &FrameKey::new("fk1:release_lock").unwrap())
            .unwrap(),
        Some(true)
    );
    assert!(store.unsettled_obligations("run-ob-ok").unwrap().is_empty());
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        &["drained", "obligation_settled"]
    );

    // 2. Refused before launch: the engine fails closed with ObligationUnsettled.
    // 3. Launched without a confirmed outcome: teardown stops, so a resume can reconcile it.
    // Both leave settled = false.
    for (name, launched) in [("refused", false), ("unconfirmed", true)] {
        let mut store = Store::create(dir.path().join(format!("store-{name}.sqlite"))).unwrap();
        let host = MockHost::new("obligation_wf");
        if launched {
            host.adapter.fail_notify.store(true, Ordering::SeqCst);
        } else {
            *host.adapter.refused_message.borrow_mut() = Some("obligation_settled".into());
        }
        let run = admit_run(
            &mut store,
            &host.trust,
            name,
            "obligation_wf",
            &program.ir().ir_digest,
        );
        let err = program
            .execute_admitted(
                &mut store,
                AdmittedExecution {
                    run: &run,
                    inputs: &json!({}),
                    policy: &json!({}),
                    env: &json!({}),
                    execution: &host.policy,
                },
                &host,
            )
            .unwrap_err();
        if launched {
            assert!(
                matches!(err, ReduceError::UncertainDispatch { .. }),
                "{err:?}"
            );
        } else {
            assert!(
                matches!(err, ReduceError::ObligationUnsettled(ref name) if name == "release_lock"),
                "{err:?}"
            );
        }
        let frame = FrameKey::new("fk1:release_lock").unwrap();
        assert_eq!(store.obligation_settled(name, &frame).unwrap(), Some(false));
        assert_eq!(store.unsettled_obligations(name).unwrap(), vec![frame]);
    }
}

#[test]
fn a_recorded_grant_with_an_unsupported_scope_shape_keeps_the_run_resumable() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow grant_shape_wf {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits {
    max_active_wall: 20m
    max_wall: 1h
    max_cost_usd: 1
  }
  hook alert on_exhaust(target: tag_grant) for grant_shape_wf {
    step sent = call notify.send@1(recipient: policy.owners, message: "obligation_settled", timeout: 30s)
  }
  obligation finish(on: always) {
    step settle = call notify.send@1(recipient: policy.owners, message: "finished", timeout: 30s)
  }
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: 1, timeout: 1m)
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 1
    expires: 30m
  }
  step first = call git.tag@1(repo: in.repo, sha: wt.base_sha, grant: tag_grant, timeout: 1m)
  step second = call git.tag@1(repo: in.repo, sha: first.commit_sha, grant: tag_grant, timeout: 1m)
  outputs { commit: second.commit_sha }
}
"#;
    let program = compile(dir.path(), source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let host = MockHost::new("grant_shape_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-grant-shape",
        "grant_shape_wf",
        &program.ir().ir_digest,
    );
    let inputs = json!({ "repo": REPO });

    // The adapter fails this one message: stop in the exhaust hook of the second call, which reads the grant again after a resume.
    host.adapter.fail_notify.store(true, Ordering::SeqCst);
    resume_suspend_workflow(&program, &mut store, &run, &host, &inputs).unwrap_err();
    let changed = rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE grants SET scope_jcs = ?1", [b"[]".as_slice()])
        .unwrap();
    assert_eq!(changed, 1);
    *host.adapter.reconcile_result.borrow_mut() = Some(json!({}));

    let error = resume_suspend_workflow(&program, &mut store, &run, &host, &inputs).unwrap_err();
    assert!(error.stops_teardown(), "{error:?}");
    assert!(
        error.to_string().contains("recorded effect shape"),
        "{error}"
    );
    assert_eq!(store.unsettled_obligations(&run.run_id).unwrap().len(), 1);
}

#[test]
fn a_drain_hook_in_the_body_of_a_drain_hook_is_not_registered() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@std/notify@1" as notify

workflow nested_drain_wf {
  limits {
    max_active_wall: 5m
    max_wall: 10m
    max_cost_usd: 1
  }
  // Hooks do not nest: a hook body runs its steps and registers no other hook.
  hook outer on_drain() for nested_drain_wf {
    hook inner on_drain() for nested_drain_wf {
      step alert = call notify.send@1(recipient: policy.owners, message: "inner", timeout: 30s)
    }
    step alert = call notify.send@1(recipient: policy.owners, message: "outer", timeout: 30s)
  }
  hook second on_drain() for nested_drain_wf {
    step alert = call notify.send@1(recipient: policy.owners, message: "second", timeout: 30s)
  }
  outputs { done: true }
}
"#;
    let program = compile(dir.path(), source);
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let host = MockHost::new("nested_drain_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-nested-drain",
        "nested_drain_wf",
        &program.ir().ir_digest,
    );
    let outcome = resume_suspend_workflow(&program, &mut store, &run, &host, &json!({})).unwrap();
    assert_eq!(outcome, RunOutcome::Succeeded(json!({ "done": true })));
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        &["outer", "second"]
    );
}

#[test]
fn loop_obligations_reopen_after_partial_drain() {
    let dir = tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@std/notify@1" as notify
workflow loop_cleanup {
  inputs { items: List<Text> }
  limits { max_active_wall: 5m, max_wall: 10m }
  step each = for_each item in in.items with (max_items: 2) {
    obligation release(on: always) {
      step notify_release = call notify.send@1(recipient: policy.owners, message: item, timeout: 30s)
    }
    yield release.settled
  }
  outputs { visited: each }
}
"#,
    );
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let host = MockHost::new("loop_cleanup");
    let run = admit_run(
        &mut store,
        &host.trust,
        "loop-run",
        "loop_cleanup",
        &program.ir().ir_digest,
    );
    let unrelated = admit_run(
        &mut store,
        &host.trust,
        "unrelated",
        "loop_cleanup",
        &program.ir().ir_digest,
    );
    let run_again = |store: &mut Store| {
        program.execute_admitted(
            store,
            AdmittedExecution {
                run: &run,
                inputs: &json!({"items": ["first", "second"]}),
                policy: &json!({}),
                env: &json!({}),
                execution: &host.policy,
            },
            &host,
        )
    };
    let first = FrameKey::new("fk1:each@0/release").unwrap();
    let second = FrameKey::new("fk1:each@1/release").unwrap();
    store
        .register_obligation(&unrelated.run_id, "release", &first, "always")
        .unwrap();

    *host.adapter.refused_message.borrow_mut() = Some("first".into());
    assert!(
        matches!(run_again(&mut store), Err(ReduceError::ObligationUnsettled(name)) if name == "release")
    );
    assert_eq!(
        store.obligation_settled(&run.run_id, &second).unwrap(),
        Some(true)
    );
    assert_eq!(
        store.unsettled_obligations(&run.run_id).unwrap(),
        vec![first.clone()]
    );
    assert_eq!(host.adapter.notify_messages.borrow().as_slice(), ["second"]);
    let parent = store
        .checkpoint(&run.run_id, &FrameKey::new("fk1:each").unwrap())
        .unwrap()
        .unwrap();
    let checkpoint: Value = serde_json::from_slice(&parent).unwrap();
    let schema: Value = serde_json::from_str(include_str!(
        "../../../schemas/afl-structural-checkpoint-v7.json"
    ))
    .unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&checkpoint), "{checkpoint}");
    for field in ["captured", "frame"] {
        let mut missing = checkpoint.clone();
        missing["obligations"][0]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(!validator.is_valid(&missing));
    }

    drop(store);
    let mut store = Store::open(&path).unwrap();
    store
        .register_obligation(&run.run_id, "release", &second, "always")
        .unwrap();
    assert_eq!(
        store.obligation_settled(&run.run_id, &second).unwrap(),
        Some(true)
    );
    for (name, mode) in [("different", "always"), ("release", "error")] {
        assert!(matches!(
            store.register_obligation(&run.run_id, name, &first, mode),
            Err(StorageError::Conflict(_))
        ));
    }
    assert!(matches!(
        store.mark_obligation_settled(&unrelated.run_id, &second),
        Err(StorageError::Missing(_))
    ));
    host.adapter.refused_message.borrow_mut().take();
    let outcome = RunOutcome::Succeeded(json!({"visited": [false, false]}));
    assert_eq!(run_again(&mut store).unwrap(), outcome);
    assert!(store.unsettled_obligations(&run.run_id).unwrap().is_empty());
    assert_eq!(
        store.unsettled_obligations(&unrelated.run_id).unwrap(),
        vec![first]
    );
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(run_again(&mut store).unwrap(), outcome);
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        ["second", "first"]
    );
}

const SUSPEND_WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow suspend_wf {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits {
    max_active_wall: 10m
    max_wall: 30m
    max_cost_usd: 1
  }
  hook on_to on_timeout(target: wait_tag) for suspend_wf {
    step alert = call notify.send@1(recipient: policy.owners, message: "suspend_timeout_hook", timeout: 30s)
  }
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: 1, timeout: 1m)
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 1
    expires: 25m
  }
  step wait_tag = call git.tag@1(
    repo: in.repo
    sha: wt.base_sha
    grant: tag_grant
    execution_mode: "suspend_wait"
    suspend_timeout: 5m
    timeout: 1m
  )
  outputs { commit: wait_tag.commit_sha }
}
"#;

fn resume_suspend_workflow(
    program: &Program,
    store: &mut Store,
    run: &RunContext,
    host: &MockHost,
    inputs: &Value,
) -> ReduceResult<RunOutcome> {
    program.execute_admitted(
        store,
        AdmittedExecution {
            run,
            inputs,
            policy: &json!({ "allowed_repos": [REPO] }),
            env: &json!({}),
            execution: &host.policy,
        },
        host,
    )
}

fn adapter_counts(host: &MockHost) -> [usize; 4] {
    [
        host.adapter.dispatches.load(Ordering::SeqCst),
        host.adapter.prepare_calls.load(Ordering::SeqCst),
        host.adapter.poll_calls.load(Ordering::SeqCst),
        host.adapter.reconcile_calls.load(Ordering::SeqCst),
    ]
}

#[test]
fn suspend_wait_refuses_changed_live_declaration_before_adapter_work() {
    let dir = tempdir().unwrap();
    let program = compile(dir.path(), SUSPEND_WORKFLOW);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let matching = MockHost::new("suspend_wf");
    let mut mismatched = MockHost::new("suspend_wf");
    let mut changed = matching.policy.operations[TAG_OP].clone();
    changed.ceiling.tokens += 1;
    mismatched.changed_tag_declaration = Some(changed);
    let run = admit_run(
        &mut store,
        &matching.trust,
        "pin-run",
        "suspend_wf",
        &program.ir().ir_digest,
    );
    let inputs = json!({ "repo": REPO });
    let resume = |store: &mut Store, host: &MockHost| {
        resume_suspend_workflow(&program, store, &run, host, &inputs)
    };
    let refusal = |store: &mut Store| {
        assert!(matches!(
            resume(store, &mismatched),
            Err(ReduceError::Invalid(
                "live adapter differs from pinned declaration"
            ))
        ));
        assert_eq!(adapter_counts(&mismatched), [1, 0, 0, 0]);
        assert!(mismatched.adapter.notify_messages.borrow().is_empty());
    };
    refusal(&mut store); // Only the preceding, matching checkout may dispatch.

    matching
        .adapter
        .initiate_fail_once
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        resume(&mut store, &matching),
        Err(ReduceError::UncertainDispatch { .. })
    ));
    drop(store);
    let mut store = Store::open(&path).unwrap();
    refusal(&mut store); // Reopened in Initiating.

    let RunOutcome::Suspended(parked) = resume(&mut store, &matching).unwrap() else {
        panic!("matching host should recover and park");
    };
    let key = EffectKey {
        authority_instance_id: parked.authority_instance_id,
        effect_id: parked.effect_id,
    };
    drop(store);
    let mut store = Store::open(&path).unwrap();
    *mismatched.adapter.poll_result.borrow_mut() = Some(json!({ "commit_sha": SHA }));
    refusal(&mut store); // Reopened in Suspended with a buffered completion.
    assert_eq!(
        store.suspend_wait(&key).unwrap().unwrap().phase,
        SuspendWaitPhase::Suspended
    );
    *matching.adapter.poll_result.borrow_mut() = Some(json!({ "commit_sha": SHA }));
    assert_eq!(
        resume(&mut store, &matching).unwrap(),
        RunOutcome::Succeeded(json!({ "commit": SHA }))
    );
    assert_eq!(matching.adapter.dispatches.load(Ordering::SeqCst), 1);
}

#[test]
fn nested_drain_hooks_replay_each_epoch_after_suspend_wait() {
    let dir = tempdir().unwrap();
    let source = SUSPEND_WORKFLOW.replace(
        "  step wt",
        r#"  let items = ["first", "second"]
  step each = for_each item in items with (max_items: 2) {
    hook cleanup_epoch on_drain() for suspend_wf {
      step notify_epoch = call notify.send@1(recipient: policy.owners, message: item, timeout: 30s)
    }
    yield item
  }
  step wt"#,
    );
    let program = compile(dir.path(), &source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let host = MockHost::new("suspend_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "drain-run",
        "suspend_wf",
        &program.ir().ir_digest,
    );
    let inputs = json!({ "repo": REPO });
    let resume = |store: &mut Store| resume_suspend_workflow(&program, store, &run, &host, &inputs);
    let parked = resume(&mut store).unwrap();
    assert!(matches!(parked, RunOutcome::Suspended(_)));
    assert!(host.adapter.notify_messages.borrow().is_empty());
    let parent = store
        .checkpoint(&run.run_id, &FrameKey::new("fk1:each").unwrap())
        .unwrap()
        .unwrap();
    let checkpoint: Value = serde_json::from_slice(&parent).unwrap();

    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(resume(&mut store).unwrap(), parked);
    assert!(host.adapter.notify_messages.borrow().is_empty());
    *host.adapter.poll_result.borrow_mut() = Some(json!({ "commit_sha": SHA }));
    let outcome = RunOutcome::Succeeded(json!({ "commit": SHA }));
    assert_eq!(resume(&mut store).unwrap(), outcome);
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        ["first", "second"]
    );
    for epoch in 0..2 {
        let frame = FrameKey::new(format!(
            "fk1:$drain/$hook/each@{epoch}/cleanup_epoch/notify_epoch"
        ))
        .unwrap();
        assert!(store.checkpoint(&run.run_id, &frame).unwrap().is_some());
    }
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(resume(&mut store).unwrap(), outcome);
    assert_eq!(resume(&mut store).unwrap(), outcome);
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        ["first", "second"]
    );
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 4);

    let schema: Value = serde_json::from_str(include_str!(
        "../../../schemas/afl-structural-checkpoint-v7.json"
    ))
    .unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&checkpoint), "{checkpoint}");
    assert_eq!(checkpoint["drain_hooks"].as_array().unwrap().len(), 2);
    assert_eq!(
        checkpoint["drain_hooks"][0]["captured"].get("decision_hook"),
        Some(&Value::Null)
    );

    let mut with_roots = checkpoint.clone();
    with_roots["drain_hooks"][0]["captured"]["bench_roots"] = json!({ "step": "fk1:suite" });
    with_roots["drain_hooks"][0]["captured"]["exit_bench_roots"] = json!({ "$exit": "fk1:suite" });
    assert!(validator.is_valid(&with_roots), "{with_roots}");

    for field in ["bench_roots", "exit_bench_roots"] {
        let mut missing = checkpoint.clone();
        missing["drain_hooks"][0]["captured"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(!validator.is_valid(&missing), "accepted missing {field}");

        let mut non_string = checkpoint.clone();
        non_string["drain_hooks"][0]["captured"][field] = json!({ "step": 42 });
        assert!(
            !validator.is_valid(&non_string),
            "accepted a non-string value in {field}"
        );
    }

    let mut no_decision = checkpoint.clone();
    no_decision["drain_hooks"][0]["captured"]
        .as_object_mut()
        .unwrap()
        .remove("decision_hook");
    assert!(!validator.is_valid(&no_decision));
    for bad_trigger in [
        json!("approve"),
        json!(["notify", "wrong"]),
        json!([1, "fk1:approve"]),
        json!(["notify", "fk1:approve", true]),
    ] {
        let mut bad = checkpoint.clone();
        bad["drain_hooks"][0]["captured"]["decision_hook"] = bad_trigger;
        assert!(!validator.is_valid(&bad));
    }
    let mut known = checkpoint.clone();
    known["drain_hooks"][0]["captured"]["decision_hook"] = json!(["notify", "fk1:approve"]);
    assert!(validator.is_valid(&known));
    let mut unknown = checkpoint.clone();
    unknown["drain_hooks"][0]["captured"]["unknown"] = json!({});
    assert!(!validator.is_valid(&unknown), "accepted an unknown key");

    for (field, run_id) in [
        ("hook_trigger", "missing-trigger"),
        ("decision_hook", "missing-decision"),
    ] {
        let mut malformed = checkpoint.clone();
        malformed["drain_hooks"][0]["captured"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(!validator.is_valid(&malformed));
        let other_run = admit_run(
            &mut store,
            &host.trust,
            run_id,
            "suspend_wf",
            &program.ir().ir_digest,
        );
        store
            .record_checkpoint(
                &other_run.run_id,
                &FrameKey::new("fk1:each").unwrap(),
                &serde_json::to_vec(&malformed).unwrap(),
            )
            .unwrap();
        assert!(matches!(
            resume_suspend_workflow(&program, &mut store, &other_run, &host, &inputs),
            Err(ReduceError::Json(_))
        ));
    }
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 4);
}

#[test]
fn same_boot_utc_rollback_is_refused_after_reopen_before_authorization() {
    let dir = tempdir().unwrap();
    let program = compile(dir.path(), SUSPEND_WORKFLOW);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let host = MockHost::new("suspend_wf");
    let admit = |store: &mut Store, run_id| {
        admit_run(
            store,
            &host.trust,
            run_id,
            "suspend_wf",
            &program.ir().ir_digest,
        )
    };
    let run = admit(&mut store, "clock-run");
    let other_run = admit(&mut store, "other-clock-run");
    let inputs = json!({ "repo": REPO });
    let resume =
        |store: &mut Store, run| resume_suspend_workflow(&program, store, run, &host, &inputs);

    host.clock.borrow_mut().boot_ms += 1_000;
    host.clock.borrow_mut().utc_upper_ms = NOW + 900;
    let parked = resume(&mut store, &run).unwrap();
    assert!(matches!(parked, RunOutcome::Suspended(_)));
    drop(store);
    let mut store = Store::open(&path).unwrap();

    // This raw UTC increases but is below the previous conservative projection (NOW + 1101).
    host.clock.borrow_mut().boot_ms += 100;
    host.clock.borrow_mut().utc_upper_ms = NOW + 950;
    assert_eq!(resume(&mut store, &run).unwrap(), parked);
    drop(store);
    let mut store = Store::open(&path).unwrap();

    host.clock.borrow_mut().boot_ms += 100;
    host.clock.borrow_mut().utc_upper_ms = NOW + 949;
    let counts = adapter_counts(&host);
    let authorizations = host.authorizations.load(Ordering::SeqCst);
    assert!(matches!(
        resume(&mut store, &run),
        Err(ReduceError::Deadline)
    ));
    assert_eq!(adapter_counts(&host), counts);
    assert_eq!(host.authorizations.load(Ordering::SeqCst), authorizations);
    assert!(matches!(
        resume(&mut store, &other_run).unwrap(),
        RunOutcome::Suspended(_)
    ));
    host.clock.borrow_mut().utc_upper_ms = NOW + 950;
    assert_eq!(resume(&mut store, &run).unwrap(), parked);
}

#[test]
fn store_refuses_previous_run_clock_layout() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    drop(Store::create(&path).unwrap());
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "ALTER TABLE run_clocks DROP COLUMN last_raw_utc_ms;
         DROP TABLE store_identity;
         CREATE TABLE store_identity (
             format TEXT PRIMARY KEY CHECK (format = 'afl/store@26')
         ) STRICT, WITHOUT ROWID;
         INSERT INTO store_identity VALUES ('afl/store@26');
         PRAGMA user_version = 26;",
    )
    .unwrap();
    drop(db);
    let bytes = fs::read(&path).unwrap();
    assert!(matches!(
        Store::open(&path),
        Err(StorageError::Unrecognized)
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn suspend_wait_crash_recovery_initiating_suspended_and_timeout() {
    let dir = tempdir().unwrap();
    let program = compile(dir.path(), SUSPEND_WORKFLOW);
    let inputs = json!({ "repo": REPO });
    let policy = json!({ "allowed_repos": [REPO] });
    let env = json!({});

    // --- Scenario A: Crash during Initiating, then crash during Suspended, then callback completes ---
    let store_path = dir.path().join("store-crash.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let host = MockHost::new("suspend_wf");
    host.adapter
        .initiate_fail_once
        .store(true, Ordering::SeqCst);
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-sw-crash",
        "suspend_wf",
        &program.ir().ir_digest,
    );

    // Attempt 1: Initiating persisted, then simulated crash during RPC.
    let err = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host.policy,
            },
            &host,
        )
        .unwrap_err();
    assert!(matches!(err, ReduceError::UncertainDispatch { .. }));

    // Simulate process restart by dropping and reopening Store from disk.
    drop(store);
    let mut store = Store::open(&store_path).unwrap();

    let wait = |store: &Store, key: &EffectKey| store.suspend_wait(key).unwrap().unwrap();
    // Restart on a different boot with a reset counter, while Initiating is durable.
    *host.clock.borrow_mut() = ClockEvidence {
        boot_id: "boot-2".into(),
        boot_ms: 7,
        utc_upper_ms: NOW + 45_000,
        utc_lower_ms: NOW + 45_000,
    };
    let suspended_1 = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host.policy,
            },
            &host,
        )
        .unwrap();
    let key_1 = match suspended_1 {
        RunOutcome::Suspended(key) => key,
        other => panic!("expected Suspended, got {other:?}"),
    };
    assert_eq!(
        host.adapter.reconcile_calls.load(Ordering::SeqCst),
        0,
        "the tag operation has no compiled reconciliation allowance"
    );
    assert_eq!(
        host.adapter.dispatches.load(Ordering::SeqCst),
        2,
        "recovery must not resend the claimed initiation"
    );

    let effect_key = EffectKey {
        authority_instance_id: key_1.authority_instance_id.clone(),
        effect_id: key_1.effect_id.clone(),
    };
    let durable = wait(&store, &effect_key);
    assert_eq!(durable.boot_id, "boot-1");
    assert_eq!(durable.deadline_anchor_boot_ms, 361_000);
    assert_eq!(durable.suspend_deadline_boot_ms, None);
    assert_eq!(durable.suspend_deadline_utc_hi_ms, Some(NOW + 378_519));
    assert!(durable.suspend_deadline_utc_hi_ms.unwrap() < durable.deadline_anchor_utc_hi_ms);
    // Reopen on a third boot while Suspended.
    drop(store);
    let mut store = Store::open(&store_path).unwrap();
    *host.clock.borrow_mut() = ClockEvidence {
        boot_id: "boot-3".into(),
        boot_ms: 3,
        utc_upper_ms: NOW + 105_000,
        utc_lower_ms: NOW + 105_000,
    };
    let suspended_2 = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host.policy,
            },
            &host,
        )
        .unwrap();
    let key_2 = match suspended_2 {
        RunOutcome::Suspended(key) => key,
        other => panic!("expected Suspended on replay before deadline, got {other:?}"),
    };
    assert_eq!(key_1.host_wait_token, key_2.host_wait_token);
    assert_eq!(
        key_1.suspend_deadline_boot_ms,
        key_2.suspend_deadline_boot_ms
    );

    assert_eq!(
        key_2.suspend_deadline_utc_hi_ms,
        key_1.suspend_deadline_utc_hi_ms
    );
    // Reject a rollback against the most recent boot, even after reopening.
    drop(store);
    let mut store = Store::open(&store_path).unwrap();
    let good_clock = host.clock.borrow().clone();
    for clock in [
        ClockEvidence {
            boot_id: "boot-4".into(),
            boot_ms: 1,
            utc_upper_ms: NOW + 104_000,
            utc_lower_ms: NOW + 104_000,
        },
        ClockEvidence {
            boot_id: "".into(),
            ..good_clock.clone()
        },
        ClockEvidence {
            boot_ms: 2,
            ..good_clock.clone()
        },
        ClockEvidence {
            utc_upper_ms: -1,
            ..good_clock.clone()
        },
    ] {
        *host.clock.borrow_mut() = clock;
        let error = program
            .execute_admitted(
                &mut store,
                AdmittedExecution {
                    run: &run,
                    inputs: &inputs,
                    policy: &policy,
                    env: &env,
                    execution: &host.policy,
                },
                &host,
            )
            .unwrap_err();
        assert!(matches!(error, ReduceError::Deadline));
    }
    *host.clock.borrow_mut() = good_clock;
    // Deliver a buffered callback using the same effect and grant charge.
    *host.adapter.poll_result.borrow_mut() = Some(json!({ "commit_sha": SHA }));
    let done = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host.policy,
            },
            &host,
        )
        .unwrap();
    assert_eq!(done, RunOutcome::Succeeded(json!({ "commit": SHA })));
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .grant_usage(&run.run_id, &FrameKey::new("fk1:tag_grant").unwrap())
            .unwrap(),
        Some((1, 1))
    );

    // --- Scenario B: Host reboot UTC anchor fallback + Phase-2 timeout fires on_timeout hook ---
    let store_to_path = dir.path().join("store-timeout.sqlite");
    let mut store_to = Store::create(&store_to_path).unwrap();
    let host_to = MockHost::new("suspend_wf");
    let run_to = admit_run(
        &mut store_to,
        &host_to.trust,
        "run-sw-timeout",
        "suspend_wf",
        &program.ir().ir_digest,
    );
    let parked = program
        .execute_admitted(
            &mut store_to,
            AdmittedExecution {
                run: &run_to,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host_to.policy,
            },
            &host_to,
        )
        .unwrap();
    let key_to = match parked {
        RunOutcome::Suspended(key) => key,
        other => panic!("expected Suspended, got {other:?}"),
    };

    drop(store_to);
    let mut store_to = Store::open(&store_to_path).unwrap();
    *host_to.clock.borrow_mut() = ClockEvidence {
        boot_id: "boot-timeout".into(),
        boot_ms: 1,
        utc_upper_ms: key_to.suspend_deadline_utc_hi_ms + 1_000,
        utc_lower_ms: key_to.suspend_deadline_utc_hi_ms + 1_000,
    };
    let timed_out = program
        .execute_admitted(
            &mut store_to,
            AdmittedExecution {
                run: &run_to,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &host_to.policy,
            },
            &host_to,
        )
        .unwrap();
    assert_eq!(
        timed_out,
        RunOutcome::Escalated("suspend_wait_timeout".into())
    );
    assert_eq!(
        host_to.adapter.notify_messages.borrow().as_slice(),
        &["suspend_timeout_hook"]
    );
}

const RECONCILE_WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow reconcile_wait {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    number: Int<1..9>
    head: git.Sha
  }
  limits { max_wall: 12m, max_active_wall: 40s }
  hook timeout_marker on_timeout(target: wait_merge) for reconcile_wait {
    step alert = call notify.send@1(recipient: policy.owners, message: "reconcile_timeout", timeout: 1s)
  }
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: in.number, head_sha: in.head, timeout: 1s)
  step approve = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.owners, exclude: [pr.contributors], expires: 10m, bind: [in.repo, in.number, pr.base_branch, pr.base_sha, in.head, pr.diff_digest])
  require approve is "yes" else cancel("denied")
  step wait_merge = call git.merge@1(
    repo: in.repo
    pr_number: in.number
    base_branch: pr.base_branch
    base_sha: pr.base_sha
    head_sha: in.head
    diff_digest: pr.diff_digest
    endorse_with: approve
    execution_mode: "suspend_wait"
    suspend_timeout: 5s
    reconcile_timeout: 2s
    timeout: 10s
  )
  outputs { commit: wait_merge.commit_sha }
}
"#;

struct ReconcileFixture {
    _dir: tempfile::TempDir,
    program: Program,
    host: MockHost,
    path: PathBuf,
    run: RunContext,
}

impl ReconcileFixture {
    fn new(retry_timing: &str) -> (Self, Store) {
        let dir = tempdir().unwrap();
        let program = compile(
            dir.path(),
            &RECONCILE_WORKFLOW.replace(
                "    reconcile_timeout: 2s",
                &format!("    reconcile_timeout: 2s{retry_timing}"),
            ),
        );
        let mut host = MockHost::with_trust(trust_with_git_operations(
            "reconcile_wait",
            "owners",
            "",
            &[("merge", MERGE_OP), ("fetch_pr", FETCH_PR_OP)],
        ));
        for (operation, comparable) in [(MERGE_OP, TAG_OP), (FETCH_PR_OP, CHECKOUT_OP)] {
            let pin = host.policy.operations[comparable].clone();
            host.policy.operations.insert(operation.into(), pin);
        }
        let path = dir.path().join("store.sqlite");
        let mut store = Store::create(&path).unwrap();
        let run = admit_run(
            &mut store,
            &host.trust,
            "reconcile-run",
            "reconcile_wait",
            &program.ir().ir_digest,
        );
        (
            Self {
                _dir: dir,
                program,
                host,
                path,
                run,
            },
            store,
        )
    }

    fn resume(&self, store: &mut Store) -> ReduceResult<RunOutcome> {
        self.program.execute_admitted(
            store,
            AdmittedExecution {
                run: &self.run,
                inputs: &json!({"repo": REPO, "number": 1, "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}),
                policy: &json!({"allowed_repos": [REPO]}),
                env: &json!({}),
                execution: &self.host.policy,
            },
            &self.host,
        )
    }

    fn approve_and_start(&self, store: &mut Store, uncertain: bool) -> EffectKey {
        let RunOutcome::Waiting(key) = self.resume(store).unwrap() else {
            panic!("expected a signed decision");
        };
        let (prepared, _) = approval::inspect(store, &key).unwrap();
        *self.host.response.borrow_mut() =
            Some(grant_response(&prepared, "yes", &[(MAINTAINER, 4)]));
        self.host
            .adapter
            .initiate_fail_once
            .store(uncertain, Ordering::SeqCst);
        let outcome = self.resume(store);
        if uncertain {
            assert!(matches!(
                outcome,
                Err(ReduceError::UncertainDispatch { .. })
            ));
        } else {
            assert!(matches!(outcome, Ok(RunOutcome::Suspended(_))));
        }
        let (_, DecisionStatus::Consumed { effect, .. }) = approval::inspect(store, &key).unwrap()
        else {
            panic!("expected a consumed signed decision");
        };
        effect
    }

    fn set_clock(&self, boot: &str, utc: i64) {
        *self.host.clock.borrow_mut() = ClockEvidence {
            boot_id: boot.into(),
            boot_ms: 1,
            utc_upper_ms: utc,
            utc_lower_ms: utc,
        };
    }

    fn reopen(&self, store: Store) -> Store {
        drop(store);
        Store::open(&self.path).unwrap()
    }
}

struct GrantWaitFixture {
    _dir: tempfile::TempDir,
    program: Program,
    host: MockHost,
    path: PathBuf,
    run: RunContext,
}

impl GrantWaitFixture {
    fn resume(&self, store: &mut Store) -> ReduceResult<RunOutcome> {
        resume_suspend_workflow(
            &self.program,
            store,
            &self.run,
            &self.host,
            &json!({"repo": REPO}),
        )
    }

    fn set_clock(&self, boot: &str, utc: i64) {
        *self.host.clock.borrow_mut() = ClockEvidence {
            boot_id: boot.into(),
            boot_ms: 1,
            utc_upper_ms: utc,
            utc_lower_ms: utc,
        };
    }
}

fn signed_grant_wait() -> (GrantWaitFixture, Store, EffectKey, GrantRecord) {
    let (fixture, store, grant) = signed_grant_interrupted(
        "CREATE TRIGGER stop BEFORE UPDATE OF launched ON operation_attempts
         BEGIN SELECT RAISE(ABORT, 'stop before launch'); END;",
    );
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    let key = db
        .query_row(
            "SELECT authority_instance_id, effect_id FROM suspend_waits WHERE run_id = ?1 AND op_id = ?2",
            [&fixture.run.run_id, TAG_OP],
            |row| Ok(EffectKey { authority_instance_id: row.get(0)?, effect_id: row.get(1)? }),
        )
        .unwrap();
    let wait = store.suspend_wait(&key).unwrap().unwrap();
    assert_eq!(wait.phase, SuspendWaitPhase::Initiating);
    assert!(grant.expires_at_ms < wait.deadline_anchor_utc_hi_ms);
    assert_eq!(
        store.grant_usage(&grant.run_id, &grant.frame).unwrap(),
        Some((1, 1))
    );
    (fixture, store, key, grant)
}

fn signed_grant_interrupted(trigger: &str) -> (GrantWaitFixture, Store, GrantRecord) {
    let source = SUSPEND_WORKFLOW
        .replace("target: wait_tag", "target: tag_grant")
        .replace(
            "  step tag_grant = grant(policy.owners)",
            r#"  step approve = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.owners, expires: 1m,
    bind: [["@af/git@1.tag@1"], { repo: in.repo }, 1, 7s])
  require approve is "yes" else cancel("declined")
  step tag_grant = grant(approve)"#,
        )
        .replace("expires: 25m", "expires: 7s");
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let program = compile(dir.path(), &source);
    let host = MockHost::with_trust(make_trust("suspend_wf", "owners", ""));
    let mut store = Store::create(&path).unwrap();
    let run = admit_run(
        &mut store,
        &host.trust,
        "grant-wait-run",
        "suspend_wf",
        &program.ir().ir_digest,
    );
    let fixture = GrantWaitFixture {
        _dir: dir,
        program,
        host,
        path,
        run,
    };
    let RunOutcome::Waiting(decision) = fixture.resume(&mut store).unwrap() else {
        panic!("expected a signed grant decision");
    };
    let (prepared, _) = approval::inspect(&store, &decision).unwrap();
    fixture
        .host
        .response
        .replace(Some(grant_response(&prepared, "yes", &[(MAINTAINER, 4)])));
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    db.execute_batch(trigger).unwrap();
    let outcome = fixture.resume(&mut store);
    assert!(
        matches!(outcome, Err(ReduceError::Store(StorageError::Sqlite(_)))),
        "{outcome:?}"
    );
    db.execute_batch("DROP TRIGGER stop").unwrap();

    let (_, DecisionStatus::Consumed { effect, .. }) =
        approval::inspect(&store, &decision).unwrap()
    else {
        panic!("expected a consumed grant decision");
    };
    let (issuance, _) = store.effect(&effect).unwrap().unwrap();
    assert_eq!(issuance.consumer.op_id, afl_ir::ISSUE_GRANT_OP);
    let grant = store
        .grant(&fixture.run.run_id, &issuance.frame)
        .unwrap()
        .unwrap();
    (fixture, store, grant)
}

fn grant_wait_attempt(db: &rusqlite::Connection, key: &EffectKey) -> (i64, i64, i64) {
    db.query_row(
        "SELECT launched, cost_microusd, tokens FROM operation_attempts
         WHERE authority_id = ?1 AND effect_id = ?2",
        [&key.authority_instance_id, &key.effect_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn grant_wait_journal(db: &rusqlite::Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    // Run-clock observations deliberately persist even on refusal.
    [
        "checkpoints",
        "effects",
        "operation_attempts",
        "suspend_waits",
        "grant_ledger",
    ]
    .into_iter()
    .map(|table| {
        let mut stmt = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
            .unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    })
    .collect()
}

fn assert_grant_wait_refused(corrupt: &str, expected: fn(&ReduceResult<RunOutcome>) -> bool) {
    // Use fresh signed state on each side of expiry even if recovery mutates it.
    let mut failures = Vec::new();
    for (offset, repetitions) in [(0, 2), (-1, 1)] {
        let (fixture, store, key, grant) = signed_grant_wait();
        assert_eq!(
            store.effect(&key).unwrap().unwrap().1,
            EffectState::Reserved
        );
        let wait = store.suspend_wait(&key).unwrap().unwrap();
        assert_eq!(wait.initiate_reconciliation, SuspendProbeUsage::default());
        assert_eq!(wait.timeout_reconciliation, SuspendProbeUsage::default());
        drop(store);
        let db = rusqlite::Connection::open(&fixture.path).unwrap();
        assert_eq!(grant_wait_attempt(&db, &key).0, 0);
        assert_eq!(
            db.execute(corrupt, [&key.authority_instance_id, &key.effect_id])
                .unwrap(),
            1
        );
        let journal = grant_wait_journal(&db);
        let counts = adapter_counts(&fixture.host);
        assert_eq!(counts, [1, 1, 1, 0]);
        fixture.set_clock("boot-grant-recovery", grant.expires_at_ms + offset);
        for attempt in 1..=repetitions {
            let mut store = Store::open(&fixture.path).unwrap();
            let outcome = fixture.resume(&mut store);
            let actual_counts = adapter_counts(&fixture.host);
            let hooks = fixture.host.adapter.notify_messages.borrow();
            let journal_changed = grant_wait_journal(&db) != journal;
            if !expected(&outcome)
                || actual_counts != counts
                || !hooks.is_empty()
                || journal_changed
            {
                failures.push(format!("expiry offset {offset}, attempt {attempt}: {outcome:?}, counts {actual_counts:?}, hooks {hooks:?}, journal changed: {journal_changed}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn grant_backed_wait_refuses_zero_probe_suspended_without_launch() {
    assert_grant_wait_refused(
        "UPDATE suspend_waits SET phase = 'suspended',
             suspend_deadline_boot_ms = deadline_anchor_boot_ms,
             suspend_deadline_utc_hi_ms = deadline_anchor_utc_hi_ms
         WHERE authority_instance_id = ?1 AND effect_id = ?2",
        |result| {
            matches!(
                result,
                Err(ReduceError::Store(StorageError::Conflict(
                    "suspend_wait suspended without recorded launch"
                )))
            )
        },
    );
}

#[test]
fn grant_backed_wait_refuses_missing_charge() {
    assert_grant_wait_refused(
        "DELETE FROM grant_ledger WHERE authority_instance_id = ?1 AND effect_id = ?2",
        |result| {
            matches!(
                result,
                Err(ReduceError::Store(StorageError::Missing("grant charge")))
            )
        },
    );
}

#[test]
fn grant_backed_wait_refuses_direct_charge_retry_when_charge_is_missing() {
    let mut failures = Vec::new();
    for offset in [-1, 0] {
        // Each side of expiry starts with the same signed, unlaunched wait.
        let (fixture, mut store, key, grant) = signed_grant_wait();
        let (effect, state) = store.effect(&key).unwrap().unwrap();
        assert_eq!(state, EffectState::Reserved);
        let mut request = GrantChargeRequest {
            key: &key,
            run_id: &grant.run_id,
            grant_frame: &grant.frame,
            call_frame: &effect.frame,
            op_id: TAG_OP,
            now_ms: grant.expires_at_ms - 1,
        };
        assert_eq!(
            store.charge_grant(&request).unwrap(),
            GrantChargeOutcome::Replayed {
                used: 1,
                max_sends: 1,
            }
        );
        request.now_ms = grant.expires_at_ms;
        assert!(matches!(
            store.charge_grant(&request),
            Err(StorageError::GrantExpired)
        ));
        drop(store);

        let db = rusqlite::Connection::open(&fixture.path).unwrap();
        assert_eq!(grant_wait_attempt(&db, &key).0, 0);
        assert_eq!(
            db.execute(
                "DELETE FROM grant_ledger WHERE authority_instance_id = ?1 AND effect_id = ?2",
                [&key.authority_instance_id, &key.effect_id],
            )
            .unwrap(),
            1
        );
        let journal = grant_wait_journal(&db);
        let data_version =
            || db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
        let version = data_version().unwrap();
        let counts = adapter_counts(&fixture.host);
        assert_eq!(counts, [1, 1, 1, 0]);
        request.now_ms = grant.expires_at_ms + offset;
        for attempt in 1..=2 {
            let mut store = Store::open(&fixture.path).unwrap();
            let usage_before = store.grant_usage(&grant.run_id, &grant.frame).unwrap();
            let outcome = store.charge_grant(&request);
            drop(store);

            let usage = Store::open(&fixture.path)
                .unwrap()
                .grant_usage(&grant.run_id, &grant.frame)
                .unwrap();
            let actual_counts = adapter_counts(&fixture.host);
            let hooks = fixture.host.adapter.notify_messages.borrow();
            let journal_changed = grant_wait_journal(&db) != journal;
            let store_changed = data_version().unwrap() != version;
            if !matches!(outcome, Err(StorageError::Missing("grant charge")))
                || usage_before != Some((0, 1))
                || usage != Some((0, 1))
                || actual_counts != counts
                || !hooks.is_empty()
                || journal_changed
                || store_changed
            {
                failures.push(format!(
                    "expiry offset {offset}, attempt {attempt}: {outcome:?}, usage {usage_before:?} -> {usage:?}, counts {actual_counts:?}, hooks {hooks:?}, journal changed: {journal_changed}, Store changed: {store_changed}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn grant_backed_wait_expires_before_reservation() {
    let (fixture, store, grant) = signed_grant_interrupted(
        "CREATE TRIGGER stop BEFORE INSERT ON grant_ledger
         BEGIN SELECT RAISE(ABORT, 'stop before charge'); END;",
    );
    drop(store);
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    let counts = adapter_counts(&fixture.host);
    // With no wait to carry a reboot anchor, advance on the original boot.
    {
        let mut clock = fixture.host.clock.borrow_mut();
        clock.utc_upper_ms = grant.expires_at_ms;
        clock.utc_lower_ms = grant.expires_at_ms;
    }
    for _ in 0..2 {
        let mut store = Store::open(&fixture.path).unwrap();
        assert_eq!(
            fixture.resume(&mut store).unwrap(),
            RunOutcome::Escalated("grant_expired".into())
        );
        assert_eq!(
            store.grant_usage(&grant.run_id, &grant.frame).unwrap(),
            Some((0, 1))
        );
        for table in ["effects", "suspend_waits"] {
            assert_eq!(
                db.query_row(
                    &format!("SELECT count(*) FROM {table} WHERE op_id = ?1"),
                    [TAG_OP],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
        assert_eq!(
            adapter_counts(&fixture.host),
            [counts[0] + 1, counts[1], counts[2], counts[3]]
        );
        assert_eq!(
            *fixture.host.adapter.notify_messages.borrow(),
            ["suspend_timeout_hook"]
        );
    }
}

#[test]
fn grant_backed_wait_refuses_spent_probe_without_launch_across_expiry() {
    let (fixture, store, key, grant) = signed_grant_wait();
    let (effect, state) = store.effect(&key).unwrap().unwrap();
    assert_eq!(state, EffectState::Reserved);
    drop(store);

    // The compiler permits grants for tags, whose compiled probe allowance is zero.
    // Seed a structurally valid spent probe on the real, unlaunched grant wait.
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE suspend_waits
             SET reconcile_active_bound_ms = 4400, reconcile_timeout_ms = 2000,
                 reconcile_cancel_grace_ms = 200, initiate_probes = 1, initiate_reserved_ms = 2200
             WHERE authority_instance_id = ?1 AND effect_id = ?2",
            [&key.authority_instance_id, &key.effect_id],
        )
        .unwrap(),
        1
    );
    let store = Store::open(&fixture.path).unwrap();
    let wait = store.suspend_wait(&key).unwrap().unwrap();
    assert_eq!(wait.phase, SuspendWaitPhase::Initiating);
    assert_eq!(
        wait.initiate_reconciliation,
        SuspendProbeUsage {
            attempts: 1,
            reserved_ms: 2_200
        }
    );
    assert_eq!(wait.timeout_reconciliation, SuspendProbeUsage::default());
    assert_eq!(wait.result, None);
    drop(store);
    let attempt = grant_wait_attempt(&db, &key);
    assert_eq!(attempt.0, 0);
    let counts = adapter_counts(&fixture.host);
    assert_eq!(counts, [1, 1, 1, 0]);
    for (boot, utc) in [
        ("before-grant-expiry", grant.expires_at_ms - 1),
        ("after-grant-expiry", grant.expires_at_ms + 1),
    ] {
        fixture.set_clock(boot, utc);
        for _ in 0..3 {
            let mut store = Store::open(&fixture.path).unwrap();
            let outcome = fixture.resume(&mut store);
            assert!(
                matches!(
                    outcome,
                    Err(ReduceError::Store(StorageError::Conflict(
                        "suspend_wait probe without recorded launch"
                    )))
                ),
                "{boot}: {outcome:?}"
            );
            assert_eq!(store.suspend_wait(&key).unwrap(), Some(wait.clone()));
            assert_eq!(
                store.effect(&key).unwrap(),
                Some((effect.clone(), EffectState::Reserved))
            );
            assert_eq!(
                store.grant_usage(&grant.run_id, &grant.frame).unwrap(),
                Some((1, 1))
            );
            assert_eq!(grant_wait_attempt(&db, &key), attempt);
            assert_eq!(adapter_counts(&fixture.host), counts);
            assert!(fixture.host.adapter.notify_messages.borrow().is_empty());
        }
    }
}

#[test]
fn grant_backed_wait_refuses_mismatched_identity_at_expiry() {
    let (fixture, store, key, grant) = signed_grant_wait();
    let effect = store.effect(&key).unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE suspend_waits SET host_wait_token = 'wrong-token'
             WHERE authority_instance_id = ?1 AND effect_id = ?2",
            [&key.authority_instance_id, &key.effect_id],
        )
        .unwrap(),
        1
    );
    let counts = adapter_counts(&fixture.host);
    let attempt = grant_wait_attempt(&db, &key);
    fixture.set_clock("expired-grant", grant.expires_at_ms + 1);
    let mut store = Store::open(&fixture.path).unwrap();
    let wait = store.suspend_wait(&key).unwrap();
    assert!(matches!(
        fixture.resume(&mut store),
        Err(ReduceError::Store(StorageError::Conflict(
            "suspend_wait identity mismatch"
        )))
    ));
    assert_eq!(store.suspend_wait(&key).unwrap(), wait);
    assert_eq!(store.effect(&key).unwrap(), effect);
    assert_eq!(
        store.grant_usage(&grant.run_id, &grant.frame).unwrap(),
        Some((1, 1))
    );
    assert_eq!(grant_wait_attempt(&db, &key), attempt);
    assert_eq!(adapter_counts(&fixture.host), counts);
    assert!(fixture.host.adapter.notify_messages.borrow().is_empty());
}

#[test]
fn grant_backed_wait_times_out_and_replays_valid_expiry() {
    let (fixture, store, key, grant) = signed_grant_wait();
    let effect = store.effect(&key).unwrap();
    let mut wait = store.suspend_wait(&key).unwrap().unwrap();
    wait.phase = SuspendWaitPhase::TimedOut;
    drop(store);
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    let attempt = grant_wait_attempt(&db, &key);
    assert_eq!(attempt.0, 0);
    let [dispatches, prepares, polls, probes] = adapter_counts(&fixture.host);
    fixture.set_clock("expired-grant", grant.expires_at_ms + 1);
    for _ in 0..3 {
        let mut store = Store::open(&fixture.path).unwrap();
        assert_eq!(
            fixture.resume(&mut store).unwrap(),
            RunOutcome::Escalated("grant_expired".into())
        );
        assert_eq!(store.suspend_wait(&key).unwrap(), Some(wait.clone()));
        assert_eq!(store.effect(&key).unwrap(), effect);
        assert_eq!(
            store.grant_usage(&grant.run_id, &grant.frame).unwrap(),
            Some((1, 1))
        );
        assert_eq!(grant_wait_attempt(&db, &key), attempt);
        assert_eq!(
            adapter_counts(&fixture.host),
            [dispatches + 1, prepares, polls, probes]
        );
        assert_eq!(
            *fixture.host.adapter.notify_messages.borrow(),
            ["suspend_timeout_hook"]
        );
    }
}

#[test]
fn reboot_reconciliation_keeps_compiled_and_remaining_run_bounds() {
    let (fixture, mut store) = ReconcileFixture::new("");
    let key = fixture.approve_and_start(&mut store, false);
    assert_eq!(
        store
            .suspend_wait(&key)
            .unwrap()
            .unwrap()
            .reconcile_active_bound_ms,
        2_000
    );
    let mut store = fixture.reopen(store);
    fixture.set_clock("recovery", NOW + 719_500);
    fixture
        .host
        .adapter
        .probe_faults
        .borrow_mut()
        .push_back(ProbeFault::Error);
    assert!(matches!(
        fixture.resume(&mut store),
        Err(ReduceError::UncertainDispatch { .. })
    ));
    assert_eq!(
        *fixture.host.adapter.reconcile_timeouts.borrow(),
        [Duration::from_millis(500)]
    );
    let wait = store.suspend_wait(&key).unwrap().unwrap();
    assert_eq!(
        wait.timeout_reconciliation,
        SuspendProbeUsage {
            attempts: 1,
            reserved_ms: 500
        }
    );
    assert_eq!(wait.phase, SuspendWaitPhase::Suspended);
    assert!(fixture.host.adapter.notify_messages.borrow().is_empty());

    fixture.set_clock("recovery-again", NOW + 719_900);
    let mut store = fixture.reopen(store);
    assert!(matches!(
        fixture.resume(&mut store),
        Err(ReduceError::UnknownOutcome(_))
    ));
    assert_eq!(
        fixture.host.adapter.reconcile_calls.load(Ordering::SeqCst),
        1
    );
    assert_eq!(fixture.host.adapter.dispatches.load(Ordering::SeqCst), 3);
    let wait = store.suspend_wait(&key).unwrap().unwrap();
    assert_eq!(wait.phase, SuspendWaitPhase::TimedOut);
    assert_eq!(wait.timeout_reconciliation.reserved_ms, 500);
    assert_eq!(
        *fixture.host.adapter.notify_messages.borrow(),
        ["reconcile_timeout"]
    );
    fixture.host.clock.borrow_mut().utc_upper_ms = NOW + 720_000;
    assert!(matches!(
        fixture.resume(&mut store),
        Err(ReduceError::Deadline)
    ));
}

#[test]
fn suspend_probe_errors_and_interruptions_share_allowance_across_phases() {
    let timeout_slot = SuspendProbeUsage {
        attempts: 1,
        reserved_ms: 2_200,
    };
    for (initiation_fault, timeout_fault, initiate_ms) in [
        (ProbeFault::Error, ProbeFault::Interrupt, 2_200),
        (ProbeFault::Interrupt, ProbeFault::Error, 700),
    ] {
        let (fixture, mut store) =
            ReconcileFixture::new("\n    retries: 1\n    cancel_grace: 200ms");
        let key = fixture.approve_and_start(&mut store, true);
        let initial = store.suspend_wait(&key).unwrap().unwrap();
        assert_eq!(initial.phase, SuspendWaitPhase::Initiating);
        assert_eq!(initial.reconcile_active_bound_ms, 4_400);
        if initiate_ms < 2_200 {
            fixture.set_clock(
                "initiation-recovery",
                initial.deadline_anchor_utc_hi_ms - initiate_ms,
            );
        }
        let initiation_slot = SuspendProbeUsage {
            attempts: 1,
            reserved_ms: u64::try_from(initiate_ms).unwrap(),
        };

        let adapter = &fixture.host.adapter;
        let assert_failed_probe = |store: &mut Store, fault| {
            adapter.probe_faults.borrow_mut().push_back(fault);
            match fault {
                ProbeFault::Error => assert!(matches!(
                    fixture.resume(store),
                    Err(ReduceError::UncertainDispatch { source, .. })
                        if matches!(*source, ReduceError::Invalid("injected probe failure"))
                )),
                ProbeFault::Interrupt => {
                    let interruption = catch_unwind(AssertUnwindSafe(|| fixture.resume(store)));
                    assert_eq!(
                        interruption.unwrap_err().downcast_ref::<&str>().copied(),
                        Some("injected interruption inside reserved probe"),
                    );
                }
            }
            assert_eq!(adapter.dispatches.load(Ordering::SeqCst), 2);
            assert!(adapter.notify_messages.borrow().is_empty());
        };

        store = fixture.reopen(store);
        assert_failed_probe(&mut store, initiation_fault);
        let wait = store.suspend_wait(&key).unwrap().unwrap();
        assert_eq!(wait.phase, SuspendWaitPhase::Initiating);
        assert_eq!(wait.initiate_reconciliation, initiation_slot);
        assert_eq!(wait.timeout_reconciliation, SuspendProbeUsage::default());

        store = fixture.reopen(store);
        let RunOutcome::Suspended(parked) = fixture.resume(&mut store).unwrap() else {
            panic!("expected a parked wait after initiation recovery exhausted");
        };
        assert_eq!(parked.host_wait_token, initial.host_wait_token);
        assert_eq!(adapter.reconcile_calls.load(Ordering::SeqCst), 1);

        fixture.set_clock("timeout", parked.suspend_deadline_utc_hi_ms + 1);
        store = fixture.reopen(store);
        assert_failed_probe(&mut store, timeout_fault);
        let wait = store.suspend_wait(&key).unwrap().unwrap();
        assert_eq!(wait.phase, SuspendWaitPhase::Suspended);
        assert_eq!(wait.initiate_reconciliation, initiation_slot);
        assert_eq!(wait.timeout_reconciliation, timeout_slot);

        for _ in 0..3 {
            store = fixture.reopen(store);
            assert!(matches!(
                fixture.resume(&mut store),
                Err(ReduceError::UnknownOutcome(_))
            ));
            let wait = store.suspend_wait(&key).unwrap().unwrap();
            assert_eq!(wait.phase, SuspendWaitPhase::TimedOut);
            assert_eq!(wait.host_wait_token, initial.host_wait_token);
            assert_eq!(wait.initiate_reconciliation, initiation_slot);
            assert_eq!(wait.timeout_reconciliation, timeout_slot);
            assert!(
                wait.initiate_reconciliation.reserved_ms + wait.timeout_reconciliation.reserved_ms
                    <= initial.reconcile_active_bound_ms
            );
            assert_eq!(wait.result, None);
            assert_eq!(
                store.effect(&key).unwrap().unwrap().1,
                EffectState::Ambiguous
            );
            assert_eq!(*adapter.notify_messages.borrow(), ["reconcile_timeout"]);
            assert_eq!(adapter.dispatches.load(Ordering::SeqCst), 3);
            assert_eq!(
                *adapter.reconcile_timeouts.borrow(),
                [
                    Duration::from_millis(initiation_slot.reserved_ms - 200),
                    Duration::from_secs(2)
                ]
            );
        }
    }
}

#[test]
fn uncertain_initiation_with_zero_retries_preserves_timeout_probe() {
    for recover_before_timeout in [false, true] {
        let (fixture, mut store) = ReconcileFixture::new("");
        let key = fixture.approve_and_start(&mut store, true);
        let wait = store.suspend_wait(&key).unwrap().unwrap();
        let deadline = if recover_before_timeout {
            store = fixture.reopen(store);
            let RunOutcome::Suspended(parked) = fixture.resume(&mut store).unwrap() else {
                panic!("expected a parked wait with the only probe held for timeout");
            };
            assert_eq!(parked.host_wait_token, wait.host_wait_token);
            store = fixture.reopen(store);
            assert_eq!(
                fixture.resume(&mut store).unwrap(),
                RunOutcome::Suspended(parked.clone())
            );
            parked.suspend_deadline_utc_hi_ms
        } else {
            wait.deadline_anchor_utc_hi_ms
        };
        assert!(fixture.host.adapter.reconcile_timeouts.borrow().is_empty());
        fixture.set_clock("timeout-after-uncertain-send", deadline + 1);
        *fixture.host.adapter.reconcile_result.borrow_mut() = Some(json!({ "commit_sha": SHA }));
        for _ in 0..3 {
            store = fixture.reopen(store);
            assert_eq!(
                fixture.resume(&mut store).unwrap(),
                RunOutcome::Succeeded(json!({"commit": SHA}))
            );
            let wait = store.suspend_wait(&key).unwrap().unwrap();
            assert_eq!(wait.phase, SuspendWaitPhase::Completed);
            assert_eq!(wait.initiate_reconciliation, SuspendProbeUsage::default());
            assert_eq!(
                wait.timeout_reconciliation,
                SuspendProbeUsage {
                    attempts: 1,
                    reserved_ms: 2_000
                }
            );
            assert_eq!(fixture.host.adapter.dispatches.load(Ordering::SeqCst), 2);
            assert_eq!(
                *fixture.host.adapter.reconcile_timeouts.borrow(),
                [Duration::from_secs(2)]
            );
            assert!(fixture.host.adapter.notify_messages.borrow().is_empty());
        }
    }
}

#[test]
fn timeout_reconciliation_can_retry_with_unused_initiation_capacity() {
    let (fixture, mut store) = ReconcileFixture::new("\n    retries: 1\n    cancel_grace: 200ms");
    let key = fixture.approve_and_start(&mut store, false);
    let wait = store.suspend_wait(&key).unwrap().unwrap();
    fixture.set_clock("timeout", wait.suspend_deadline_utc_hi_ms.unwrap() + 1);

    let adapter = &fixture.host.adapter;
    adapter
        .probe_faults
        .borrow_mut()
        .push_back(ProbeFault::Error);
    store = fixture.reopen(store);
    assert!(matches!(
        fixture.resume(&mut store),
        Err(ReduceError::UncertainDispatch { .. })
    ));
    assert_eq!(
        store
            .suspend_wait(&key)
            .unwrap()
            .unwrap()
            .timeout_reconciliation,
        SuspendProbeUsage {
            attempts: 1,
            reserved_ms: 2_200,
        }
    );

    *adapter.reconcile_result.borrow_mut() = Some(json!({ "commit_sha": SHA }));
    for _ in 0..2 {
        store = fixture.reopen(store);
        assert_eq!(
            fixture.resume(&mut store).unwrap(),
            RunOutcome::Succeeded(json!({"commit": SHA}))
        );
        let wait = store.suspend_wait(&key).unwrap().unwrap();
        assert_eq!(wait.phase, SuspendWaitPhase::Completed);
        assert_eq!(wait.initiate_reconciliation, SuspendProbeUsage::default());
        assert_eq!(
            wait.timeout_reconciliation,
            SuspendProbeUsage {
                attempts: 2,
                reserved_ms: wait.reconcile_active_bound_ms,
            }
        );
        assert_eq!(
            *adapter.reconcile_timeouts.borrow(),
            [Duration::from_secs(2); 2]
        );
        assert_eq!(adapter.dispatches.load(Ordering::SeqCst), 2);
        assert!(adapter.notify_messages.borrow().is_empty());
    }
}

#[test]
fn spent_initiation_probe_refuses_unlaunched_suspend_wait() {
    let (fixture, mut store) = ReconcileFixture::new("\n    retries: 1\n    cancel_grace: 200ms");
    let key = fixture.approve_and_start(&mut store, true);
    let initial = store.suspend_wait(&key).unwrap().unwrap();
    fixture.set_clock("probe-recovery", initial.deadline_anchor_utc_hi_ms - 3_000);

    let adapter = &fixture.host.adapter;
    adapter
        .probe_faults
        .borrow_mut()
        .push_back(ProbeFault::Interrupt);
    store = fixture.reopen(store);
    let interruption = catch_unwind(AssertUnwindSafe(|| fixture.resume(&mut store)));
    assert_eq!(
        interruption.unwrap_err().downcast_ref::<&str>().copied(),
        Some("injected interruption inside reserved probe")
    );
    let spent = store.suspend_wait(&key).unwrap().unwrap();
    assert_eq!(spent.phase, SuspendWaitPhase::Initiating);
    assert_eq!(
        spent.initiate_reconciliation,
        SuspendProbeUsage {
            attempts: 1,
            reserved_ms: 2_200
        }
    );
    assert_eq!(spent.timeout_reconciliation, SuspendProbeUsage::default());
    assert_eq!(spent.result, None);
    assert_eq!(
        *adapter.reconcile_timeouts.borrow(),
        [Duration::from_secs(2)]
    );
    let counts = adapter_counts(&fixture.host);
    assert_eq!(counts, [2, 2, 2, 1]);
    let (effect, state) = store.effect(&key).unwrap().unwrap();
    assert_eq!(state, EffectState::Ambiguous);
    drop(store);

    // Model a lost launch claim with a still-reserved effect and intact probe usage.
    let key_params = [&key.authority_instance_id, &key.effect_id];
    let mut db = rusqlite::Connection::open(&fixture.path).unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE operation_attempts SET launched = 0
         WHERE authority_id = ?1 AND effect_id = ?2 AND launched = 1",
            key_params,
        )
        .unwrap(),
        1
    );
    assert_eq!(
        tx.execute(
            "UPDATE effects SET state = 'reserved' WHERE authority_id = ?1 AND effect_id = ?2",
            key_params,
        )
        .unwrap(),
        1
    );
    tx.commit().unwrap();
    drop(db);

    for _ in 0..3 {
        let mut store = Store::open(&fixture.path).unwrap();
        let outcome = fixture.resume(&mut store);
        assert_eq!(
            adapter_counts(&fixture.host),
            counts,
            "recovered as {outcome:?}"
        );
        assert!(matches!(
            outcome,
            Err(ReduceError::Store(StorageError::Conflict(
                "suspend_wait probe without recorded launch"
            )))
        ));
        assert_eq!(store.suspend_wait(&key).unwrap(), Some(spent.clone()));
        assert_eq!(
            store.effect(&key).unwrap(),
            Some((effect.clone(), EffectState::Reserved))
        );
        drop(store);

        let db = rusqlite::Connection::open(&fixture.path).unwrap();
        let launched: i64 = db.query_row(
            "SELECT launched FROM operation_attempts WHERE authority_id = ?1 AND effect_id = ?2",
            key_params,
            |row| row.get(0),
        ).unwrap();
        assert_eq!(launched, 0);
    }
}

#[test]
fn store_refuses_inconsistent_shared_suspend_probe_accounting() {
    for accounting in [
        "initiate_probes = 2, initiate_reserved_ms = 4400",
        "initiate_probes = 1, initiate_reserved_ms = 201, timeout_probes = 2, timeout_reserved_ms = 402",
    ] {
        let (fixture, mut store) =
            ReconcileFixture::new("\n    retries: 1\n    cancel_grace: 200ms");
        let key = fixture.approve_and_start(&mut store, true);
        drop(store);

        let db = rusqlite::Connection::open(&fixture.path).unwrap();
        let update = format!("UPDATE suspend_waits SET {accounting}");
        assert_eq!(
            db.execute(&update, []).unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
        db.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        assert_eq!(db.execute(&update, []).unwrap(), 1);
        drop(db);
        match Store::open(&fixture.path) {
            Err(StorageError::Unrecognized) => {}
            Err(error) => panic!("unexpected Store error for {accounting}: {error}"),
            Ok(mut store) => {
                assert!(matches!(
                    store.suspend_wait(&key),
                    Err(StorageError::Unrecognized)
                ));
                assert!(matches!(
                    fixture.resume(&mut store),
                    Err(ReduceError::Store(StorageError::Unrecognized))
                ));
            }
        }
        assert_eq!(adapter_counts(&fixture.host), [2, 1, 1, 0]);
    }
}

#[test]
fn launched_suspend_wait_refuses_missing_or_mismatched_probe_accounting() {
    for mutation in [
        "UPDATE suspend_waits SET reconcile_active_bound_ms = 4000",
        "DELETE FROM suspend_waits",
    ] {
        let (fixture, mut store) = ReconcileFixture::new("");
        fixture.approve_and_start(&mut store, true);
        drop(store);
        let db = rusqlite::Connection::open(&fixture.path).unwrap();
        assert_eq!(db.execute(mutation, []).unwrap(), 1);
        drop(db);

        let mut store = Store::open(&fixture.path).unwrap();
        assert!(matches!(
            fixture.resume(&mut store),
            Err(ReduceError::Store(
                StorageError::Conflict("suspend_wait identity mismatch")
                    | StorageError::Missing("suspend_wait for launched operation")
            ))
        ));
        assert_eq!(adapter_counts(&fixture.host), [2, 1, 1, 0]);
        assert!(fixture.host.adapter.notify_messages.borrow().is_empty());
    }
}

#[test]
fn revise_exhaustion_fires_on_exhaust_hook() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@std/notify@1" as notify

workflow revise_exhaust_wf {
  limits {
    max_active_wall: 5m
    max_wall: 10m
    max_cost_usd: 1
  }
  hook on_loop_exhaust on_exhaust(target: loop_step) for revise_exhaust_wf {
    step alert = call notify.send@1(recipient: policy.owners, message: "revise_exhausted", timeout: 30s)
  }
  step loop_step = revise(initial: { n: 0 }, max_iterations: 2, on_exhaust: emit_state) state {
    continue { n: state.n + 1 }
  }
  outputs { n: loop_step.n }
}
"#;
    let program = compile(dir.path(), source);
    let store_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&store_path).unwrap();
    let host = MockHost::new("revise_exhaust_wf");
    let run = admit_run(
        &mut store,
        &host.trust,
        "run-rev-exhaust",
        "revise_exhaust_wf",
        &program.ir().ir_digest,
    );
    let outcome = program
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &run,
                inputs: &json!({}),
                policy: &json!({}),
                env: &json!({}),
                execution: &host.policy,
            },
            &host,
        )
        .unwrap();
    assert_eq!(outcome, RunOutcome::Succeeded(json!({ "n": 2 })));
    assert_eq!(
        host.adapter.notify_messages.borrow().as_slice(),
        &["revise_exhausted"]
    );
}

const AUTHORITY_WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
workflow grant_authority {
  policy { allowed_repos: List<git.RepoSlug> }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 5m, max_wall: 10m, max_cost_usd: 1 }
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 1
    expires: 1m
  }
  step tag = call git.tag@1(repo: in.repo, sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", grant: tag_grant, timeout: 1m)
  outputs { commit: tag.commit_sha }
}
"#;

fn execute_grant(
    program: &Program,
    store: &mut Store,
    host: &MockHost,
    run: &RunContext,
) -> ReduceResult<RunOutcome> {
    program.execute_admitted(
        store,
        AdmittedExecution {
            run,
            inputs: &json!({"repo": REPO}),
            policy: &json!({"allowed_repos": [REPO]}),
            env: &json!({}),
            execution: &host.policy,
        },
        host,
    )
}

fn grant_response(
    prepared: &approval::PreparedDecision,
    choice: &str,
    voters: &[(&str, u8)],
) -> DecisionResponse {
    let bytes = prepared.signing_bytes(choice).unwrap();
    DecisionResponse {
        choice: choice.into(),
        receipt: approval::SignedDecision {
            schema: "afl/signed-decision@3".into(),
            canonical_preimage_jcs: String::from_utf8(bytes.clone()).unwrap(),
            signatures: voters
                .iter()
                .map(|(name, seed)| approval::Proof {
                    signer: (*name).into(),
                    signature: sign(&SigningKey::from_bytes(&[*seed; 32]), &bytes),
                })
                .collect(),
        },
    }
}

#[test]
fn delegated_grants_require_signed_workflow_scope_limits_group_and_targets() {
    let grant = FrameKey::new("fk1:tag_grant").unwrap();
    let valid = delegated("grant_authority", "owners");
    for (index, delegation) in [
        valid.clone(),
        String::new(),
        delegated("other_workflow", "owners"),
        valid.replace("scope_keys = [\"repo\"]", "scope_keys = []"),
        valid.replace("max_sends = 2", "max_sends = 0"),
        valid.replace(TAG_OP, CHECKOUT_OP),
        delegated("grant_authority", "approvers"),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = tempdir().unwrap();
        let program = compile(dir.path(), AUTHORITY_WORKFLOW);
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let host = MockHost::with_trust(make_trust("grant_authority", "owners", &delegation));
        let run = admit_run(
            &mut store,
            &host.trust,
            "run",
            "grant_authority",
            &program.ir().ir_digest,
        );
        let outcome = execute_grant(&program, &mut store, &host, &run);
        if index == 0 {
            assert!(matches!(outcome.unwrap(), RunOutcome::Succeeded(_)));
            assert_eq!(store.grant_usage("run", &grant).unwrap(), Some((1, 1)));
            let changed = MockHost::with_trust(make_trust("grant_authority", "owners", ""));
            assert!(execute_grant(&program, &mut store, &changed, &run).is_err());
        } else {
            assert!(outcome.is_err(), "{outcome:?}");
            assert!(store.grant("run", &grant).unwrap().is_none());
        }
        assert_eq!(
            host.adapter.dispatches.load(Ordering::SeqCst),
            usize::from(index == 0)
        );
    }
}

#[test]
fn an_expired_unanimous_grant_decision_cancels_the_run() {
    for expires_while_answering in [false, true] {
        expired_unanimous_grant_decision(expires_while_answering);
    }
}

fn expired_unanimous_grant_decision(expires_while_answering: bool) {
    let dir = tempdir().unwrap();
    let source = AUTHORITY_WORKFLOW.replace(
        "grant(policy.owners)",
        "grant(authority: all of policy.approvers)",
    );
    let program = compile(dir.path(), &source);
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let host = MockHost::with_trust(make_trust(
        "grant_authority",
        "approvers",
        &delegated("grant_authority", "approvers"),
    ));
    let run = admit_run(
        &mut store,
        &host.trust,
        "run",
        "grant_authority",
        &program.ir().ir_digest,
    );
    let RunOutcome::Waiting(key) = execute_grant(&program, &mut store, &host, &run).unwrap() else {
        panic!("the grant did not wait for its decision");
    };
    if expires_while_answering {
        let (prepared, _) = approval::inspect(&store, &key).unwrap();
        *host.response.borrow_mut() = Some(grant_response(
            &prepared,
            "approve",
            &[(MAINTAINER, 4), (SECOND, 5)],
        ));
        host.answer_delay_ms.store(60_000, Ordering::Relaxed);
    } else {
        host.clock.borrow_mut().utc_upper_ms += 60_000;
    }
    assert_eq!(
        execute_grant(&program, &mut store, &host, &run).unwrap(),
        RunOutcome::Cancelled("decide_expired".into())
    );
    let grant = FrameKey::new("fk1:tag_grant").unwrap();
    assert!(store.grant("run", &grant).unwrap().is_none());
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 0);
}

#[test]
fn a_grant_settled_by_another_process_during_the_answer_is_replayed() {
    for expired in [false, true] {
        grant_settled_during_the_answer(expired);
    }
}

fn grant_settled_during_the_answer(expired: bool) {
    let dir = tempdir().unwrap();
    let source = AUTHORITY_WORKFLOW.replace(
        "grant(policy.owners)",
        "grant(authority: all of policy.approvers)",
    );
    let program = Arc::new(compile(dir.path(), &source));
    let db_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&db_path).unwrap();
    let new_host = || {
        MockHost::with_trust(make_trust(
            "grant_authority",
            "approvers",
            &delegated("grant_authority", "approvers"),
        ))
    };
    let host = new_host();
    let run = admit_run(
        &mut store,
        &host.trust,
        "run",
        "grant_authority",
        &program.ir().ir_digest,
    );
    let RunOutcome::Waiting(key) = execute_grant(&program, &mut store, &host, &run).unwrap() else {
        panic!("the grant did not wait for its decision");
    };
    let (prepared, _) = approval::inspect(&store, &key).unwrap();
    let votes = [(MAINTAINER, 4), (SECOND, 5)];
    host.response
        .replace(Some(grant_response(&prepared, "approve", &votes)));

    let winner = new_host();
    if expired {
        winner.clock.borrow_mut().utc_upper_ms += 60_000;
        host.answer_delay_ms.store(60_000, Ordering::Relaxed);
    }
    winner
        .response
        .replace(Some(grant_response(&prepared, "approve", &votes)));
    let won = Arc::new(SyncCell::new(None));
    let (other, other_run, result) = (program.clone(), run.clone(), won.clone());
    host.during_answer.replace(Some(Box::new(move || {
        let mut store = Store::open(&db_path).unwrap();
        let outcome = execute_grant(&other, &mut store, &winner, &other_run).unwrap();
        result.replace(Some(outcome));
    })));

    let outcome = execute_grant(&program, &mut store, &host, &run).unwrap();
    if expired {
        assert_eq!(outcome, RunOutcome::Cancelled("decide_expired".into()));
    }
    assert_eq!(Some(outcome), won.take());
    assert!(host.during_answer.borrow().is_none());
    let grant = FrameKey::new("fk1:tag_grant").unwrap();
    assert_eq!(store.grant("run", &grant).unwrap().is_some(), !expired);
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 0);
}

#[test]
fn an_issued_unanimous_grant_keeps_the_registrations_of_its_request_hook() {
    let dir = tempdir().unwrap();
    let source = AUTHORITY_WORKFLOW
        .replace(
            "grant(policy.owners)",
            "grant(authority: all of policy.approvers)",
        )
        .replace(
            "  step tag_grant =",
            r#"  hook requested on_decision_requested() for grant_authority {
    obligation after_request(on: always) {
      let witness = true
    }
  }
  step tag_grant ="#,
        );
    let program = compile(dir.path(), &source);
    let grant = program.ir().opcodes.iter().find(|op| op.op == "grant");
    assert_eq!(grant.unwrap().operands["authority"]["kind"], "all_of");
    let db_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&db_path).unwrap();
    let host = MockHost::with_trust(make_trust(
        "grant_authority",
        "approvers",
        &delegated("grant_authority", "approvers"),
    ));
    let run = admit_run(
        &mut store,
        &host.trust,
        "run",
        "grant_authority",
        &program.ir().ir_digest,
    );
    let RunOutcome::Waiting(key) = execute_grant(&program, &mut store, &host, &run).unwrap() else {
        panic!("the grant did not wait for its decision");
    };
    let (prepared, _) = approval::inspect(&store, &key).unwrap();
    let votes = [(MAINTAINER, 4), (SECOND, 5)];
    host.response
        .replace(Some(grant_response(&prepared, "approve", &votes)));
    let obligation = FrameKey::new("fk1:tag_grant/$hook/requested/after_request").unwrap();
    for _ in 0..2 {
        assert!(matches!(
            execute_grant(&program, &mut store, &host, &run).unwrap(),
            RunOutcome::Succeeded(_)
        ));
        assert_eq!(
            store.obligation_settled("run", &obligation).unwrap(),
            Some(true)
        );
        drop(store);
        store = Store::open(&db_path).unwrap();
    }
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 1);
}

#[test]
fn a_unanimous_grant_in_a_parallel_arm_keeps_the_writes_of_its_request_hook() {
    let dir = tempdir().unwrap();
    let source = r#"afl 1
import "@af/git@1" as git
workflow grant_authority {
  policy { allowed_repos: List<git.RepoSlug> }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 5m, max_wall: 10m, max_cost_usd: 1 }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  step tags = parallel(max_concurrency: 1) {
    release: for_each repo in policy.allowed_repos with (max_items: 1) {
      hook requested on_decision_requested() for grant_authority {
        step note = call log.append_entry(idempotency_key: frame_key(), entry: "requested", timeout: 1s)
      }
      step tag_grant = grant(authority: all of policy.approvers) {
        scope: { repo: in.repo }
        targets: [git.tag@1]
        max_sends: 1
        expires: 1m
      }
      step tag = call git.tag@1(repo: in.repo, sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", grant: tag_grant, timeout: 1m)
      yield tag.commit_sha
    }
  }
  outputs { commits: tags.release }
}
"#;
    let program = compile(dir.path(), source);
    let db_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&db_path).unwrap();
    let host = MockHost::with_trust(make_trust(
        "grant_authority",
        "approvers",
        &delegated("grant_authority", "approvers"),
    ));
    let run = admit_run(
        &mut store,
        &host.trust,
        "run",
        "grant_authority",
        &program.ir().ir_digest,
    );
    let RunOutcome::Waiting(key) = execute_grant(&program, &mut store, &host, &run).unwrap() else {
        panic!("the grant did not wait for its decision");
    };
    let (prepared, _) = approval::inspect(&store, &key).unwrap();
    let votes = [(MAINTAINER, 4), (SECOND, 5)];
    host.response
        .replace(Some(grant_response(&prepared, "approve", &votes)));
    for _ in 0..2 {
        assert!(matches!(
            execute_grant(&program, &mut store, &host, &run).unwrap(),
            RunOutcome::Succeeded(_)
        ));
        let entries: i64 = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM memory_store WHERE kind = 'event_log'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(entries, 1);
        drop(store);
        store = Store::open(&db_path).unwrap();
    }
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 1);
}

#[test]
fn unanimous_decision_commits_grant_and_checkpoint_with_single_receipt_use() {
    let dir = tempdir().unwrap();
    let source = AUTHORITY_WORKFLOW.replace(
        "grant(policy.owners)",
        "grant(authority: all of policy.approvers)",
    );
    let program = compile(dir.path(), &source);
    let db_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&db_path).unwrap();
    let host = MockHost::with_trust(make_trust(
        "grant_authority",
        "approvers",
        &delegated("grant_authority", "approvers"),
    ));
    let run = admit_run(
        &mut store,
        &host.trust,
        "run",
        "grant_authority",
        &program.ir().ir_digest,
    );
    let grant = FrameKey::new("fk1:tag_grant").unwrap();
    let RunOutcome::Waiting(key) = execute_grant(&program, &mut store, &host, &run).unwrap() else {
        panic!("the signed delegation cannot substitute for unanimity");
    };
    let (prepared, _) = approval::inspect(&store, &key).unwrap();
    assert!(store.grant("run", &grant).unwrap().is_none());
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 0);
    host.response.replace(Some(grant_response(
        &prepared,
        "approve",
        &[(MAINTAINER, 4)],
    )));
    assert!(execute_grant(&program, &mut store, &host, &run).is_err());
    assert!(store.grant("run", &grant).unwrap().is_none());
    host.response.replace(Some(grant_response(
        &prepared,
        "approve",
        &[(MAINTAINER, 4), (SECOND, 5)],
    )));

    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch("CREATE TRIGGER stop_grant BEFORE INSERT ON checkpoints
        WHEN NEW.frame_key = 'fk1:tag_grant' BEGIN SELECT RAISE(ABORT, 'stop before grant checkpoint'); END;").unwrap();
    assert!(execute_grant(&program, &mut store, &host, &run).is_err());
    drop(store);
    db.execute_batch("DROP TRIGGER stop_grant").unwrap();
    store = Store::open(&db_path).unwrap();
    assert!(store.grant("run", &grant).unwrap().is_none());
    assert!(store.checkpoint("run", &grant).unwrap().is_none());
    assert_eq!(
        approval::inspect(&store, &key).unwrap().1,
        afl_engine::storage::DecisionStatus::Pending
    );

    db.execute_batch("CREATE TRIGGER stop_first_send BEFORE INSERT ON effects
        WHEN NEW.op_id = '@af/git@1.tag@1' BEGIN SELECT RAISE(ABORT, 'stop after grant checkpoint'); END;").unwrap();
    assert!(execute_grant(&program, &mut store, &host, &run).is_err());
    let recorded = store.grant("run", &grant).unwrap().unwrap();
    assert_eq!(recorded.expires_at_ms, NOW + 60_000);
    assert!(store.checkpoint("run", &grant).unwrap().is_some());
    assert!(matches!(
        approval::inspect(&store, &key).unwrap().1,
        afl_engine::storage::DecisionStatus::Consumed { .. }
    ));
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 0);

    db.execute_batch("DROP TRIGGER stop_first_send;").unwrap();
    host.response.replace(None);
    host.clock.borrow_mut().utc_upper_ms += 30_000;
    drop(store);
    store = Store::open(&db_path).unwrap();
    assert!(matches!(
        execute_grant(&program, &mut store, &host, &run).unwrap(),
        RunOutcome::Succeeded(_)
    ));
    assert_eq!(store.grant("run", &grant).unwrap(), Some(recorded));
    assert_eq!(store.grant_usage("run", &grant).unwrap(), Some((1, 1)));
    assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM decision_uses", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn grant_expiry_refuses_charge_only_and_reserved_replay_but_reconciles_a_claim() {
    for (boundary, trigger) in [
        (
            "charge",
            "CREATE TRIGGER stop BEFORE INSERT ON effects BEGIN SELECT RAISE(ABORT, 'stop'); END;",
        ),
        (
            "reservation",
            "CREATE TRIGGER stop BEFORE UPDATE OF launched ON operation_attempts BEGIN SELECT RAISE(ABORT, 'stop'); END;",
        ),
        (
            "claim",
            "CREATE TRIGGER stop BEFORE UPDATE OF state ON effects WHEN NEW.state = 'completed'
         BEGIN SELECT RAISE(ABORT, 'stop'); END;",
        ),
    ] {
        let dir = tempdir().unwrap();
        let program = compile(dir.path(), AUTHORITY_WORKFLOW);
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
        let host = MockHost::new("grant_authority");
        let run = admit_run(
            &mut store,
            &host.trust,
            "run",
            "grant_authority",
            &program.ir().ir_digest,
        );
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(trigger).unwrap();
        assert!(
            execute_grant(&program, &mut store, &host, &run).is_err(),
            "{boundary}"
        );
        let grant = FrameKey::new("fk1:tag_grant").unwrap();
        assert_eq!(store.grant_usage("run", &grant).unwrap(), Some((1, 1)));
        assert_eq!(
            host.adapter.dispatches.load(Ordering::SeqCst),
            usize::from(boundary == "claim")
        );

        drop(store);
        db.execute_batch("DROP TRIGGER stop").unwrap();
        store = Store::open(&db_path).unwrap();
        host.clock.borrow_mut().utc_upper_ms += 60_000;
        host.adapter
            .reconcile_result
            .replace(Some(json!({"commit_sha": SHA})));
        let outcome = execute_grant(&program, &mut store, &host, &run).unwrap();
        if boundary == "claim" {
            assert!(matches!(outcome, RunOutcome::Succeeded(_)));
            assert_eq!(host.adapter.reconcile_calls.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(outcome, RunOutcome::Escalated("grant_expired".into()));
            assert_eq!(host.adapter.reconcile_calls.load(Ordering::SeqCst), 0);
        }
        assert_eq!(store.grant_usage("run", &grant).unwrap(), Some((1, 1)));
        assert_eq!(
            host.adapter.dispatches.load(Ordering::SeqCst),
            usize::from(boundary == "claim")
        );
    }
}

#[test]
fn compiled_parent_receipt_binds_exact_grant_and_refuses_denial_and_expiry() {
    let source = AUTHORITY_WORKFLOW.replace(
        "  step tag_grant = grant(policy.owners)",
        r#"  step approve = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.owners, expires: 1m,
    bind: [["@af/git@1.tag@1"], { repo: in.repo }, 1, 1m])
  require approve is "yes" else cancel("declined")
  step tag_grant = grant(approve)"#,
    );
    for choice in ["changed", "no", "expired", "unused", "yes"] {
        let dir = tempdir().unwrap();
        let program = compile(dir.path(), &source);
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
        let host = MockHost::with_trust(make_trust("grant_authority", "owners", ""));
        let run = admit_run(
            &mut store,
            &host.trust,
            "run",
            "grant_authority",
            &program.ir().ir_digest,
        );
        let RunOutcome::Waiting(key) = execute_grant(&program, &mut store, &host, &run).unwrap()
        else {
            panic!("expected grant decision");
        };
        let (prepared, _) = approval::inspect(&store, &key).unwrap();
        let receipt = grant_response(
            &prepared,
            if choice == "no" { "no" } else { "yes" },
            &[(MAINTAINER, 4)],
        );
        let preimage: Value =
            serde_json::from_str(&receipt.receipt.canonical_preimage_jcs).unwrap();
        assert_eq!(
            preimage["consumer_binding"]["op_id"],
            afl_ir::ISSUE_GRANT_OP
        );
        let arguments: Value =
            serde_json::from_str(preimage["consumer_binding"]["args_jcs"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            arguments["business_args"],
            json!({
                "targets": [TAG_OP], "scope": {"repo": REPO},
                "max_sends": {"$i64":"1"}, "expires": {"$dur_ms":"60000"},
            })
        );
        host.response.replace(Some(receipt));
        let result = match choice {
            "changed" => {
                let changed = compile(
                    dir.path(),
                    &source
                        .replace("}, 1, 1m", "}, 2, 1m")
                        .replace("max_sends: 1", "max_sends: 2"),
                );
                execute_grant(&changed, &mut store, &host, &run)
            }
            "expired" | "unused" => {
                if choice == "unused" {
                    // The run stops after the approval's checkpoint and before the grant uses it.
                    let db = rusqlite::Connection::open(&db_path).unwrap();
                    db.execute_batch("CREATE TRIGGER stop_grant BEFORE INSERT ON checkpoints
                        WHEN NEW.frame_key = 'fk1:tag_grant' BEGIN SELECT RAISE(ABORT, 'stop'); END;").unwrap();
                    assert!(execute_grant(&program, &mut store, &host, &run).is_err());
                    db.execute_batch("DROP TRIGGER stop_grant").unwrap();
                    let approve = FrameKey::new("fk1:approve").unwrap();
                    assert!(store.checkpoint("run", &approve).unwrap().is_some());
                }
                host.clock.borrow_mut().utc_upper_ms += 60_000;
                if choice == "unused" {
                    // An expired approval of another grant is refused, not reported as expired.
                    let changed = compile(
                        dir.path(),
                        &source
                            .replace("}, 1, 1m", "}, 2, 1m")
                            .replace("max_sends: 1", "max_sends: 2"),
                    );
                    let refused = execute_grant(&changed, &mut store, &host, &run);
                    assert!(
                        matches!(
                            refused,
                            Err(ReduceError::Approval(approval::Error::Binding))
                        ),
                        "{refused:?}"
                    );
                }
                execute_grant(&program, &mut store, &host, &run)
            }
            _ => execute_grant(&program, &mut store, &host, &run),
        };
        let frame = FrameKey::new("fk1:tag_grant").unwrap();
        match choice {
            "changed" => assert!(result.is_err(), "{result:?}"),
            "expired" | "unused" => assert_eq!(
                result.unwrap(),
                RunOutcome::Cancelled("decide_expired".into())
            ),
            "no" => assert!(matches!(result.unwrap(), RunOutcome::Cancelled(_))),
            _ => assert!(matches!(result.unwrap(), RunOutcome::Succeeded(_))),
        }
        assert_eq!(
            store.grant("run", &frame).unwrap().is_some(),
            choice == "yes"
        );
        assert_eq!(
            host.adapter.dispatches.load(Ordering::SeqCst),
            usize::from(choice == "yes")
        );
        if choice == "yes" {
            assert!(matches!(
                approval::inspect(&store, &key).unwrap().1,
                afl_engine::storage::DecisionStatus::Consumed { .. }
            ));
            drop(store);
            store = Store::open(&db_path).unwrap();
            host.response.replace(None);
            assert!(matches!(
                execute_grant(&program, &mut store, &host, &run).unwrap(),
                RunOutcome::Succeeded(_)
            ));
            assert_eq!(store.grant_usage("run", &frame).unwrap(), Some((1, 1)));
            assert_eq!(host.adapter.dispatches.load(Ordering::SeqCst), 1);
        }
    }
}
