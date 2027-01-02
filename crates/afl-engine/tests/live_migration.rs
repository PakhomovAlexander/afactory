//! Stage 7C integration tests:
//! - Durable 4-state live migration cutover (`CutoverPending -> Reconciling -> Committed | AbortedUnfenced`)
//! - Crash recovery at every transition boundary without double-execution or split-brain fencing
//! - `verify_migration()` pass/fail checks (pin, workflow, inputs, fence, prefix IR/args, effects, lineage)
//! - Paid-Key Copy-on-Write (COW) index (read-only inheritance, overlay writes, double-spend prevention)

use afl_engine::{
    approval::{self, Admission, KeyQuorum, RunContext, TrustAnchor, VerifiedTrust},
    migration::{
        CutoverRequest, MigrationError, PaidKeyCowIndex, RecoveryAction, TargetRunAdmission,
        VerificationInput, abort_cutover, begin_cutover, commit_cutover, enter_reconciling,
        execute_cutover, infer_restart_step, reconcile_effect, recover_migration, verify_migration,
    },
    reducer::{
        Outcome, Program, SourceExecution,
        execution::{AdmittedExecution, DispatchKind, ExecutionPolicy, OperationPin},
    },
    storage::{
        Allowance, ClockEvidence, ConsumerBinding, CutoverState, EffectKey, EffectRequest,
        EffectState, Error as StoreError, FrameKey, GrantChargeOutcome, GrantChargeRequest,
        GrantRecord, PaidKeyOverlayRecord, PaidKeyWrite, Reservation, RunFenceStatus, RunHeader,
        Store,
    },
};
use afl_ir::Ir;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

const POSITIONAL_CHECKPOINT: &[u8] =
    br#"["afl/structural-checkpoint@7",{"transition":"bind","value":"replayed"}]"#;

const FETCH: &str = "@std/exec@1.run@1";
const REPO: &str = "local/example";
const ACTOR: &str = "principal:owner@example.test";

fn make_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::create(dir.path().join("afl-store.sqlite")).expect("create store");
    (dir, store)
}

fn sample_ir(workflow_id: &str, step1_arg: &str, step2_arg: &str) -> Ir {
    let raw = json!({
        "schema": "afl/ir@7",
        "afl_version": 1,
        "workflow_id": workflow_id,
        "inputs": [
            {
                "name": "repo",
                "type": { "kind": "scalar", "value": "Text" },
                "range": null,
                "within": null,
                "default": null
            }
        ],
        "outputs": [],
        "opcodes": [
            {
                "path": "fetch",
                "op": "call",
                "operands": {
                    "operation": FETCH,
                    "args": { "cmd": {
                        "expression": { "literal": step1_arg },
                        "type": { "kind": "scalar", "value": "Text" }
                    }},
                    "timing": { "timeout_ms": 100 },
                    "result_type": { "kind": "scalar", "value": "Text" }
                }
            },
            {
                "path": "publish",
                "op": "call",
                "operands": {
                    "operation": "@std/notify@1.send@1",
                    "args": { "msg": step2_arg }
                }
            }
        ],
        "edges": [
            { "from": "fetch", "to": "publish" }
        ],
        "ir_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "opt_mode": "none"
    });
    let mut ir: Ir = serde_json::from_value(raw).expect("valid IR");
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
    ir
}

fn digest(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

fn header(ir: &Ir) -> RunHeader {
    let bytes = format!(
        r#"{{"schema":"afl/structural-run@1","ir_digest":"{}","closure_digest":"{}","inputs":{{"repo":"local/example"}},"policy":{{}}}}"#,
        ir.ir_digest, digest(b"fixture closure"),
    ).into_bytes();
    RunHeader {
        pin_digest: digest(&bytes),
        bytes,
    }
}

struct AdmittedFixture {
    trust: VerifiedTrust,
    revoked: BTreeSet<String>,
    inputs: Value,
    empty: Value,
    execution: ExecutionPolicy,
}

impl AdmittedFixture {
    fn new(workflow: &str) -> Self {
        let key = SigningKey::from_bytes(&[1; 32]);
        let pubkey = format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        );
        let quorum = || KeyQuorum {
            threshold: 1,
            keys: [("fixture".into(), pubkey.clone())].into(),
        };
        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: quorum(),
            policy_admins: quorum(),
        };
        let body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"
[principals."{ACTOR}"]
pubkey = "{pubkey}"
[owners]
owners = ["{ACTOR}"]
[workflows.{workflow}]
repositories = ["{REPO}"]
allowed_ops = ["{FETCH}"]
allow_self_approval = false
quorum_group = "owners"
minimum_quorum = 1
required_groups = []
protected_paths = []
[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
"#
        );
        let signature = URL_SAFE_NO_PAD.encode(
            key.sign(&VerifiedTrust::signing_bytes(&body).unwrap())
                .to_bytes(),
        );
        let document = format!(
            r#"{body}
[[root_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
[[policy_admin_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
"#
        );
        let ceiling = Allowance {
            cost_microusd: 0,
            tokens: 0,
        };
        Self {
            trust: VerifiedTrust::verify(&document, &anchor, 0).unwrap(),
            revoked: BTreeSet::new(),
            inputs: json!({"repo": REPO}),
            empty: json!({}),
            execution: ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "fixture".into(),
                    boot_ms: 0,
                    utc_upper_ms: 0,
                    utc_lower_ms: 0,
                },
                max_slew_ppm: 0,
                run_ceiling: ceiling,
                operations: [(
                    FETCH.into(),
                    OperationPin {
                        adapter_digest: digest(b"fixture adapter"),
                        authority_instance_id: "auth-1".into(),
                        kind: DispatchKind::Local,
                        ceiling,
                    },
                )]
                .into(),
                providers: Default::default(),
            },
        }
    }

    fn pin(&self, ir: &Ir) -> RunHeader {
        let bytes = serde_json::to_vec(&json!({
            "schema": "afl/pin@1", "source": "workflow.afl", "env": "env.toml",
            "trust": "trust.toml", "policy": null, "source_digest": digest(b"source"),
            "ir_digest": ir.ir_digest, "closure_digest": digest(b"closure"),
            "environment_digest": digest(b"env"), "trust_digest": self.trust.digest(),
            "trust_document_digest": digest(b"trust"), "policy_digest": null
        }))
        .unwrap();
        RunHeader {
            pin_digest: digest(&bytes),
            bytes,
        }
    }

    fn run(&self, ir: &Ir, pin: &RunHeader, id: &str) -> RunContext {
        RunContext {
            pin_digest: pin.pin_digest.clone(),
            trust_digest: self.trust.digest().into(),
            trust_serial: self.trust.serial(),
            run_id: id.into(),
            workflow: ir.workflow_id.clone(),
            repository: REPO.into(),
            inputs_digest: digest(
                &af_contracts::canonical_json::canonicalize(&self.inputs).unwrap(),
            ),
            on_behalf_of: ACTOR.into(),
            started_by: ACTOR.into(),
        }
    }

    fn admit(&self, store: &mut Store, run: &RunContext) {
        approval::admit_local_actor(store, run.clone(), &self.trust, &self.revoked, 0).unwrap();
    }

    fn source<'a>(&'a self, run: &'a RunContext) -> SourceExecution<'a> {
        SourceExecution {
            binding: AdmittedExecution {
                run,
                inputs: &self.inputs,
                policy: &self.empty,
                env: &self.empty,
                execution: &self.execution,
            },
            owners: self.trust.owners(),
            inputs_bytes: None,
        }
    }

    fn target(&self, run: &RunContext) -> TargetRunAdmission<'_> {
        let (header, nonce, proof) =
            approval::prepare_migrated_local_actor(run.clone(), &self.trust, &self.revoked, 0)
                .unwrap();
        TargetRunAdmission {
            run_id: run.run_id.clone(),
            header,
            challenge: Some((nonce, proof)),
            authority: Some(Admission {
                trust: &self.trust,
                revoked: &self.revoked,
                now_ms: 0,
            }),
        }
    }
}

fn effect_req(run_id: &str, frame: &str, effect_id: &str, idem: &str) -> EffectRequest {
    EffectRequest {
        key: EffectKey {
            authority_instance_id: "auth-1".into(),
            effect_id: effect_id.into(),
        },
        run_id: run_id.into(),
        frame: FrameKey::new(frame).expect("frame key"),
        idempotency_key: idem.into(),
        consumer: ConsumerBinding {
            op_id: "@std/exec@1.run@1".into(),
            args_jcs: br#"{"cmd":"build"}"#.to_vec(),
        },
    }
}

fn fetch_effect(run_id: &str, header: &RunHeader, ir: &Ir, cmd: &str) -> EffectRequest {
    fetch_effect_at(run_id, header, ir, "fk1:fetch", cmd)
}

fn fetch_effect_at(
    run_id: &str,
    header: &RunHeader,
    ir: &Ir,
    frame: &str,
    cmd: &str,
) -> EffectRequest {
    let id = digest(
        &af_contracts::canonical_json::canonicalize(&json!([
            "afl/effect@1",
            header.pin_digest,
            run_id,
            frame,
            "@std/exec@1.run@1"
        ]))
        .unwrap(),
    );
    let mut effect = effect_req(run_id, frame, &id, &id);
    effect.consumer.args_jcs = af_contracts::canonical_json::canonicalize(&json!({
        "business_args": {"cmd": cmd}, "consumer_frame": frame, "git": null,
        "repository": REPO, "workflow": ir.workflow_id
    }))
    .unwrap();
    effect
}

fn fetch_checkpoint(value: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schema": "afl/structural-checkpoint@7",
        "control": {"transition": "bind", "value": value}
    }))
    .unwrap()
}

fn step_hook_ir(event: &str, scoped: bool) -> Ir {
    let scope = if scoped { "scope/" } else { "" };
    let mut ir = sample_ir("step_hooks", "captured", "publish");
    let mut call = ir.opcodes.remove(0);
    call.path = format!("{scope}finish/send");
    let fetch = format!("{scope}fetch");
    let body = format!("{fetch}/body");
    call.operands["args"]["cmd"]["expression"] = json!({"ref": "message"});
    let opcode = |path: &str, op: &str, operands: Value| {
        serde_json::from_value(json!({"path": path, "op": op, "operands": operands})).unwrap()
    };
    let work_ref = if event == "on_error" {
        "missing"
    } else {
        "message"
    };
    ir.opcodes = vec![
        opcode(
            "message",
            "let",
            json!({"expression": {"literal": "captured"}}),
        ),
        opcode(
            "start",
            "hook",
            json!({"event": "on_step_start", "workflow": ir.workflow_id}),
        ),
        opcode(
            "start/witness",
            "let",
            json!({"expression": {"ref": "message"}}),
        ),
        opcode(
            &format!("{scope}finish"),
            "hook",
            json!({"event": event, "workflow": ir.workflow_id, "target": "fetch"}),
        ),
        opcode(
            &format!("{scope}finish/witness"),
            "let",
            json!({"expression": {"ref": "message"}}),
        ),
        call,
        opcode(
            &fetch,
            "branch",
            json!({
                "subject": {"expression": {"literal": true}},
                "arms": [{"body": body, "guard": {"literal": true}}],
            }),
        ),
        opcode(
            &format!("{body}/work"),
            "let",
            json!({"expression": {"ref": work_ref}}),
        ),
        opcode(
            &format!("{body}/end"),
            "emit",
            json!({"expression": {"ref": format!("{body}/work")}}),
        ),
        ir.opcodes.pop().unwrap(),
    ];
    if scoped {
        ir.opcodes
            .insert(3, opcode("scope", "subflow", json!({"args": {}})));
        ir.edges[0].from = "scope".into();
    }
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
    ir
}

#[test]
fn cutover_copies_step_hook_checkpoints_and_replays_effect_bindings() {
    for (event, scoped) in [
        ("on_step_complete", false),
        ("on_error", false),
        ("on_step_complete", true),
    ] {
        let (_dir, mut store) = make_store();
        let ir = step_hook_ir(event, scoped);
        let fixture = AdmittedFixture::new(&ir.workflow_id);
        let pin = fixture.pin(&ir);
        let source = fixture.run(&ir, &pin, "source");
        fixture.admit(&mut store, &source);

        let fetch = if scoped { "scope/fetch" } else { "fetch" };
        let start =
            FrameKey::new(format!("fk1:{fetch}/$on_step_start/$hook/start/witness")).unwrap();
        let registration = if scoped { "scope/finish" } else { "finish" };
        let finish = format!("fk1:{fetch}/${event}/$hook/{registration}");
        let witness = FrameKey::new(format!("{finish}/witness")).unwrap();
        let suffix = FrameKey::new("fk1:publish/$on_step_start/$hook/start/witness").unwrap();
        let bytes = fetch_checkpoint("captured");
        for frame in [&start, &witness] {
            store.record_checkpoint("source", frame, &bytes).unwrap();
        }

        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: &pin.pin_digest,
            new_pin_digest: &pin.pin_digest,
            old_ir: &ir,
            old_pin_bytes: &pin.bytes,
            source_execution: Some(fixture.source(&source)),
            new_ir: &ir,
            new_pin_bytes: &pin.bytes,
            from_step: "publish",
            active_fence: None,
        };
        let inner_cut = verify_migration(
            &store,
            &VerificationInput {
                from_step: &format!("{fetch}/body/work"),
                ..input.clone()
            },
        )
        .unwrap();
        assert_eq!(
            inner_cut.prefix_checkpoints_to_copy,
            [start.as_str().to_owned()]
        );

        if event == "on_step_complete" {
            for frame in [
                FrameKey::new(format!("fk1:{fetch}")).unwrap(),
                suffix.clone(),
            ] {
                store.record_checkpoint("source", &frame, &bytes).unwrap();
            }
        }
        if event == "on_error" {
            let evidence = FrameKey::new(format!("{finish}/$error")).unwrap();
            store
                .record_checkpoint("source", &evidence, b"true")
                .unwrap();
        }
        let effect = fetch_effect_at("source", &pin, &ir, &format!("{finish}/send"), "captured");
        assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
        store
            .record_reconciliation(&effect, &EffectState::Completed(br#""captured""#.to_vec()))
            .unwrap();
        store
            .record_checkpoint("source", &effect.frame, &bytes)
            .unwrap();
        assert_eq!(
            infer_restart_step(&store, "source", &ir, &ir).unwrap(),
            "publish"
        );
        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: pin.pin_digest.clone(),
            new_pin_digest: pin.pin_digest.clone(),
            from_step: "publish".into(),
            fence_owner_id: "owner".into(),
        };
        let target = fixture.run(&ir, &pin, "target");
        execute_cutover(&mut store, &request, &input, fixture.target(&target), 100).unwrap();
        for frame in [&start, &witness, &effect.frame] {
            assert_eq!(
                store.checkpoint("target", frame).unwrap().as_deref(),
                Some(bytes.as_slice())
            );
        }
        assert_eq!(store.checkpoint("target", &suffix).unwrap(), None);
        assert!(store.list_run_effects("target").unwrap().is_empty());
    }
}

#[test]
fn binding_replay_uses_settlement_at_the_step_hook_trigger() {
    let (_dir, mut store) = make_store();
    let mut ir = step_hook_ir("on_step_complete", false);
    let fetch = ir.opcodes.iter().position(|op| op.path == "fetch").unwrap();
    ir.opcodes.insert(
        fetch,
        serde_json::from_value(json!({
            "path": "before", "op": "let", "operands": {"expression": {"literal": true}}
        }))
        .unwrap(),
    );
    let send = ir
        .opcodes
        .iter()
        .position(|op| op.path == "finish/send")
        .unwrap();
    ir.opcodes.insert(
        send,
        serde_json::from_value(json!({
            "path": "finish/check", "op": "require", "operands": {
                "condition": {"settled": "before"},
                "failure": {"action": "cancel", "reason": {"literal": "unsettled"}}
            }
        }))
        .unwrap(),
    );
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());

    let fixture = AdmittedFixture::new(&ir.workflow_id);
    let pin = fixture.pin(&ir);
    let source = fixture.run(&ir, &pin, "source");
    fixture.admit(&mut store, &source);
    let effect = fetch_effect_at(
        "source",
        &pin,
        &ir,
        "fk1:fetch/$on_step_complete/$hook/finish/send",
        "captured",
    );
    assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&effect, &EffectState::Completed(br#""captured""#.to_vec()))
        .unwrap();
    let bytes = fetch_checkpoint("captured");
    for frame in [FrameKey::new("fk1:fetch").unwrap(), effect.frame] {
        store.record_checkpoint("source", &frame, &bytes).unwrap();
    }
    verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "source",
            old_pin_digest: &pin.pin_digest,
            new_pin_digest: &pin.pin_digest,
            old_ir: &ir,
            old_pin_bytes: &pin.bytes,
            source_execution: Some(fixture.source(&source)),
            new_ir: &ir,
            new_pin_bytes: &pin.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap();
}

#[test]
fn binding_replay_stops_at_step_hook_exits() {
    for event in ["on_step_start", "on_step_complete", "on_error"] {
        for (action, separate_registration) in [
            ("cancel", false),
            ("escalate", false),
            ("cancel", true),
            ("escalate", true),
        ] {
            let (_dir, mut store) = make_store();
            let mut ir = step_hook_ir(event, false);
            let send = ir
                .opcodes
                .iter()
                .position(|op| op.path == "finish/send")
                .unwrap();
            let mut unreachable = ir.opcodes[send].clone();
            let registration = if separate_registration {
                "later"
            } else {
                "finish"
            };
            unreachable.path = format!("{registration}/unreached");
            ir.opcodes.insert(
                send + 1,
                serde_json::from_value(json!({
                    "path": "finish/stop", "op": "require", "operands": {
                        "condition": {"literal": false},
                        "failure": {"action": action, "reason": {"literal": "stop"}}
                    }
                }))
                .unwrap(),
            );
            let mut after_stop = send + 2;
            if separate_registration {
                let mut later = ir
                    .opcodes
                    .iter()
                    .find(|op| op.path == "finish")
                    .unwrap()
                    .clone();
                later.path = registration.into();
                ir.opcodes.insert(after_stop, later);
                after_stop += 1;
            }
            ir.opcodes.insert(after_stop, unreachable);
            ir.ir_digest.clear();
            ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());

            let fixture = AdmittedFixture::new(&ir.workflow_id);
            let pin = fixture.pin(&ir);
            let source = fixture.run(&ir, &pin, "source");
            fixture.admit(&mut store, &source);
            let hook_frame = format!("fk1:fetch/${event}/$hook/finish");
            let evidence = match event {
                "on_step_complete" => Some((
                    FrameKey::new("fk1:fetch").unwrap(),
                    fetch_checkpoint("captured"),
                )),
                "on_error" => Some((
                    FrameKey::new(format!("{hook_frame}/$error")).unwrap(),
                    b"true".to_vec(),
                )),
                _ => None,
            };
            if let Some((frame, bytes)) = evidence {
                store.record_checkpoint("source", &frame, &bytes).unwrap();
            }
            if separate_registration && event == "on_error" {
                let evidence =
                    FrameKey::new(format!("fk1:fetch/$on_error/$hook/{registration}/$error"))
                        .unwrap();
                store
                    .record_checkpoint("source", &evidence, b"true")
                    .unwrap();
            }

            let complete = |store: &mut Store, registration: &str, step: &str| {
                let frame = format!("fk1:fetch/${event}/$hook/{registration}/{step}");
                let effect = fetch_effect_at("source", &pin, &ir, &frame, "captured");
                assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
                store
                    .record_reconciliation(
                        &effect,
                        &EffectState::Completed(br#""captured""#.to_vec()),
                    )
                    .unwrap();
                store
                    .record_checkpoint("source", &effect.frame, &fetch_checkpoint("captured"))
                    .unwrap();
                frame
            };
            let before = complete(&mut store, "finish", "send");
            let input = VerificationInput {
                source_run_id: "source",
                old_pin_digest: &pin.pin_digest,
                new_pin_digest: &pin.pin_digest,
                old_ir: &ir,
                old_pin_bytes: &pin.bytes,
                source_execution: Some(fixture.source(&source)),
                new_ir: &ir,
                new_pin_bytes: &pin.bytes,
                from_step: "publish",
                active_fence: None,
            };
            let report = verify_migration(&store, &input).unwrap();
            assert!(report.prefix_checkpoints_to_copy.contains(&before));
            let after = complete(&mut store, registration, "unreached");
            let result = verify_migration(&store, &input);
            assert!(
                matches!(&result, Err(MigrationError::InvalidEffectReplay(detail))
                    if detail.starts_with(after.as_str())
                        && detail.contains("source step hook was not reached during binding replay")),
                "{event}, {action}: {result:?}"
            );
        }
    }
}

#[test]
fn cutover_replays_a_completed_forward_exhaust_hook() {
    let (_dir, mut store) = make_store();
    let mut ir = step_hook_ir("on_exhaust", false);
    let fetch = ir.opcodes.iter().position(|op| op.path == "fetch").unwrap();
    ir.opcodes[fetch].op = "revise".into();
    ir.opcodes[fetch].operands = json!({
        "initial": {"expression": {"literal": "initial"}},
        "max_iterations": {"expression": {"literal": 1}},
        "upper_bound": 1, "on_exhaust": "emit_state"
    });
    ir.opcodes.retain(|op| !op.path.starts_with("fetch/body/"));
    ir.opcodes.insert(
        fetch + 1,
        serde_json::from_value(json!({
            "path": "fetch/next", "op": "continue",
            "operands": {"expression": {"ref": "message"}}
        }))
        .unwrap(),
    );
    let publish = ir.opcodes.pop().unwrap();
    ir.opcodes.sort_by_key(|op| op.path.starts_with("finish"));
    ir.opcodes.push(publish);
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());

    let fixture = AdmittedFixture::new(&ir.workflow_id);
    let pin = fixture.pin(&ir);
    let source = fixture.run(&ir, &pin, "source");
    fixture.admit(&mut store, &source);
    let frame = "fk1:fetch/$hook/finish/send";
    let effect = fetch_effect_at("source", &pin, &ir, frame, "captured");
    assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&effect, &EffectState::Completed(br#""captured""#.to_vec()))
        .unwrap();
    let bytes = fetch_checkpoint("captured");
    for key in [FrameKey::new("fk1:fetch").unwrap(), effect.frame] {
        store.record_checkpoint("source", &key, &bytes).unwrap();
    }
    let request = CutoverRequest {
        migration_id: "migration".into(),
        source_run_id: "source".into(),
        target_run_id: "target".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: Some(fixture.source(&source)),
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let target = fixture.run(&ir, &pin, "target");
    execute_cutover(&mut store, &request, &input, fixture.target(&target), 100).unwrap();
    assert_eq!(
        store
            .checkpoint("target", &FrameKey::new(frame).unwrap())
            .unwrap(),
        Some(bytes)
    );
}

#[test]
fn cutover_preserves_matching_and_skipped_step_filters() {
    use afl_engine::reducer::Error;
    use afl_ir::package::{self, LockMode};

    let (dir, mut store) = make_store();
    let path = dir.path().join("workflow.afl");
    std::fs::write(
        &path,
        r#"afl 1
subflow ready() -> Bool { emit true }
workflow inherited_filter {
  inputs { original: Identifier, items: List<Text> }
  limits { max_wall: 5m, max_active_wall: 5m }
  hook stopping on_step_complete(in.original != "unmatched") for inherited_filter {
    step trap = for item in in.items acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }
  step work = call ready()
  let later = work
  outputs { done: later }
}
"#,
    )
    .unwrap();
    let generated = package::load(&path, LockMode::Generate).unwrap();
    std::fs::write(dir.path().join("afl.lock"), generated.lock_bytes()).unwrap();
    let loaded = package::load(&path, LockMode::Pinned(generated.closure_digest())).unwrap();
    let program = Program::compile(&loaded, "workflow.afl").unwrap();
    let ir = program.ir();
    let hook = ir.opcodes.iter().find(|op| op.op == "hook").unwrap();
    let filter = FrameKey::new(format!(
        "fk1:work/$on_step_complete/$hook/{}/$filter",
        hook.path
    ))
    .unwrap();
    for (source, target, matched) in [("first", "second", false), ("third", "fourth", true)] {
        let original = if matched { "matched" } else { "unmatched" };
        let expect = |result: Result<Outcome, Error>| {
            if matched {
                assert!(matches!(
                    result,
                    Err(Error::Invalid("for source exceeds max_items"))
                ));
            } else {
                assert_eq!(result.unwrap(), Outcome::Succeeded(json!({"done": true})));
            }
        };
        expect(program.start(
            &mut store,
            source,
            &json!({"original": original, "items": ["a", "b"]}),
            &json!({}),
        ));
        let pin = store.run(source).unwrap().unwrap();
        let input = VerificationInput {
            source_run_id: source,
            old_pin_digest: &pin.pin_digest,
            new_pin_digest: &pin.pin_digest,
            old_ir: ir,
            old_pin_bytes: &pin.bytes,
            source_execution: None,
            new_ir: ir,
            new_pin_bytes: &pin.bytes,
            from_step: "later",
            active_fence: None,
        };
        let request = CutoverRequest {
            migration_id: format!("migration-{source}"),
            source_run_id: source.into(),
            target_run_id: target.into(),
            old_pin_digest: pin.pin_digest.clone(),
            new_pin_digest: pin.pin_digest.clone(),
            from_step: "later".into(),
            fence_owner_id: "owner".into(),
        };
        execute_cutover(
            &mut store,
            &request,
            &input,
            TargetRunAdmission::structural(target, pin.clone()),
            100,
        )
        .unwrap();
        expect(program.resume(&mut store, target));
        let decision = if matched {
            b"true".as_slice()
        } else {
            b"false".as_slice()
        };
        assert_eq!(
            store.checkpoint(target, &filter).unwrap().as_deref(),
            Some(decision)
        );
    }
}

#[test]
fn binding_replay_refuses_step_hooks_without_their_phase() {
    for event in ["on_error", "on_step_complete", "on_step_start"] {
        let (_dir, mut store) = make_store();
        let mut ir = step_hook_ir(event, false);
        if event == "on_step_start" {
            ir.opcodes.retain(|op| !op.path.starts_with("fetch/body/"));
            let index = ir.opcodes.iter().position(|op| op.path == "fetch").unwrap();
            ir.opcodes[index].op = "call".into();
            ir.opcodes[index].operands = json!({"operation": FETCH});
            ir.opcodes.insert(
                index,
                serde_json::from_value(json!({
                    "path": "fetch/approval", "op": "decide", "operands": {}
                }))
                .unwrap(),
            );
            ir.ir_digest.clear();
            ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
        }
        let fixture = AdmittedFixture::new(&ir.workflow_id);
        let pin = fixture.pin(&ir);
        let source = fixture.run(&ir, &pin, "source");
        fixture.admit(&mut store, &source);
        if event == "on_error" {
            store
                .record_checkpoint(
                    "source",
                    &FrameKey::new("fk1:fetch").unwrap(),
                    &fetch_checkpoint("captured"),
                )
                .unwrap();
        }
        let effect = fetch_effect_at(
            "source",
            &pin,
            &ir,
            &format!("fk1:fetch/${event}/$hook/finish/send"),
            "captured",
        );
        assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
        store
            .record_reconciliation(&effect, &EffectState::Completed(br#""captured""#.to_vec()))
            .unwrap();
        store
            .record_checkpoint("source", &effect.frame, &fetch_checkpoint("captured"))
            .unwrap();
        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: &pin.pin_digest,
            new_pin_digest: &pin.pin_digest,
            old_ir: &ir,
            old_pin_bytes: &pin.bytes,
            source_execution: Some(fixture.source(&source)),
            new_ir: &ir,
            new_pin_bytes: &pin.bytes,
            from_step: "publish",
            active_fence: None,
        };
        assert!(
            matches!(
                verify_migration(&store, &input),
                Err(MigrationError::InvalidEffectReplay(detail)) if detail.contains("source step hook phase")
            ),
            "{event}"
        );
    }
}

#[test]
fn cutover_rejects_changed_run_default() {
    assert_restart_refuses_run_default("", "input `label` resolves to a different value");
}

#[test]
fn cutover_checks_run_default_against_target_allowlist() {
    assert_restart_refuses_run_default(
        " within policy.labels",
        "target workflow inputs: invalid input outside allowlist",
    );
}

fn assert_restart_refuses_run_default(constraint: &str, expected: &str) {
    use afl_ir::package::{self, LockMode};

    let (dir, mut store) = make_store();
    let path = dir.path().join("workflow.afl");
    std::fs::write(
        &path,
        format!(
            r#"afl 1
workflow run_label {{
  policy {{ labels: List<Text> }}
  inputs {{ label: Text{constraint} = run.id }}
  let saved = in.label
  let read_again = in.label
  outputs {{ saved: saved, latest: read_again }}
}}
"#
        ),
    )
    .unwrap();
    let generated = package::load(&path, LockMode::Generate).unwrap();
    std::fs::write(dir.path().join("afl.lock"), generated.lock_bytes()).unwrap();
    let loaded = package::load(&path, LockMode::Pinned(generated.closure_digest())).unwrap();
    let program = afl_engine::reducer::Program::compile(&loaded, "workflow.afl").unwrap();
    let policy = json!({"labels": ["source"]});
    assert_eq!(
        program
            .start(&mut store, "source", &json!({}), &policy)
            .unwrap(),
        afl_engine::reducer::Outcome::Succeeded(json!({"saved": "source", "latest": "source"}))
    );
    let pin = store.run("source").unwrap().unwrap();
    let request = CutoverRequest {
        migration_id: "migration".into(),
        source_run_id: "source".into(),
        target_run_id: "target".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "read_again".into(),
        fence_owner_id: "owner".into(),
    };
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: program.ir(),
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: program.ir(),
        new_pin_bytes: &pin.bytes,
        from_step: "read_again",
        active_fence: None,
    };
    let dry_run = input.verify_for_target(&store, "target").unwrap_err();
    assert!(
        matches!(&dry_run, MigrationError::PinIncompatible(detail) if detail.contains(expected)),
        "{dry_run}"
    );
    let err = execute_cutover(
        &mut store,
        &request,
        &input,
        TargetRunAdmission::structural("target", pin.clone()),
        100,
    )
    .unwrap_err();
    assert!(
        matches!(&err, MigrationError::PinIncompatible(detail) if detail.contains(expected)),
        "{err}"
    );
    assert!(store.run("target").unwrap().is_none());
}

#[test]
fn cutover_rejects_a_changed_run_id_in_the_copied_prefix() {
    let error = cutover_with_run_metadata("run.id", true).unwrap_err();
    assert!(matches!(error, MigrationError::PrefixDivergence { step, .. } if step == "saved"));
    assert_eq!(
        cutover_with_run_metadata("run.started_by", true)
            .unwrap()
            .copied_checkpoints,
        1
    );
}

#[test]
fn cutover_rejects_a_run_id_read_after_the_cut_in_a_copied_subflow() {
    let (_dir, mut store) = make_store();
    let ir = afl_ir::compile(
        "metadata.afl",
        r#"afl 1
subflow pick() -> Identifier {
  let cursor = true
  emit run.id
}
workflow run_metadata {
  inputs { repo: Text }
  step saved = call pick()
  outputs { result: saved }
}
"#,
    )
    .unwrap()
    .ir;
    let pin = header(&ir);
    store.record_run("source", &pin).unwrap();
    store
        .record_checkpoint(
            "source",
            &FrameKey::new("fk1:saved").unwrap(),
            &fetch_checkpoint("source"),
        )
        .unwrap();
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "saved/cursor",
        active_fence: None,
    };
    assert_eq!(
        verify_migration(&store, &input)
            .unwrap()
            .prefix_checkpoints_to_copy,
        ["fk1:saved"]
    );
    assert!(matches!(
        input.verify_for_target(&store, "target"),
        Err(MigrationError::PrefixDivergence { detail, .. })
            if detail == "run.id differs under the target run"
    ));
}

#[test]
fn cutover_uses_explicit_inputs_without_an_execution_declaration() {
    assert_eq!(
        cutover_with_run_metadata("run.requested_by", false)
            .unwrap()
            .copied_checkpoints,
        1
    );
}

fn cutover_with_run_metadata(
    reference: &str,
    with_execution: bool,
) -> Result<afl_engine::migration::CutoverCommitResult, MigrationError> {
    let (_dir, mut store) = make_store();
    let source_text = format!(
        r#"afl 1
workflow run_metadata {{
  inputs {{ who: Principal = run.started_by }}
  let saved = {reference}
  let read_again = {{ prior: saved, explicit: in.who }}
  outputs {{ result: read_again }}
}}
"#,
    );
    let ir = afl_ir::compile("metadata.afl", &source_text).unwrap().ir;
    let mut fixture = AdmittedFixture::new(&ir.workflow_id);
    fixture.inputs = json!({"who": "principal:explicit@example.test"});
    let pin = fixture.pin(&ir);
    let source = fixture.run(&ir, &pin, "source");
    let target = fixture.run(&ir, &pin, "target");
    fixture.admit(&mut store, &source);
    let saved = if reference == "run.id" {
        "source"
    } else {
        ACTOR
    };
    store
        .record_checkpoint(
            &source.run_id,
            &FrameKey::new("fk1:saved").unwrap(),
            &fetch_checkpoint(saved),
        )
        .unwrap();
    let attested = if with_execution {
        fixture.source(&source)
    } else {
        SourceExecution::bindings_only(
            &source,
            &fixture.inputs,
            &fixture.empty,
            &fixture.empty,
            fixture.trust.owners(),
            None,
        )
    };
    let request = CutoverRequest {
        migration_id: "migration".into(),
        source_run_id: source.run_id.clone(),
        target_run_id: target.run_id.clone(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "read_again".into(),
        fence_owner_id: "owner".into(),
    };
    let input = VerificationInput {
        source_run_id: &source.run_id,
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: Some(attested),
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: &request.from_step,
        active_fence: None,
    };
    execute_cutover(&mut store, &request, &input, fixture.target(&target), 100)
}

#[test]
fn cutover_accepts_unchanged_run_dependent_cost_cap() {
    let (_dir, mut store) = make_store();
    let ir = afl_ir::compile(
        "budget.afl",
        r#"afl 1
workflow budget_wf {
  inputs { budget: Int<1..2> = match run.started_by { _ => { emit 1 } } }
  limits { max_wall: 2m, max_active_wall: 2m, max_cost_usd: in.budget }
  let saved = in.budget
  let read_again = in.budget
  outputs { saved: saved, latest: read_again }
}
"#,
    )
    .unwrap()
    .ir;
    let mut fixture = AdmittedFixture::new(&ir.workflow_id);
    fixture.inputs = json!({});
    let pin = fixture.pin(&ir);
    let source = fixture.run(&ir, &pin, "source");
    let target = fixture.run(&ir, &pin, "target");
    fixture.admit(&mut store, &source);
    let result = execute_cutover(
        &mut store,
        &CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: pin.pin_digest.clone(),
            new_pin_digest: pin.pin_digest.clone(),
            from_step: "read_again".into(),
            fence_owner_id: "owner".into(),
        },
        &VerificationInput {
            source_run_id: "source",
            old_pin_digest: &pin.pin_digest,
            new_pin_digest: &pin.pin_digest,
            old_ir: &ir,
            old_pin_bytes: &pin.bytes,
            source_execution: Some(fixture.source(&source)),
            new_ir: &ir,
            new_pin_bytes: &pin.bytes,
            from_step: "read_again",
            active_fence: None,
        },
        fixture.target(&target),
        100,
    )
    .unwrap();
    assert_eq!(result.record.state, CutoverState::Committed);
}

const NESTED_TEARDOWN_SOURCE: &str = r#"afl 1
workflow nested_teardown {
  inputs { first: Bool }
  limits { max_wall: 5m, max_active_wall: 5m }
  step picked = branch in.first {
    true => {
      let restart_here = 41
      obligation outer(on: always) {
        obligation inner(on: always) {
          hook notice on_drain() for nested_teardown {
            let hook_witness = "hook"
          }
          obligation finish(on: always) {
            let obligation_witness = "obligation"
          }
        }
      }
      emit restart_here
    }
    else => { emit 0 }
  }
  hook alternate on_drain() for nested_teardown { let alternate_witness = true }
  outputs { picked: picked }
}
"#;

const NESTED_OUTER: &str = "fk1:picked/$arm0/outer";
const NESTED_INNER: &str = "fk1:picked/$arm0/outer/inner";
const NESTED_FINISH: &str = "fk1:picked/$arm0/outer/inner/finish";

fn nested_teardown_program(source: &str) -> Program {
    use afl_ir::package::{self, LockMode};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.afl");
    std::fs::write(&path, source).unwrap();
    let generated = package::load(&path, LockMode::Generate).unwrap();
    std::fs::write(dir.path().join("afl.lock"), generated.lock_bytes()).unwrap();
    let loaded = package::load(&path, LockMode::Pinned(generated.closure_digest())).unwrap();
    Program::compile(&loaded, "workflow.afl").unwrap()
}

fn seed_nested_teardown(
    store: &mut Store,
    program: &Program,
    hook_path: Option<&str>,
) -> RunHeader {
    program
        .start(store, "seed", &json!({"first": true}), &json!({}))
        .unwrap();
    let pin = store.run("seed").unwrap().unwrap();
    store.record_run("source", &pin).unwrap();
    for path in ["fk1:picked", NESTED_OUTER, NESTED_INNER] {
        let frame = FrameKey::new(path).unwrap();
        let mut bytes = store.checkpoint("seed", &frame).unwrap().unwrap();
        if let Some(hook_path) = hook_path.filter(|_| path == NESTED_INNER) {
            let mut checkpoint: Value = serde_json::from_slice(&bytes).unwrap();
            checkpoint["drain_hooks"][0]["path"] = json!(hook_path);
            bytes = serde_json::to_vec(&checkpoint).unwrap();
        }
        store.record_checkpoint("source", &frame, &bytes).unwrap();
    }
    for (path, name, settled) in [
        (NESTED_OUTER, "outer", true),
        (NESTED_INNER, "inner", true),
        (NESTED_FINISH, "finish", false),
    ] {
        let frame = FrameKey::new(path).unwrap();
        store
            .register_obligation("source", name, &frame, "always")
            .unwrap();
        if settled {
            store.mark_obligation_settled("source", &frame).unwrap();
        }
    }
    pin
}

fn nested_teardown_input<'a>(program: &'a Program, pin: &'a RunHeader) -> VerificationInput<'a> {
    VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: program.ir(),
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: program.ir(),
        new_pin_bytes: &pin.bytes,
        from_step: "picked/$arm0/restart_here",
        active_fence: None,
    }
}

#[test]
fn restarted_cleanup_shares_the_memory_of_the_run() {
    assert_restarted_registration_memory("cleanup(on: always)", None);
}

#[test]
fn restarted_obligation_shares_the_memory_of_the_run() {
    assert_restarted_registration_memory("obligation finish(on: always)", Some("finish"));
}

fn assert_restarted_registration_memory(registration: &str, obligation: Option<&str>) {
    use afl_engine::storage::MemoryScopeKey;

    let source = r#"afl 1
workflow restart_memory {
  limits { max_active_wall: 10m, max_wall: 10m }
  policy { org_ns: Text }
  memory local_kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory entity_kv : KeyValue<Text, Text> {
    scope: entity("example")
    min_trust: Untrusted
  }
  step write_prefix = call local_kv.put(key: "prefix", value: "before", timeout: 1m)
  step picked = branch true {
    true => {
      REGISTER {
        step local_write = call local_kv.put(key: "teardown", value: "written", timeout: 1m)
        step entity_write = call entity_kv.put(key: "teardown", value: "written", timeout: 1m)
      }
      emit true
    }
    else => { emit false }
  }
  let restart_here = picked
  step body_write = call local_kv.put(key: "body", value: "after", timeout: 1m)
  outputs { done: restart_here }
}
"#;
    let program = nested_teardown_program(&source.replace("REGISTER", registration));
    let (_seed_dir, mut seed) = make_store();
    let (_dir, mut store) = make_store();
    let expected = Outcome::Succeeded(json!({"done": true}));
    assert_eq!(
        program
            .start(&mut seed, "source", &json!({}), &json!({"org_ns": "acme"}))
            .unwrap(),
        expected
    );
    let pin = seed.run("source").unwrap().unwrap();

    // Stage the source at the branch checkpoint, before any teardown runs.
    store.record_run("source", &pin).unwrap();
    for path in [
        "fk1:local_kv",
        "fk1:entity_kv",
        "fk1:write_prefix",
        "fk1:picked",
    ] {
        let frame = FrameKey::new(path).unwrap();
        let bytes = seed.checkpoint("source", &frame).unwrap().unwrap();
        store.record_checkpoint("source", &frame, &bytes).unwrap();
    }
    if let Some(name) = obligation {
        let frame = FrameKey::new(format!("fk1:picked/$arm0/{name}")).unwrap();
        store
            .register_obligation("source", name, &frame, "always")
            .unwrap();
    }
    let source_scope = MemoryScopeKey::for_run("source").unwrap();
    store
        .memory_kv_put(&source_scope, "local_kv", br#""prefix""#, br#""before""#)
        .unwrap();
    let input = VerificationInput {
        from_step: "restart_here",
        ..nested_teardown_input(&program, &pin)
    };
    execute_cutover(
        &mut store,
        &CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: pin.pin_digest.clone(),
            new_pin_digest: pin.pin_digest.clone(),
            from_step: input.from_step.into(),
            fence_owner_id: "owner".into(),
        },
        &input,
        TargetRunAdmission::structural("target", pin.clone()),
        100,
    )
    .unwrap();
    assert_eq!(program.resume(&mut store, "target").unwrap(), expected);
    let frame = FrameKey::new("fk1:picked").unwrap();
    assert_eq!(
        store.checkpoint("target", &frame).unwrap(),
        store.checkpoint("source", &frame).unwrap()
    );

    // A restart copies the memory declaration, so the main body and the teardown of the
    // restarted run continue with the rows written before it.
    let rows = store.memory_kv_entries(&source_scope, "local_kv").unwrap();
    let keys: Vec<_> = rows.iter().map(|(key, _)| key.as_slice()).collect();
    assert_eq!(
        keys,
        [br#""body""#.as_slice(), br#""prefix""#, br#""teardown""#]
    );
    let target_scope = MemoryScopeKey::for_run("target").unwrap();
    assert!(
        store
            .memory_kv_entries(&target_scope, "local_kv")
            .unwrap()
            .is_empty()
    );
    let entity_scope = MemoryScopeKey::for_entity("acme", br#""example""#).unwrap();
    let shared = store
        .memory_kv_get(&entity_scope, "entity_kv", br#""teardown""#)
        .unwrap()
        .unwrap();
    assert_eq!(shared.value, br#""written""#);
    assert_eq!(shared.version, 1);
}

#[test]
fn restart_replays_nested_obligation_and_drain_hook_once() {
    let (_dir, mut store) = make_store();
    let program = nested_teardown_program(NESTED_TEARDOWN_SOURCE);
    let pin = seed_nested_teardown(&mut store, &program, None);
    let input = nested_teardown_input(&program, &pin);
    let cutover = execute_cutover(
        &mut store,
        &CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: pin.pin_digest.clone(),
            new_pin_digest: pin.pin_digest.clone(),
            from_step: input.from_step.into(),
            fence_owner_id: "owner".into(),
        },
        &input,
        TargetRunAdmission::structural("target", pin.clone()),
        100,
    )
    .unwrap();
    assert_eq!(
        cutover.verification.prefix_checkpoints_to_copy,
        ["fk1:picked", NESTED_OUTER, NESTED_INNER].map(str::to_owned),
    );
    let finish = FrameKey::new(NESTED_FINISH).unwrap();
    assert_eq!(
        store.obligation_settled("target", &finish).unwrap(),
        Some(false),
    );

    let expected = Outcome::Succeeded(json!({"picked": 41}));
    assert_eq!(program.resume(&mut store, "target").unwrap(), expected);
    for (path, value) in [
        (
            "fk1:$drain/$hook/picked/$arm0/outer/inner/notice/hook_witness",
            "hook",
        ),
        (
            "fk1:picked/$arm0/outer/inner/finish/obligation_witness",
            "obligation",
        ),
    ] {
        let frame = FrameKey::new(path).unwrap();
        let bytes = store.checkpoint("target", &frame).unwrap().unwrap();
        let checkpoint: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(checkpoint["control"]["value"], value);
    }
    assert_eq!(
        store.obligation_settled("target", &finish).unwrap(),
        Some(true),
    );
    let checkpoints = store.list_checkpoints("target").unwrap();
    assert_eq!(program.resume(&mut store, "target").unwrap(), expected);
    assert_eq!(store.list_checkpoints("target").unwrap(), checkpoints);
}

#[test]
fn restart_rejects_changed_registration_in_nested_checkpoint() {
    let (_dir, mut store) = make_store();
    let old = nested_teardown_program(NESTED_TEARDOWN_SOURCE);
    let new = nested_teardown_program(&NESTED_TEARDOWN_SOURCE.replace(
        "let alternate_witness = true",
        "let alternate_witness = false",
    ));
    // Use a separate hook opcode to exercise validation of the inner checkpoint itself.
    let old_pin = seed_nested_teardown(&mut store, &old, Some("alternate"));
    new.start(
        &mut store,
        "pin-fixture",
        &json!({"first": true}),
        &json!({}),
    )
    .unwrap();
    let new_pin = store.run("pin-fixture").unwrap().unwrap();
    let input = nested_teardown_input(&old, &old_pin);
    verify_migration(&store, &input).unwrap();
    let result = verify_migration(
        &store,
        &VerificationInput {
            new_pin_digest: &new_pin.pin_digest,
            new_ir: new.ir(),
            new_pin_bytes: &new_pin.bytes,
            ..input
        },
    );
    assert!(
        matches!(
            &result,
            Err(MigrationError::PrefixDivergence { step, detail })
                if step == "alternate" && detail.contains(NESTED_INNER)
        ),
        "{result:?}",
    );
}

#[test]
fn four_state_cutover_commits_prefix_checkpoints_and_fences_source_permanently() {
    let (_dir, mut store) = make_store();
    let old_ir = sample_ir("release_train", "build-v1", "notify-v1");
    let new_ir = sample_ir("release_train", "build-v1", "notify-v2");
    let fixture = AdmittedFixture::new(&old_ir.workflow_id);
    let old_header = fixture.pin(&old_ir);
    let old_pin = old_header.pin_digest.as_str();
    let new_header = fixture.pin(&new_ir);
    let new_pin = new_header.pin_digest.as_str();

    let source = fixture.run(&old_ir, &old_header, "run-src");
    fixture.admit(&mut store, &source);
    let fk_fetch = FrameKey::new("fk1:fetch").unwrap();
    let fk_publish = FrameKey::new("fk1:publish").unwrap();
    store
        .record_checkpoint("run-src", &fk_fetch, &fetch_checkpoint("artifact-1"))
        .unwrap();
    store
        .record_checkpoint("run-src", &fk_publish, b"{\"stale\":true}")
        .unwrap();

    // Complete an effect in the committed prefix.
    let eff = fetch_effect("run-src", &old_header, &old_ir, "build-v1");
    assert_eq!(store.reserve_effect(&eff).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&eff, &EffectState::Completed(b"\"artifact-1\"".to_vec()))
        .unwrap();

    let req = CutoverRequest {
        migration_id: "mig-1".into(),
        source_run_id: "run-src".into(),
        target_run_id: "run-dst".into(),
        old_pin_digest: old_pin.into(),
        new_pin_digest: new_pin.into(),
        from_step: "publish".into(),
        fence_owner_id: "worker-a".into(),
    };

    // State 1: CutoverPending fences source run immediately.
    let v_input = VerificationInput {
        source_run_id: "run-src",
        old_pin_digest: old_pin,
        new_pin_digest: new_pin,
        old_ir: &old_ir,
        old_pin_bytes: &old_header.bytes,
        source_execution: Some(fixture.source(&source)),
        new_ir: &new_ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let invalid_target = || {
        let mut admission = fixture.target(&fixture.run(&new_ir, &new_header, &req.target_run_id));
        admission.header.bytes.clear();
        admission
    };
    assert!(matches!(
        execute_cutover(&mut store, &req, &v_input, invalid_target(), 999),
        Err(MigrationError::InvalidTargetAdmission(_))
    ));
    assert!(store.migration(&req.migration_id).unwrap().is_none());
    assert_eq!(
        store.run_fence_status(&req.source_run_id).unwrap(),
        RunFenceStatus::Unfenced
    );
    assert!(store.run(&req.target_run_id).unwrap().is_none());
    assert!(
        store
            .list_checkpoints(&req.target_run_id)
            .unwrap()
            .is_empty()
    );

    for wrong_source in [false, true] {
        let other = sample_ir("release_train", "build-v1", "different");
        let wrong = if wrong_source {
            VerificationInput {
                old_ir: &other,
                ..v_input.clone()
            }
        } else {
            VerificationInput {
                new_ir: &other,
                ..v_input.clone()
            }
        };
        assert!(matches!(
            execute_cutover(
                &mut store,
                &req,
                &wrong,
                fixture.target(&fixture.run(&new_ir, &new_header, &req.target_run_id)),
                999
            ),
            Err(MigrationError::PinIncompatible(_))
        ));
        assert!(store.migration(&req.migration_id).unwrap().is_none());
        assert_eq!(
            store.run_fence_status(&req.source_run_id).unwrap(),
            RunFenceStatus::Unfenced
        );
        assert!(store.run(&req.target_run_id).unwrap().is_none());
    }
    let pending = begin_cutover(
        &mut store,
        &req,
        &v_input,
        &fixture.target(&fixture.run(&new_ir, &new_header, &req.target_run_id)),
        1_000,
    )
    .unwrap();
    assert_eq!(pending.state, CutoverState::CutoverPending);
    assert_eq!(pending.fence_epoch, 1);
    assert!(matches!(
        store.run_fence_status("run-src").unwrap(),
        RunFenceStatus::CutoverActive {
            state: CutoverState::CutoverPending,
            fence_epoch: 1,
            ..
        }
    ));

    // Any stale attempt to dispatch a new effect on the fenced source run fails closed.
    let stale_eff = effect_req("run-src", "fk1:publish", "eff-stale", "idem-stale");
    assert!(matches!(
        store.reserve_effect(&stale_eff),
        Err(StoreError::RunFenced)
    ));

    // State 2: Reconciling.
    let reconciling =
        enter_reconciling(&mut store, "mig-1", "worker-a", pending.fence_epoch, 1_010).unwrap();
    assert_eq!(reconciling.state, CutoverState::Reconciling);

    // State 3a: Committed.
    assert!(matches!(
        commit_cutover(
            &mut store,
            "mig-1",
            "worker-a",
            reconciling.fence_epoch,
            &v_input,
            invalid_target(),
            1_020
        ),
        Err(MigrationError::InvalidTargetAdmission(_))
    ));
    assert_eq!(
        store.migration(&req.migration_id).unwrap(),
        Some(reconciling.clone())
    );
    assert!(store.run(&req.target_run_id).unwrap().is_none());
    assert!(
        store
            .list_checkpoints(&req.target_run_id)
            .unwrap()
            .is_empty()
    );
    let committed = commit_cutover(
        &mut store,
        "mig-1",
        "worker-a",
        reconciling.fence_epoch,
        &v_input,
        fixture.target(&fixture.run(&new_ir, &new_header, "run-dst")),
        1_020,
    )
    .unwrap();
    assert_eq!(committed.record.state, CutoverState::Committed);
    assert_eq!(committed.record.committed_at_ms, Some(1_020));
    assert_eq!(committed.copied_checkpoints, 1);
    assert_eq!(committed.verification.inherited_paid_key_count, 1);

    // Target run has ONLY the prefix checkpoint (`fk1:fetch`), NOT `fk1:publish`.
    assert_eq!(
        store.checkpoint("run-dst", &fk_fetch).unwrap(),
        Some(fetch_checkpoint("artifact-1"))
    );
    assert_eq!(store.checkpoint("run-dst", &fk_publish).unwrap(), None);

    // Source run remains permanently fenced as Migrated.
    assert!(matches!(
        store.run_fence_status("run-src").unwrap(),
        RunFenceStatus::Migrated {
            ref target_run_id,
            ..
        } if target_run_id == "run-dst"
    ));
    assert!(matches!(
        store.reserve_effect(&stale_eff),
        Err(StoreError::RunFenced)
    ));
}

#[test]
fn verify_refuses_misbound_step_hook_checkpoints() {
    let ir = step_hook_ir("on_step_complete", false);
    let pin = header(&ir);
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    for path in [
        "fk1:fetch/$on_error/$hook/finish/witness",
        "fk1:publish/$on_step_complete/$hook/finish/witness",
        "fk1:fetch/body/work/$on_step_start/$hook/start/witness",
    ] {
        let (_dir, mut store) = make_store();
        store.record_run("source", &pin).unwrap();
        let frame = FrameKey::new(path).unwrap();
        store
            .record_checkpoint("source", &frame, &fetch_checkpoint("captured"))
            .unwrap();
        assert!(matches!(
            verify_migration(&store, &input),
            Err(MigrationError::InvalidEffectReplay(detail))
                if detail == format!("{path}: unbound replay checkpoint")
        ));
    }
}

#[test]
fn abort_unfences_source_run_and_allows_subsequent_retry_with_bumped_epoch() {
    let (_dir, mut store) = make_store();
    let ir = sample_ir("wf", "a", "b");
    let fixture = AdmittedFixture::new(&ir.workflow_id);
    let old_header = fixture.pin(&ir);
    let old_pin = old_header.pin_digest.as_str();
    let new_header = fixture.pin(&ir);
    let new_pin = new_header.pin_digest.as_str();

    let source = fixture.run(&ir, &old_header, "run-1");
    fixture.admit(&mut store, &source);

    let req1 = CutoverRequest {
        migration_id: "mig-abort".into(),
        source_run_id: "run-1".into(),
        target_run_id: "run-2a".into(),
        old_pin_digest: old_pin.into(),
        new_pin_digest: new_pin.into(),
        from_step: "publish".into(),
        fence_owner_id: "worker-1".into(),
    };
    let v_input = VerificationInput {
        source_run_id: "run-1",
        old_pin_digest: old_pin,
        new_pin_digest: new_pin,
        old_ir: &ir,
        old_pin_bytes: &old_header.bytes,
        source_execution: Some(fixture.source(&source)),
        new_ir: &ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let pending = begin_cutover(
        &mut store,
        &req1,
        &v_input,
        &fixture.target(&fixture.run(&ir, &new_header, &req1.target_run_id)),
        100,
    )
    .unwrap();
    assert_eq!(pending.fence_epoch, 1);

    let aborted = abort_cutover(
        &mut store,
        "mig-abort",
        "worker-1",
        pending.fence_epoch,
        "operator cancelled",
        110,
    )
    .unwrap();
    assert_eq!(aborted.state, CutoverState::AbortedUnfenced);
    assert_eq!(aborted.abort_reason.as_deref(), Some("operator cancelled"));
    assert_eq!(
        store.run_fence_status("run-1").unwrap(),
        RunFenceStatus::Unfenced
    );

    // Source run can now safely reserve effects again.
    let eff = fetch_effect("run-1", &old_header, &ir, "a");
    assert_eq!(store.reserve_effect(&eff).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&eff, &EffectState::Completed(b"\"done\"".to_vec()))
        .unwrap();
    let fetch_checkpoint = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":"done"}}"#;
    store
        .record_checkpoint(&eff.run_id, &eff.frame, fetch_checkpoint)
        .unwrap();

    // A second migration attempt succeeds with fence_epoch = 2.
    let req2 = CutoverRequest {
        migration_id: "mig-retry".into(),
        source_run_id: "run-1".into(),
        target_run_id: "run-2b".into(),
        old_pin_digest: old_pin.into(),
        new_pin_digest: new_pin.into(),
        from_step: "publish".into(),
        fence_owner_id: "worker-2".into(),
    };
    let res = execute_cutover(
        &mut store,
        &req2,
        &v_input,
        fixture.target(&fixture.run(&ir, &new_header, "run-2b")),
        200,
    )
    .unwrap();
    assert_eq!(res.record.state, CutoverState::Committed);
    assert_eq!(res.record.fence_epoch, 2);
    assert_eq!(res.record.fence_owner_id, req2.fence_owner_id);
    assert_eq!(
        store.list_checkpoints(&req2.target_run_id).unwrap(),
        vec![(eff.frame.clone(), fetch_checkpoint.to_vec())]
    );
    assert_eq!(res.verification.inherited_paid_key_count, 1);
    assert!(
        store
            .list_run_effects(&req2.target_run_id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn crash_recovery_at_every_state_boundary_prevents_split_brain() {
    let (_dir, mut store) = make_store();
    let old_ir = sample_ir("crash_wf", "step1", "step2-old");
    let new_ir = sample_ir("crash_wf", "step1", "step2-new");
    let fixture = AdmittedFixture::new(&old_ir.workflow_id);
    let old_header = fixture.pin(&old_ir);
    let old_pin = old_header.pin_digest.as_str();
    let new_header = fixture.pin(&new_ir);
    let new_pin = new_header.pin_digest.as_str();

    let source = fixture.run(&old_ir, &old_header, "run-c");
    fixture.admit(&mut store, &source);
    let in_flight = fetch_effect("run-c", &old_header, &old_ir, "step1");
    assert_eq!(store.reserve_effect(&in_flight).unwrap(), Reservation::Send);
    store
        .record_checkpoint(
            "run-c",
            &in_flight.frame,
            &fetch_checkpoint("reconciled-result"),
        )
        .unwrap();

    let req = CutoverRequest {
        migration_id: "mig-crash".into(),
        source_run_id: "run-c".into(),
        target_run_id: "run-c-next".into(),
        old_pin_digest: old_pin.into(),
        new_pin_digest: new_pin.into(),
        from_step: "publish".into(),
        fence_owner_id: "crashed-worker-1".into(),
    };

    // Crash 1: right after CutoverPending.
    let v_input = VerificationInput {
        source_run_id: "run-c",
        old_pin_digest: old_pin,
        new_pin_digest: new_pin,
        old_ir: &old_ir,
        old_pin_bytes: &old_header.bytes,
        source_execution: Some(fixture.source(&source)),
        new_ir: &new_ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let pending = begin_cutover(
        &mut store,
        &req,
        &v_input,
        &fixture.target(&fixture.run(&new_ir, &new_header, &req.target_run_id)),
        1000,
    )
    .unwrap();
    assert_eq!(pending.fence_epoch, 1);

    let RecoveryAction::ResumeCutoverPending(rec1) =
        recover_migration(&mut store, "mig-crash", "recovery-worker-2", 1050).unwrap()
    else {
        panic!("expected ResumeCutoverPending");
    };
    assert_eq!(rec1.fence_owner_id, "recovery-worker-2");
    assert_eq!(rec1.fence_epoch, 2);

    // Stale pre-crash worker cannot transition (split-brain blocked).
    assert!(enter_reconciling(&mut store, "mig-crash", "crashed-worker-1", 1, 1060).is_err());

    // Recovered worker enters Reconciling.
    let reconciling =
        enter_reconciling(&mut store, "mig-crash", "recovery-worker-2", 2, 1070).unwrap();
    assert_eq!(reconciling.state, CutoverState::Reconciling);

    // Crash 2: right after entering Reconciling while effect is still unsettled.
    let RecoveryAction::ResumeReconciling(rec2) =
        recover_migration(&mut store, "mig-crash", "recovery-worker-3", 1100).unwrap()
    else {
        panic!("expected ResumeReconciling");
    };
    assert_eq!(rec2.fence_owner_id, "recovery-worker-3");
    assert_eq!(rec2.fence_epoch, 3);

    // Stale worker-2 cannot reconcile or commit.
    assert!(
        reconcile_effect(
            &mut store,
            "mig-crash",
            "recovery-worker-2",
            2,
            &in_flight,
            &EffectState::Completed(b"\"ok\"".to_vec()),
        )
        .is_err()
    );

    // Commit fails closed while `eff-inflight` is still Reserved.
    let err = commit_cutover(
        &mut store,
        "mig-crash",
        "recovery-worker-3",
        3,
        &v_input,
        fixture.target(&fixture.run(&new_ir, &new_header, "run-c-next")),
        1110,
    )
    .unwrap_err();
    assert!(matches!(err, MigrationError::UnreconciledEffects(ref list) if list.len() == 1));

    // Reconcile the in-flight effect under valid fence ownership (no re-dispatch).
    reconcile_effect(
        &mut store,
        "mig-crash",
        "recovery-worker-3",
        3,
        &in_flight,
        &EffectState::Completed(b"\"reconciled-result\"".to_vec()),
    )
    .unwrap();

    // Now commit succeeds.
    let committed = commit_cutover(
        &mut store,
        "mig-crash",
        "recovery-worker-3",
        3,
        &v_input,
        fixture.target(&fixture.run(&new_ir, &new_header, "run-c-next")),
        1120,
    )
    .unwrap();
    assert_eq!(committed.record.state, CutoverState::Committed);

    // Crash 3: after Committed — recovery is idempotent.
    let RecoveryAction::AlreadyCommitted(done) =
        recover_migration(&mut store, "mig-crash", "recovery-worker-4", 1200).unwrap()
    else {
        panic!("expected AlreadyCommitted");
    };
    assert_eq!(done.target_run_id, "run-c-next");
    assert_eq!(done.fence_epoch, 3);
}

#[test]
fn verify_migration_rejects_incompatible_pins_prefix_mutations_and_bad_lineage() {
    let (_dir, mut store) = make_store();
    let old_ir = sample_ir("wf_a", "fetch-v1", "pub-v1");
    let old_header = header(&old_ir);
    let old_pin = old_header.pin_digest.as_str();

    store.record_run("run-v", &old_header.clone()).unwrap();

    // 1. Pin mismatch.
    let err = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "run-v",
            old_pin_digest: "sha256:wrong",
            new_pin_digest: old_pin,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: None,
            new_ir: &old_ir,
            new_pin_bytes: &old_header.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap_err();
    assert!(matches!(err, MigrationError::PinMismatch { .. }));

    // 2. Workflow mismatch.
    let other_wf = sample_ir("wf_b", "fetch-v1", "pub-v1");
    let other = header(&other_wf);
    let err = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "run-v",
            old_pin_digest: old_pin,
            new_pin_digest: &other.pin_digest,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: None,
            new_ir: &other_wf,
            new_pin_bytes: &other.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap_err();
    assert!(matches!(err, MigrationError::WorkflowMismatch { .. }));

    // 3. Committed-prefix argument mutation (fetch changed before from_step = publish).
    let mutated_prefix = sample_ir("wf_a", "fetch-v2-CHANGED", "pub-v1");
    let new_header = header(&mutated_prefix);
    let new_pin = new_header.pin_digest.as_str();
    let err = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "run-v",
            old_pin_digest: old_pin,
            new_pin_digest: new_pin,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: None,
            new_ir: &mutated_prefix,
            new_pin_bytes: &new_header.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap_err();
    assert!(matches!(err, MigrationError::PrefixDivergence { ref step, .. } if step == "fetch"));

    // 4. execute_cutover auto-aborts and unfences when verification fails.
    let req = CutoverRequest {
        migration_id: "mig-fail".into(),
        source_run_id: "run-v".into(),
        target_run_id: "run-v-target".into(),
        old_pin_digest: old_pin.into(),
        new_pin_digest: new_pin.into(),
        from_step: "publish".into(),
        fence_owner_id: "cli".into(),
    };
    let err = execute_cutover(
        &mut store,
        &req,
        &VerificationInput {
            source_run_id: "run-v",
            old_pin_digest: old_pin,
            new_pin_digest: new_pin,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: None,
            new_ir: &mutated_prefix,
            new_pin_bytes: &new_header.bytes,
            from_step: "publish",
            active_fence: None,
        },
        TargetRunAdmission::structural("run-v-target", new_header.clone()),
        500,
    )
    .unwrap_err();
    assert!(matches!(err, MigrationError::PrefixDivergence { .. }));
    assert_eq!(
        store.migration("mig-fail").unwrap().unwrap().state,
        CutoverState::AbortedUnfenced
    );
    assert_eq!(
        store.run_fence_status("run-v").unwrap(),
        RunFenceStatus::Unfenced
    );

    // 5. Corrupted checkpoint lineage (unknown step in source checkpoints).
    store
        .record_checkpoint(
            "run-v",
            &FrameKey::new("fk1:ghost_step").unwrap(),
            b"{\"bad\":1}",
        )
        .unwrap();
    let compatible_new = sample_ir("wf_a", "fetch-v1", "pub-v2");
    let compatible = header(&compatible_new);
    let err = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "run-v",
            old_pin_digest: old_pin,
            new_pin_digest: &compatible.pin_digest,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: None,
            new_ir: &compatible_new,
            new_pin_bytes: &compatible.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap_err();
    assert!(matches!(err, MigrationError::InvalidCheckpointLineage(_)));

    // 6. infer_restart_step picks the first divergent step when --step is omitted.
    let inferred = infer_restart_step(&store, "run-v", &old_ir, &compatible_new).unwrap();
    assert_eq!(inferred, "publish");
}

#[test]
fn paid_key_cow_index_inherits_read_only_across_generations_and_blocks_double_spend() {
    let (_dir, mut store) = make_store();
    let ir1 = sample_ir("billing_wf", "charge", "notify-1");
    let ir2 = sample_ir("billing_wf", "charge", "notify-2");
    let ir3 = sample_ir("billing_wf", "charge", "notify-3");
    let fixture = AdmittedFixture::new(&ir1.workflow_id);
    let h1 = fixture.pin(&ir1);
    let pin1 = h1.pin_digest.as_str();
    let h2 = fixture.pin(&ir2);
    let pin2 = h2.pin_digest.as_str();
    let h3 = fixture.pin(&ir3);
    let pin3 = h3.pin_digest.as_str();

    // Generation 0: run-1 settles a paid effect.
    let run1 = fixture.run(&ir1, &h1, "run-1");
    let run2 = fixture.run(&ir2, &h2, "run-2");
    let run3 = fixture.run(&ir3, &h3, "run-3");
    fixture.admit(&mut store, &run1);
    let eff1 = fetch_effect("run-1", &h1, &ir1, "charge");
    let paid_key = &eff1.idempotency_key;
    assert_eq!(store.reserve_effect(&eff1).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&eff1, &EffectState::Completed(br#""paid""#.to_vec()))
        .unwrap();

    store
        .record_checkpoint("run-1", &eff1.frame, &fetch_checkpoint("paid"))
        .unwrap();

    // Migrate run-1 -> run-2.
    execute_cutover(
        &mut store,
        &CutoverRequest {
            migration_id: "mig-1-2".into(),
            source_run_id: "run-1".into(),
            target_run_id: "run-2".into(),
            old_pin_digest: pin1.into(),
            new_pin_digest: pin2.into(),
            from_step: "publish".into(),
            fence_owner_id: "worker".into(),
        },
        &VerificationInput {
            source_run_id: "run-1",
            old_pin_digest: pin1,
            new_pin_digest: pin2,
            old_ir: &ir1,
            old_pin_bytes: &h1.bytes,
            source_execution: Some(fixture.source(&run1)),
            new_ir: &ir2,
            new_pin_bytes: &h2.bytes,
            from_step: "publish",
            active_fence: None,
        },
        fixture.target(&run2),
        1_000,
    )
    .unwrap();

    // Generation 1 (run-2) writes a new paid key into its COW overlay.
    {
        let mut cow = PaidKeyCowIndex::new(&mut store);
        let inherited = cow
            .lookup("run-2", "auth-1", paid_key)
            .unwrap()
            .expect("inherited paid key from run-1");
        assert!(inherited.inherited);
        assert_eq!(inherited.origin_run_id, "run-1");

        let overlay_rec = PaidKeyOverlayRecord {
            authority_instance_id: "auth-1".into(),
            idempotency_key: "idem-overlay-run2".into(),
            effect_id: "eff-pay-2".into(),
            op_id: "@std/notify@1.send@1".into(),
            args_digest: "sha256:args2".into(),
            result_digest: "sha256:res2".into(),
            cost_microusd: 500,
            recorded_at_ms: 1_100,
        };
        assert_eq!(
            cow.record_overlay("run-2", &overlay_rec).unwrap(),
            PaidKeyWrite::Recorded
        );
        // Ancestor run-1 does NOT see run-2's COW overlay write.
        assert!(
            cow.lookup("run-1", "auth-1", "idem-overlay-run2")
                .unwrap()
                .is_none()
        );
    }

    // Migrate run-2 -> run-3 (multi-hop lineage).
    execute_cutover(
        &mut store,
        &CutoverRequest {
            migration_id: "mig-2-3".into(),
            source_run_id: "run-2".into(),
            target_run_id: "run-3".into(),
            old_pin_digest: pin2.into(),
            new_pin_digest: pin3.into(),
            from_step: "publish".into(),
            fence_owner_id: "worker".into(),
        },
        &VerificationInput {
            source_run_id: "run-2",
            old_pin_digest: pin2,
            new_pin_digest: pin3,
            old_ir: &ir2,
            old_pin_bytes: &h2.bytes,
            source_execution: Some(fixture.source(&run2)),
            new_ir: &ir3,
            new_pin_bytes: &h3.bytes,
            from_step: "publish",
            active_fence: None,
        },
        fixture.target(&run3),
        2_000,
    )
    .unwrap();

    // A target cannot drop an inherited checkpoint simply because it has
    // no local effect row for the ancestor's paid call.
    let replay = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "run-3",
            old_pin_digest: pin3,
            new_pin_digest: pin3,
            old_ir: &ir3,
            old_pin_bytes: &h3.bytes,
            source_execution: Some(fixture.source(&run3)),
            new_ir: &ir3,
            new_pin_bytes: &h3.bytes,
            from_step: "fetch",
            active_fence: None,
        },
    );
    assert!(matches!(
        replay,
        Err(MigrationError::InvalidCheckpointLineage(_))
    ));

    // Verify run-3 has 0 copied effect rows in `effects` (zero payload copying),
    // yet sees BOTH run-1 and run-2 paid keys read-only via COW lineage.
    assert!(store.list_run_effects("run-3").unwrap().is_empty());
    assert_eq!(
        store.checkpoint("run-3", &eff1.frame).unwrap(),
        Some(fetch_checkpoint("paid"))
    );

    {
        let mut cow = PaidKeyCowIndex::new(&mut store);
        let lineage = cow.lineage("run-3").unwrap();
        assert_eq!(lineage.len(), 2);
        assert_eq!(lineage[0].parent_run_id, "run-2");
        assert_eq!(lineage[0].generation, 2);
        assert_eq!(lineage[1].parent_run_id, "run-1");
        assert_eq!(lineage[1].generation, 1);

        let all_keys = cow.list_effective("run-3").unwrap();
        assert_eq!(all_keys.len(), 2);
        assert!(cow.is_paid("run-3", "auth-1", paid_key).unwrap());
        assert!(cow.is_paid("run-3", "auth-1", "idem-overlay-run2").unwrap());

        // Idempotent replay of exact same overlay metadata returns AlreadyPaidInherited.
        let same_overlay = PaidKeyOverlayRecord {
            authority_instance_id: "auth-1".into(),
            idempotency_key: "idem-overlay-run2".into(),
            effect_id: "eff-pay-2".into(),
            op_id: "@std/notify@1.send@1".into(),
            args_digest: "sha256:args2".into(),
            result_digest: "sha256:res2".into(),
            cost_microusd: 500,
            recorded_at_ms: 2_100,
        };
        assert!(matches!(
            cow.record_overlay("run-3", &same_overlay).unwrap(),
            PaidKeyWrite::AlreadyPaidInherited(_)
        ));

        // Double-spend attempt with different args/effect fails closed!
        let double_spend = PaidKeyOverlayRecord {
            authority_instance_id: "auth-1".into(),
            idempotency_key: paid_key.clone(),
            effect_id: "eff-pay-duplicate".into(),
            op_id: "@std/exec@1.run@1".into(),
            args_digest: "sha256:different-args".into(),
            result_digest: "sha256:different-res".into(),
            cost_microusd: 100,
            recorded_at_ms: 2_200,
        };
        assert!(matches!(
            cow.record_overlay("run-3", &double_spend),
            Err(StoreError::PaidKeyDoubleSpend)
        ));
    }

    // Store::reserve_effect on run-3 ALSO blocks double-spending an inherited paid key!
    let dup_eff = effect_req("run-3", "fk1:publish", "eff-run3-dup", "idem-overlay-run2");
    assert!(matches!(
        store.reserve_effect(&dup_eff),
        Err(StoreError::PaidKeyDoubleSpend)
    ));
}

#[test]
fn public_cutover_paths_refuse_completed_effects_without_prefix_replay() {
    let valid = fetch_checkpoint("replayed");
    let different = fetch_checkpoint("different");
    let mut old: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    old["schema"] = json!("afl/structural-checkpoint@5");
    let old = serde_json::to_vec(&old).unwrap();
    let null_outbox = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":"replayed"},"deferred_writes":null}"#;
    let replayed = br#""replayed""#.as_slice();
    for (case, checkpoint, durable_result, execute) in [
        ("outside-prefix", Some(valid.as_slice()), replayed),
        ("missing", None, replayed),
        ("malformed", Some(b"not JSON"), replayed),
        ("different-result", Some(&different), replayed),
        ("old-identity", Some(&old), replayed),
        ("null-outbox", Some(null_outbox), replayed),
        ("positional", Some(POSITIONAL_CHECKPOINT), replayed),
        ("ill-typed-durable-result", Some(&valid), b"true"),
        ("malformed-durable-result", Some(&valid), b"not JSON"),
        ("unbound-effect", Some(&valid), replayed),
        ("wrong-arguments", Some(&valid), replayed),
        ("wrong-authority", Some(&valid), replayed),
        ("structural-wrong-arguments", Some(&valid), replayed),
    ]
    .into_iter()
    .flat_map(|(case, checkpoint, result)| {
        [false, true].map(|execute| (case, checkpoint, result, execute))
    }) {
        let (dir, mut store) = make_store();
        let old_ir = sample_ir("replay_wf", "build", "notify");
        let new_ir = sample_ir("replay_wf", "build", "replacement");
        let structural = case == "structural-wrong-arguments";
        let fixture = AdmittedFixture::new(&old_ir.workflow_id);
        let pin = |ir: &Ir| {
            if structural {
                header(ir)
            } else {
                fixture.pin(ir)
            }
        };
        let old_header = pin(&old_ir);
        let old_pin = old_header.pin_digest.as_str();
        let new_header = pin(&new_ir);
        let new_pin = new_header.pin_digest.as_str();
        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: old_pin.into(),
            new_pin_digest: new_pin.into(),
            from_step: "publish".into(),
            fence_owner_id: "owner".into(),
        };
        let source = fixture.run(&old_ir, &old_header, "source");
        if structural {
            store.record_run("source", &old_header).unwrap();
        } else {
            fixture.admit(&mut store, &source);
        }
        let cmd = if matches!(case, "wrong-arguments" | "structural-wrong-arguments") {
            "different argument"
        } else {
            "build"
        };
        let mut effect = fetch_effect("source", &old_header, &old_ir, cmd);
        if case == "wrong-authority" {
            effect.key.authority_instance_id = "other-authority".into();
        }
        if case == "outside-prefix" {
            effect.frame = FrameKey::new("fk1:publish").unwrap();
        }
        if case == "unbound-effect" {
            effect.key.effect_id = "unbound".into();
        }
        assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
        let completed = EffectState::Completed(durable_result.to_vec());
        store.record_reconciliation(&effect, &completed).unwrap();
        if let Some(bytes) = checkpoint {
            store
                .record_checkpoint("source", &effect.frame, bytes)
                .unwrap();
        }
        if case == "wrong-authority" {
            // A recorded teardown failure must not hide the effect or drop the fence.
            let frame = FrameKey::new(afl_engine::reducer::TEARDOWN_FAILURE_FRAME).unwrap();
            store.record_checkpoint("source", &frame, b"{}").unwrap();
        }
        drop(store);
        let mut store = Store::open(dir.path().join("afl-store.sqlite")).unwrap();
        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: old_pin,
            new_pin_digest: new_pin,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: (!structural).then(|| fixture.source(&source)),
            new_ir: &new_ir,
            new_pin_bytes: &new_header.bytes,
            from_step: "publish",
            active_fence: None,
        };
        let target = if structural {
            TargetRunAdmission::structural("target", new_header.clone())
        } else {
            fixture.target(&fixture.run(&new_ir, &new_header, "target"))
        };
        let (result, state) = if execute {
            (
                execute_cutover(&mut store, &request, &input, target, 100),
                CutoverState::AbortedUnfenced,
            )
        } else {
            let pending = begin_cutover(&mut store, &request, &input, &target, 100).unwrap();
            let active =
                enter_reconciling(&mut store, "migration", "owner", pending.fence_epoch, 101)
                    .unwrap();
            (
                commit_cutover(
                    &mut store,
                    "migration",
                    "owner",
                    active.fence_epoch,
                    &input,
                    target,
                    102,
                ),
                CutoverState::Reconciling,
            )
        };
        let error = result.expect_err(case);
        match case {
            "outside-prefix" => {
                assert!(matches!(error, MigrationError::InvalidCheckpointLineage(_)))
            }
            "missing" => assert!(matches!(error, MigrationError::MissingEffectCheckpoint(_))),
            "wrong-arguments" | "wrong-authority" | "structural-wrong-arguments" => {
                let reason = if structural {
                    "missing attested source execution"
                } else {
                    "completed effect consumer binding"
                };
                assert!(
                    matches!(&error, MigrationError::InvalidEffectReplay(detail) if detail.contains(reason)),
                    "{case}: {error}"
                );
            }
            _ => {
                assert!(
                    matches!(error, MigrationError::InvalidEffectReplay(_)),
                    "{case}: {error}"
                );
            }
        }
        let state = if matches!(error, MigrationError::InvalidEffectReplay(_)) {
            CutoverState::Reconciling
        } else {
            state
        };
        assert_eq!(store.migration("migration").unwrap().unwrap().state, state);
        assert!(store.run("target").unwrap().is_none());
        assert!(store.list_checkpoints("target").unwrap().is_empty());
        assert!(store.paid_key_lineage("target").unwrap().is_empty());
        assert!(store.list_run_effects("target").unwrap().is_empty());
        assert_eq!(store.list_run_effects("source").unwrap().len(), 1);
        assert_eq!(
            store.effect(&effect.key).unwrap(),
            Some((effect, completed))
        );
    }
}

#[test]
fn cutover_validates_non_call_prefix_checkpoints_before_publishing() {
    let mut ir = sample_ir("structural_wf", "build", "notify");
    ir.opcodes[0].op = "let".into();
    ir.opcodes[0].operands = json!({"expression": {"literal": "replayed"}});
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
    let pin = header(&ir);
    let request = CutoverRequest {
        migration_id: "migration".into(),
        source_run_id: "source".into(),
        target_run_id: "target".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let frame = FrameKey::new("fk1:fetch").unwrap();
    let valid = fetch_checkpoint("replayed");
    let mut old: Value = serde_json::from_slice(&valid).unwrap();
    old["schema"] = json!("afl/structural-checkpoint@5");
    let old = serde_json::to_vec(&old).unwrap();
    for (case, bytes) in [
        ("current", valid.as_slice()),
        ("old", old.as_slice()),
        ("positional", POSITIONAL_CHECKPOINT),
        ("malformed", b"not JSON"),
        (
            "missing control",
            br#"{"schema":"afl/structural-checkpoint@7"}"#,
        ),
    ] {
        let (_dir, mut store) = make_store();
        store.record_run("source", &pin).unwrap();
        store.record_checkpoint("source", &frame, bytes).unwrap();
        let result = execute_cutover(
            &mut store,
            &request,
            &input,
            TargetRunAdmission::structural("target", pin.clone()),
            100,
        );
        if case == "current" {
            assert_eq!(result.unwrap().copied_checkpoints, 1);
            assert_eq!(
                store.checkpoint("target", &frame).unwrap().as_deref(),
                Some(bytes)
            );
        } else {
            assert!(
                matches!(result, Err(MigrationError::InvalidEffectReplay(ref detail))
                if detail.starts_with("fk1:fetch:")),
                "{case}: {result:?}"
            );
            assert!(store.run("target").unwrap().is_none());
            assert!(store.list_checkpoints("target").unwrap().is_empty());
            assert!(store.paid_key_lineage("target").unwrap().is_empty());
        }
    }
}

#[test]
fn public_cutover_paths_reject_divergent_prefix_and_keep_unresolved_effect_fenced() {
    for execute in [false, true] {
        let (dir, mut store) = make_store();
        let old_ir = sample_ir("replay_wf", "build", "notify");
        let new_ir = sample_ir("replay_wf", "changed", "notify");
        let old_header = header(&old_ir);
        let old_pin = old_header.pin_digest.as_str();
        let new_header = header(&new_ir);
        let new_pin = new_header.pin_digest.as_str();
        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: old_pin.into(),
            new_pin_digest: new_pin.into(),
            from_step: "publish".into(),
            fence_owner_id: "owner".into(),
        };
        store.record_run("source", &old_header).unwrap();
        let effect = effect_req("source", "fk1:fetch", "completed", "completed");
        assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
        store
            .record_reconciliation(&effect, &EffectState::Completed(b"true".to_vec()))
            .unwrap();
        store
            .record_checkpoint("source", &effect.frame, b"true")
            .unwrap();
        let unresolved = effect_req("source", "fk1:publish", "unresolved", "unresolved");
        assert_eq!(
            store.reserve_effect(&unresolved).unwrap(),
            Reservation::Send
        );
        drop(store);
        let mut store = Store::open(dir.path().join("afl-store.sqlite")).unwrap();
        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: old_pin,
            new_pin_digest: new_pin,
            old_ir: &old_ir,
            old_pin_bytes: &old_header.bytes,
            source_execution: None,
            new_ir: &new_ir,
            new_pin_bytes: &new_header.bytes,
            from_step: "publish",
            active_fence: None,
        };
        let target = TargetRunAdmission::structural("target", new_header.clone());
        let result = if execute {
            execute_cutover(&mut store, &request, &input, target, 100)
        } else {
            let pending = begin_cutover(&mut store, &request, &input, &target, 100).unwrap();
            let active =
                enter_reconciling(&mut store, "migration", "owner", pending.fence_epoch, 101)
                    .unwrap();
            commit_cutover(
                &mut store,
                "migration",
                "owner",
                active.fence_epoch,
                &input,
                target,
                102,
            )
        };
        assert!(
            matches!(result, Err(MigrationError::PrefixDivergence { ref step, .. }) if step == "fetch")
        );
        assert!(store.run("target").unwrap().is_none());
        assert!(matches!(
            store.run_fence_status("source").unwrap(),
            RunFenceStatus::CutoverActive {
                state: CutoverState::Reconciling,
                ..
            }
        ));
        assert_eq!(
            store.effect(&unresolved.key).unwrap(),
            Some((unresolved, EffectState::Reserved))
        );
    }
}

#[test]
fn cutover_rejects_changed_existing_input_default() {
    let (_dir, mut store) = make_store();
    let mut old_ir = sample_ir("default_wf", "build", "notify");
    old_ir.inputs.push(json!({
        "name": "mode",
        "type": { "kind": "scalar", "value": "Text" },
        "range": null,
        "within": null,
        "default": { "literal": "fast" }
    }));
    old_ir.ir_digest.clear();
    old_ir.ir_digest = digest(&serde_json::to_vec(&old_ir).unwrap());
    let mut new_ir = sample_ir("default_wf", "build", "notify");
    new_ir.inputs.push(json!({
        "name": "mode",
        "type": { "kind": "scalar", "value": "Text" },
        "range": null,
        "within": null,
        "default": { "literal": "slow" }
    }));
    new_ir.ir_digest.clear();
    new_ir.ir_digest = digest(&serde_json::to_vec(&new_ir).unwrap());

    let old_header = header(&old_ir);
    let new_header = header(&new_ir);
    store.record_run("source", &old_header).unwrap();

    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &old_header.pin_digest,
        new_pin_digest: &new_header.pin_digest,
        old_ir: &old_ir,
        old_pin_bytes: &old_header.bytes,
        source_execution: None,
        new_ir: &new_ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let err = verify_migration(&store, &input).expect_err("changed input default must fail");
    assert!(
        matches!(err, MigrationError::PinIncompatible(ref msg) if msg.contains("default")),
        "unexpected error: {err:?}"
    );
}

#[test]
fn cutover_rejects_omitted_input_default_when_referenced_policy_changes() {
    let (_dir, mut store) = make_store();
    let mut ir = sample_ir("policy_default_wf", "build", "notify");
    ir.inputs.push(json!({
        "name": "mode",
        "type": { "kind": "scalar", "value": "Text" },
        "range": null,
        "within": null,
        "default": { "expression": { "ref": "policy.default_mode" } }
    }));
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());

    let make_header = |default_mode: &str| {
        let bytes = format!(
            r#"{{"schema":"afl/structural-run@1","ir_digest":"{}","closure_digest":"{}","inputs":{{"repo":"local/example"}},"policy":{{"default_mode":"{}"}}}}"#,
            ir.ir_digest,
            digest(b"fixture closure"),
            default_mode
        )
        .into_bytes();
        RunHeader {
            pin_digest: digest(&bytes),
            bytes,
        }
    };
    let old_header = make_header("fast");
    let new_header = make_header("slow");
    store.record_run("source", &old_header).unwrap();

    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &old_header.pin_digest,
        new_pin_digest: &new_header.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &old_header.bytes,
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let err = verify_migration(&store, &input)
        .expect_err("omitted input whose policy-backed default changed must fail");
    assert!(
        matches!(err, MigrationError::PinIncompatible(_)),
        "unexpected error: {err:?}"
    );
}

#[test]
fn cutover_preserves_prefix_grant_and_send_limit_across_migration() {
    let (_dir, mut store) = make_store();
    let mut ir = sample_ir("grant_wf", "build", "notify");
    ir.opcodes[0].op = "let".into();
    ir.opcodes[0].operands = json!({"expression": {"literal": "granted"}});
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
    let pin = header(&ir);
    store.record_run("source", &pin).unwrap();

    let grant_frame = FrameKey::new("fk1:fetch").unwrap();
    let call_frame = FrameKey::new("fk1:publish").unwrap();
    store
        .record_checkpoint("source", &grant_frame, &fetch_checkpoint("granted"))
        .unwrap();
    let grant = GrantRecord {
        run_id: "source".into(),
        frame: grant_frame.clone(),
        grant_name: "notify_grant".into(),
        authority_json: br#"{"group":"maintainers"}"#.to_vec(),
        scope_jcs: br#"{"repo":"local/example"}"#.to_vec(),
        targets_json: br#"["@std/exec@1.run@1"]"#.to_vec(),
        max_sends: 2,
        expires_at_ms: 10_000,
    };
    store.record_grant(&grant).unwrap();

    // Consume 1 of 2 sends before cutover on source.
    let pre_key = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-pre".into(),
    };
    let pre_charge = store
        .charge_grant(&GrantChargeRequest {
            key: &pre_key,
            run_id: "source",
            grant_frame: &grant_frame,
            call_frame: &call_frame,
            op_id: FETCH,
            now_ms: 500,
        })
        .unwrap();
    assert_eq!(
        pre_charge,
        GrantChargeOutcome::Charged {
            used: 1,
            max_sends: 2
        }
    );

    let request = CutoverRequest {
        migration_id: "mig-grant".into(),
        source_run_id: "source".into(),
        target_run_id: "target".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    execute_cutover(
        &mut store,
        &request,
        &input,
        TargetRunAdmission::structural("target", pin.clone()),
        1_000,
    )
    .unwrap();

    // Target inherits the grant record and counts prior source sends against max_sends.
    let copied = store
        .grant("target", &grant_frame)
        .unwrap()
        .expect("copied grant");
    assert_eq!(copied.grant_name, "notify_grant");
    assert_eq!(copied.max_sends, 2);
    assert_eq!(copied.expires_at_ms, 10_000);
    assert_eq!(
        store.grant_usage("target", &grant_frame).unwrap(),
        Some((1, 2))
    );

    // 2nd send on target succeeds.
    let post_key_1 = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-post-1".into(),
    };
    let post_charge_1 = store
        .charge_grant(&GrantChargeRequest {
            key: &post_key_1,
            run_id: "target",
            grant_frame: &grant_frame,
            call_frame: &call_frame,
            op_id: FETCH,
            now_ms: 1_500,
        })
        .unwrap();
    assert_eq!(
        post_charge_1,
        GrantChargeOutcome::Charged {
            used: 2,
            max_sends: 2
        }
    );

    // 3rd send on target is rejected as exhausted (prior source send remains counted).
    let post_key_2 = EffectKey {
        authority_instance_id: "auth-1".into(),
        effect_id: "eff-post-2".into(),
    };
    let exhausted = store.charge_grant(&GrantChargeRequest {
        key: &post_key_2,
        run_id: "target",
        grant_frame: &grant_frame,
        call_frame: &call_frame,
        op_id: FETCH,
        now_ms: 1_600,
    });
    assert!(matches!(exhausted, Err(StoreError::GrantExhausted)));
}

#[test]
fn fenced_source_refuses_grant_and_obligation_mutations_and_cutover_copies_obligations() {
    let (_dir, mut store) = make_store();
    let raw = json!({
        "schema": "afl/ir@7",
        "afl_version": 1,
        "workflow_id": "obl_wf",
        "inputs": [
            {
                "name": "repo",
                "type": { "kind": "scalar", "value": "Text" },
                "range": null,
                "within": null,
                "default": null
            }
        ],
        "outputs": [],
        "opcodes": [
            {
                "path": "fetch",
                "op": "let",
                "operands": { "expression": { "literal": "ok" } }
            },
            {
                "path": "prefix_cleanup",
                "op": "cleanup",
                "operands": { "name": "cleanup", "on": "always" }
            },
            {
                "path": "prefix_done",
                "op": "cleanup",
                "operands": { "name": "done", "on": "always" }
            },
            {
                "path": "publish",
                "op": "call",
                "operands": {
                    "operation": "@std/notify@1.send@1",
                    "args": { "msg": "notify" }
                }
            },
            {
                "path": "suffix_cleanup",
                "op": "cleanup",
                "operands": { "name": "old_suffix", "on": "always" }
            }
        ],
        "edges": [
            { "from": "fetch", "to": "publish" }
        ],
        "ir_digest": "",
        "opt_mode": "none"
    });
    let mut ir: Ir = serde_json::from_value(raw).unwrap();
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
    let pin = header(&ir);
    store.record_run("source", &pin).unwrap();

    let obl_unsettled = FrameKey::new("fk1:prefix_cleanup").unwrap();
    let obl_settled = FrameKey::new("fk1:prefix_done").unwrap();
    let obl_suffix = FrameKey::new("fk1:suffix_cleanup").unwrap();
    store
        .register_obligation("source", "cleanup", &obl_unsettled, "always")
        .unwrap();
    store
        .register_obligation("source", "done", &obl_settled, "always")
        .unwrap();
    store
        .mark_obligation_settled("source", &obl_settled)
        .unwrap();
    store
        .register_obligation("source", "old_suffix", &obl_suffix, "always")
        .unwrap();
    store
        .mark_obligation_settled("source", &obl_suffix)
        .unwrap();

    let request = CutoverRequest {
        migration_id: "mig-obl".into(),
        source_run_id: "source".into(),
        target_run_id: "target".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let target = TargetRunAdmission::structural("target", pin.clone());
    let pending = begin_cutover(&mut store, &request, &input, &target, 1_000).unwrap();

    // Active cutover fence refuses grant and obligation mutations on source.
    let grant_frame = FrameKey::new("fk1:fetch").unwrap();
    let grant = GrantRecord {
        run_id: "source".into(),
        frame: grant_frame.clone(),
        grant_name: "late_grant".into(),
        authority_json: br#"{"group":"maintainers"}"#.to_vec(),
        scope_jcs: br#"{"repo":"local/example"}"#.to_vec(),
        targets_json: br#"["@std/exec@1.run@1"]"#.to_vec(),
        max_sends: 1,
        expires_at_ms: 10_000,
    };
    assert!(matches!(
        store.record_grant(&grant),
        Err(StoreError::RunFenced)
    ));
    assert!(matches!(
        store.register_obligation("source", "late", &grant_frame, "always"),
        Err(StoreError::RunFenced)
    ));
    assert!(matches!(
        store.mark_obligation_settled("source", &obl_unsettled),
        Err(StoreError::RunFenced)
    ));

    // Commit cutover and verify only prefix obligations transferred to target.
    let active =
        enter_reconciling(&mut store, "mig-obl", "owner", pending.fence_epoch, 1_001).unwrap();
    commit_cutover(
        &mut store,
        "mig-obl",
        "owner",
        active.fence_epoch,
        &input,
        target,
        1_002,
    )
    .unwrap();
    assert_eq!(
        store.obligation_settled("target", &obl_unsettled).unwrap(),
        Some(false)
    );
    assert_eq!(
        store.obligation_settled("target", &obl_settled).unwrap(),
        Some(true)
    );
    // Suffix obligation must not be copied so target can register a changed suffix obligation afresh.
    assert_eq!(
        store.obligation_settled("target", &obl_suffix).unwrap(),
        None
    );
    store
        .register_obligation("target", "new_suffix", &obl_suffix, "cancel")
        .unwrap();
    assert_eq!(
        store.obligation_settled("target", &obl_suffix).unwrap(),
        Some(false)
    );
    store
        .mark_obligation_settled("target", &obl_unsettled)
        .unwrap();
    assert_eq!(
        store.obligation_settled("target", &obl_unsettled).unwrap(),
        Some(true)
    );
}

#[test]
fn dynamic_cost_ceiling_cannot_be_widened_and_fails_closed_without_bindings() {
    let (_dir, mut store) = make_store();
    let make_budget_ir = |limits_operands: Value| -> Ir {
        let raw = json!({
            "schema": "afl/ir@7",
            "afl_version": 1,
            "workflow_id": "budget_wf",
            "inputs": [
                {
                    "name": "budget",
                    "type": { "kind": "scalar", "value": "Int" },
                    "range": [1, 10],
                    "within": null,
                    "default": null
                }
            ],
            "outputs": [],
            "opcodes": [
                {
                    "path": "fetch",
                    "op": "let",
                    "operands": { "expression": { "literal": "ok" } }
                },
                {
                    "path": "publish",
                    "op": "call",
                    "operands": {
                        "operation": "@std/notify@1.send@1",
                        "args": { "msg": "done" }
                    }
                },
                {
                    "path": "$limits",
                    "op": "limits",
                    "operands": limits_operands
                }
            ],
            "edges": [
                { "from": "fetch", "to": "publish" }
            ],
            "ir_digest": "",
            "opt_mode": "none"
        });
        let mut ir: Ir = serde_json::from_value(raw).unwrap();
        ir.ir_digest.clear();
        ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
        ir
    };

    let old_ir = make_budget_ir(json!({
        "max_cost_usd": 10,
        "max_cost_usd_expr": { "ref": "in.budget" }
    }));
    let wider_new_ir = make_budget_ir(json!({ "max_cost_usd": 10 }));
    let equal_new_ir = make_budget_ir(json!({ "max_cost_usd": 1 }));

    let structural_pin = |ir: &Ir, budget: i64| -> RunHeader {
        let bytes = serde_json::to_vec(&json!({
            "schema": "afl/structural-run@1",
            "ir_digest": ir.ir_digest,
            "closure_digest": digest(b"closure"),
            "inputs": { "budget": budget },
            "policy": {}
        }))
        .unwrap();
        RunHeader {
            pin_digest: digest(&bytes),
            bytes,
        }
    };

    let old_pin = structural_pin(&old_ir, 1);
    let wider_pin = structural_pin(&wider_new_ir, 1);
    let equal_pin = structural_pin(&equal_new_ir, 1);
    store.record_run("source", &old_pin).unwrap();

    // Target literal 10 widens the effective source ceiling of 1 -> rejected.
    let err = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "source",
            old_pin_digest: &old_pin.pin_digest,
            new_pin_digest: &wider_pin.pin_digest,
            old_ir: &old_ir,
            old_pin_bytes: &old_pin.bytes,
            source_execution: None,
            new_ir: &wider_new_ir,
            new_pin_bytes: &wider_pin.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, MigrationError::PinIncompatible(_)),
        "expected PinIncompatible for widened dynamic cost ceiling, got {err:?}"
    );

    // Target literal 1 matches effective source ceiling of 1 -> accepted.
    verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "source",
            old_pin_digest: &old_pin.pin_digest,
            new_pin_digest: &equal_pin.pin_digest,
            old_ir: &old_ir,
            old_pin_bytes: &old_pin.bytes,
            source_execution: None,
            new_ir: &equal_new_ir,
            new_pin_bytes: &equal_pin.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap();

    // Dynamic cost ceiling with no authenticated bindings fails closed.
    let unauthenticated_old = header(&old_ir);
    let unauthenticated_new = header(&equal_new_ir);
    store
        .record_run("source_unauth", &unauthenticated_old)
        .unwrap();
    let err = verify_migration(
        &store,
        &VerificationInput {
            source_run_id: "source_unauth",
            old_pin_digest: &unauthenticated_old.pin_digest,
            new_pin_digest: &unauthenticated_new.pin_digest,
            old_ir: &old_ir,
            old_pin_bytes: &unauthenticated_old.bytes,
            source_execution: None,
            new_ir: &equal_new_ir,
            new_pin_bytes: &unauthenticated_new.bytes,
            from_step: "publish",
            active_fence: None,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, MigrationError::PinIncompatible(_)),
        "expected fail-closed PinIncompatible without bindings, got {err:?}"
    );
}

#[test]
fn second_migration_accepts_inherited_verification_checkpoint() {
    let (_dir, mut store) = make_store();
    let raw = json!({
        "schema": "afl/ir@7",
        "afl_version": 1,
        "workflow_id": "verify_chain_wf",
        "inputs": [
            {
                "name": "repo",
                "type": { "kind": "scalar", "value": "Text" },
                "range": null,
                "within": null,
                "default": null
            }
        ],
        "outputs": [],
        "opcodes": [
            {
                "path": "eval_gate",
                "op": "call",
                "operands": {
                    "operation": "@af/review@1.verify_goal@1",
                    "args": {},
                    "timing": { "timeout_ms": 100 },
                    "result_type": {
                        "kind": "record",
                        "value": {
                            "accepted": { "kind": "scalar", "value": "Bool" },
                            "reason": { "kind": "scalar", "value": "Text" }
                        }
                    }
                }
            },
            {
                "path": "publish",
                "op": "call",
                "operands": {
                    "operation": "@std/notify@1.send@1",
                    "args": { "msg": "done" }
                }
            }
        ],
        "edges": [
            { "from": "eval_gate", "to": "publish" }
        ],
        "ir_digest": "",
        "opt_mode": "none"
    });
    let mut ir: Ir = serde_json::from_value(raw).unwrap();
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());

    let mut fixture = AdmittedFixture::new(&ir.workflow_id);
    // Allow `@af/review@1.verify_goal@1` in the fixture's trust and operation pins.
    let key = SigningKey::from_bytes(&[7u8; 32]);
    let pubkey = format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    );
    let quorum = || KeyQuorum {
        threshold: 1,
        keys: [("fixture".into(), pubkey.clone())].into(),
    };
    let anchor = TrustAnchor {
        minimum_serial: 1,
        roots: quorum(),
        policy_admins: quorum(),
    };
    let body = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"
[principals."{ACTOR}"]
pubkey = "{pubkey}"
[owners]
owners = ["{ACTOR}"]
[workflows.verify_chain_wf]
repositories = ["{REPO}"]
allowed_ops = ["@af/review@1.verify_goal@1"]
allow_self_approval = false
quorum_group = "owners"
minimum_quorum = 1
required_groups = []
protected_paths = []
[packages."@af/review@1"]
allowed_ops = ["verify_goal"]
allowed_effect_classes = ["read_only"]
"#
    );
    let signature = URL_SAFE_NO_PAD.encode(
        key.sign(&VerifiedTrust::signing_bytes(&body).unwrap())
            .to_bytes(),
    );
    let document = format!(
        r#"{body}
[[root_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
[[policy_admin_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
"#
    );
    fixture.trust = VerifiedTrust::verify(&document, &anchor, 0).unwrap();
    fixture.execution.operations.insert(
        "@af/review@1.verify_goal@1".into(),
        OperationPin {
            adapter_digest: digest(b"fixture adapter"),
            authority_instance_id: "auth-1".into(),
            kind: DispatchKind::Local,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        },
    );

    let pin = fixture.pin(&ir);
    let run1 = fixture.run(&ir, &pin, "run-1");
    fixture.admit(&mut store, &run1);

    let eval_frame = FrameKey::new("fk1:eval_gate").unwrap();
    let result_value = json!({ "accepted": false, "reason": "needs work" });
    let checkpoint_bytes = serde_json::to_vec(&json!({
        "schema": "afl/structural-checkpoint@7",
        "control": { "transition": "bind", "value": result_value }
    }))
    .unwrap();
    let eff_id = digest(
        &af_contracts::canonical_json::canonicalize(&json!([
            "afl/effect@1",
            pin.pin_digest,
            "run-1",
            "fk1:eval_gate",
            "@af/review@1.verify_goal@1"
        ]))
        .unwrap(),
    );
    let mut req = effect_req("run-1", "fk1:eval_gate", &eff_id, &eff_id);
    req.consumer.op_id = "@af/review@1.verify_goal@1".into();
    req.consumer.args_jcs = af_contracts::canonical_json::canonicalize(&json!({
        "business_args": {},
        "consumer_frame": "fk1:eval_gate",
        "git": null,
        "repository": REPO,
        "workflow": ir.workflow_id
    }))
    .unwrap();
    assert_eq!(store.reserve_effect(&req).unwrap(), Reservation::Send);
    store
        .record_reconciliation(
            &req,
            &EffectState::Completed(serde_json::to_vec(&result_value).unwrap()),
        )
        .unwrap();
    store
        .record_checkpoint("run-1", &eval_frame, &checkpoint_bytes)
        .unwrap();

    // First cutover: run-1 -> run-2 copies the verification checkpoint without a local effect row.
    let run2 = fixture.run(&ir, &pin, "run-2");
    let req1 = CutoverRequest {
        migration_id: "mig-1".into(),
        source_run_id: "run-1".into(),
        target_run_id: "run-2".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let input1 = VerificationInput {
        source_run_id: "run-1",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: Some(fixture.source(&run1)),
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    execute_cutover(&mut store, &req1, &input1, fixture.target(&run2), 1_000).unwrap();

    // Second cutover: run-2 -> run-3 must accept the inherited verification checkpoint.
    let run3 = fixture.run(&ir, &pin, "run-3");
    let req2 = CutoverRequest {
        migration_id: "mig-2".into(),
        source_run_id: "run-2".into(),
        target_run_id: "run-3".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let input2 = VerificationInput {
        source_run_id: "run-2",
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: Some(fixture.source(&run2)),
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: "publish",
        active_fence: None,
    };
    execute_cutover(&mut store, &req2, &input2, fixture.target(&run3), 2_000).unwrap();
    assert_eq!(
        store.checkpoint("run-3", &eval_frame).unwrap().as_deref(),
        Some(checkpoint_bytes.as_slice())
    );
}

#[test]
fn cutover_reconciles_a_launched_union_argument() {
    use afl_engine::reducer::{
        Result,
        execution::{Adapter, Call, ClockSample, Host, Observation},
        reconcile_cutover_effects,
    };
    use std::sync::atomic::AtomicBool;

    struct UnionHost<'a> {
        fixture: &'a AdmittedFixture,
        cancelled: AtomicBool,
    }
    impl Host for UnionHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.fixture.trust
        }
        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: self.fixture.execution.origin.clone(),
                observed_utc_ms: 0,
            })
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancelled
        }
        fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            Ok((self, &self.fixture.execution.operations[call.operation]))
        }
        fn authorize(&self, _: &RunContext, _: &Call<'_>) -> Result<()> {
            Ok(())
        }
    }
    impl Adapter for UnionHost<'_> {
        fn dispatch(&self, _: &Call<'_>, _: &EffectRequest) -> Result<Value> {
            panic!("cutover redispatched the call");
        }
        fn reconcile(&self, call: &Call<'_>, _: &EffectRequest) -> Result<Observation> {
            assert_eq!(call.arguments["cmd"]["type"]["value"], "Int");
            assert_eq!(call.arguments["cmd"]["value"], 7);
            Ok(Observation::Completed(json!("done")))
        }
    }

    let (dir, mut store) = make_store();
    let mut ir = afl_ir::compile(
        "union_replay.afl",
        r#"afl 1
workflow union_replay {
  inputs { repo: Text }
  limits { max_wall: 2m, max_active_wall: 2m }
  let saved: Int | Text = 7
  let fetch = saved
  let publish = true
  outputs { result: fetch, ready: publish }
}
"#,
    )
    .unwrap()
    .ir;
    let opcode = ir.opcodes.iter_mut().find(|op| op.path == "fetch").unwrap();
    opcode.op = "call".into();
    opcode.operands = json!({
        "operation": FETCH,
        "args": {"cmd": {"expression": {"ref": "saved"}, "ty": {
            "kind": "union", "value": [
                {"kind": "scalar", "value": "Int"}, {"kind": "scalar", "value": "Text"}
            ]
        }}},
        "timing": {"timeout_ms": 100},
        "result_type": {"kind": "scalar", "value": "Text"}
    });
    ir.ir_digest.clear();
    ir.ir_digest = digest(&serde_json::to_vec(&ir).unwrap());
    let fixture = AdmittedFixture::new(&ir.workflow_id);
    let pin = fixture.pin(&ir);
    let run = fixture.run(&ir, &pin, "source");
    fixture.admit(&mut store, &run);
    let mut effect = fetch_effect(&run.run_id, &pin, &ir, "unused");
    let mut binding: Value = serde_json::from_slice(&effect.consumer.args_jcs).unwrap();
    binding["business_args"]["cmd"] = json!({"$i64": "7"});
    effect.consumer.args_jcs = af_contracts::canonical_json::canonicalize(&binding).unwrap();
    assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
    // The process stopped after it launched the call and before it recorded a result.
    rusqlite::Connection::open(dir.path().join("afl-store.sqlite"))
        .unwrap()
        .execute(
            "INSERT INTO operation_attempts
                 (authority_id, effect_id, run_id, cost_microusd, tokens,
                  reserved_cost_microusd, reserved_tokens, launched, usage_reported)
             VALUES (?1, ?2, ?3, 0, 0, 0, 0, 1, 0)",
            (
                &effect.key.authority_instance_id,
                &effect.key.effect_id,
                &effect.run_id,
            ),
        )
        .unwrap();

    let request = CutoverRequest {
        migration_id: "migration".into(),
        source_run_id: run.run_id.clone(),
        target_run_id: "target".into(),
        old_pin_digest: pin.pin_digest.clone(),
        new_pin_digest: pin.pin_digest.clone(),
        from_step: "publish".into(),
        fence_owner_id: "owner".into(),
    };
    let source = fixture.source(&run);
    let input = VerificationInput {
        source_run_id: &run.run_id,
        old_pin_digest: &pin.pin_digest,
        new_pin_digest: &pin.pin_digest,
        old_ir: &ir,
        old_pin_bytes: &pin.bytes,
        source_execution: Some(source),
        new_ir: &ir,
        new_pin_bytes: &pin.bytes,
        from_step: &request.from_step,
        active_fence: None,
    };
    let target = fixture.run(&ir, &pin, "target");
    let pending = begin_cutover(&mut store, &request, &input, &fixture.target(&target), 0).unwrap();
    let active =
        enter_reconciling(&mut store, "migration", "owner", pending.fence_epoch, 0).unwrap();
    let host = UnionHost {
        fixture: &fixture,
        cancelled: AtomicBool::new(false),
    };
    reconcile_cutover_effects(&ir, &mut store, &active, &source, &pin.bytes, &host).unwrap();
    assert_eq!(
        store.effect(&effect.key).unwrap().unwrap().1,
        EffectState::Completed(br#""done""#.to_vec())
    );
}
