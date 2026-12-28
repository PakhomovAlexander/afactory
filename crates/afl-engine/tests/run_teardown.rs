use std::{fs, path::Path};

use afl_engine::{
    approval::{self, Error as ApprovalError},
    migration::{
        CutoverRequest, MigrationError, TargetRunAdmission, VerificationInput, execute_cutover,
        verify_migration,
    },
    reducer::{self, Error, Outcome, Program},
    storage::{DecisionStatus, FrameKey, Store},
};
use afl_ir::package::{self, LockMode};
use serde_json::{Value, json};

fn compile(dir: &Path, source: &str) -> Program {
    try_compile(dir, source).unwrap()
}

fn try_compile(dir: &Path, source: &str) -> reducer::Result<Program> {
    let path = dir.join("workflow.afl");
    fs::write(&path, source).unwrap();
    let generated = package::load(&path, LockMode::Generate).unwrap();
    fs::write(dir.join("afl.lock"), generated.lock_bytes()).unwrap();
    let loaded = package::load(&path, LockMode::Pinned(generated.closure_digest())).unwrap();
    Program::compile(&loaded, "workflow.afl")
}

#[test]
fn verified_refusal_allows_teardown_only_after_fresh_dispatch() {
    let frame = FrameKey::new("fk1:patch").unwrap();
    let refusal = || Error::NotDispatched(Box::new(Error::Invalid("patch digest mismatch")));
    let error = refusal().into_dispatch_error(&frame, true);
    assert!(!error.stops_teardown());
    assert!(matches!(error, Error::Invalid("patch digest mismatch")));

    let error = refusal().into_dispatch_error(&frame, false);
    assert!(error.stops_teardown());
    assert!(matches!(error, Error::UncertainDispatch { .. }));
}

#[test]
fn unclassified_dispatch_refusals_stop_teardown() {
    for source in [
        Error::Invalid("patch digest mismatch"),
        Error::HostUnavailable("stored patch".into()),
    ] {
        assert!(Error::NotDispatched(Box::new(source)).stops_teardown());
    }
}

#[test]
fn nested_dispatch_refusals_are_uncertain() {
    let frame = FrameKey::new("fk1:patch").unwrap();
    let refusal = Error::NotDispatched(Box::new(Error::HostUnavailable("stored patch".into())));
    let error = Error::NotDispatched(Box::new(refusal)).into_dispatch_error(&frame, true);
    assert!(error.stops_teardown());
    assert!(matches!(error, Error::UncertainDispatch { .. }));
}

#[test]
fn dispatch_refusal_with_unavailable_host_is_uncertain() {
    let frame = FrameKey::new("fk1:patch").unwrap();
    let error = Error::NotDispatched(Box::new(Error::HostUnavailable("stored patch".into())))
        .into_dispatch_error(&frame, true);
    assert!(error.stops_teardown());
    assert!(matches!(error, Error::UncertainDispatch { .. }));
}

#[test]
fn ordinary_dispatch_error_is_uncertain() {
    let frame = FrameKey::new("fk1:patch").unwrap();
    let error = Error::Invalid("adapter failure").into_dispatch_error(&frame, true);
    assert!(error.stops_teardown());
    assert!(matches!(
        error,
        Error::UncertainDispatch { frame, source }
            if frame == "fk1:patch" && matches!(*source, Error::Invalid("adapter failure"))
    ));
}

#[test]
fn compile_refuses_a_cleanup_an_unused_obligation_would_skip() {
    let dir = tempfile::tempdir().unwrap();
    let result = try_compile(
        dir.path(),
        r#"afl 1
workflow teardown {
  limits { max_wall: 5m, max_active_wall: 5m }
  obligation finish(on: error) {
    cleanup(on: always) {
      let witness = true
    }
  }
  outputs { done: true }
}
"#,
    );
    assert!(matches!(result, Err(Error::Compile(message)) if message.contains("E0301")));
}

#[test]
fn a_cleanup_in_an_expression_does_not_parse() {
    let source = r#"afl 1
workflow teardown {
  inputs { first: Bool }
  limits { max_wall: 5m, max_active_wall: 5m }
  let picked = branch in.first {
    true => { emit "cleanup" }
    else => { emit "fallback" }
  }
  outputs { picked: picked }
}
"#;
    assert!(afl_ir::compile("workflow.afl", source).is_ok());
    let with_cleanup = source.replace(
        r#"emit "cleanup""#,
        "cleanup(on: always) { let witness = true }\n      emit \"cleanup\"",
    );
    let error = format!(
        "{:?}",
        afl_ir::compile("workflow.afl", &with_cleanup).unwrap_err()
    );
    assert!(error.contains("in a pure block"), "{error}");
}

#[test]
fn only_a_pending_decision_reaches_terminal_expiry() {
    let pending = DecisionStatus::Pending;
    assert!(approval::check_pending_expiry(&pending, 20, 30, 29).is_ok());
    assert!(matches!(
        approval::check_pending_expiry(&pending, 20, 30, 19),
        Err(ApprovalError::Expired)
    ));
    assert!(matches!(
        approval::check_pending_expiry(&pending, 20, 30, 30),
        Err(ApprovalError::PendingExpired)
    ));
    assert!(approval::check_pending_expiry(&DecisionStatus::Denied, 20, 30, 30).is_ok());
    assert!(approval::check_pending_expiry(&DecisionStatus::Revoked, 20, 30, 30).is_ok());
}

const SOURCE: &str = r#"afl 1
workflow teardown {
  inputs {
    proceed: Bool
    test_trap: Bool
    value: Int
  }
  let registered = true
  step unused = branch in.test_trap {
    true => {
      obligation finish(on: always) {
        let finished = true
      }
      obligation trap(on: always) {
        let overflow = in.value + 1
      }
      emit 0
    }
    else => { emit 0 }
  }
  require in.proceed else cancel("requested cancellation")
  outputs { result: unused }
}
"#;

fn run_with_obligations(proceed: bool, bad_checkpoint: bool) -> reducer::Result<Outcome> {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), SOURCE);
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    let inputs = json!({"proceed": proceed, "test_trap": false, "value": i64::MAX});
    program.start(&mut store, "seed", &inputs, &empty).unwrap();
    let header = store.run("seed").unwrap().unwrap();
    store.record_run("test", &header).unwrap();

    let obligation_path = |name: &str| {
        program
            .ir()
            .opcodes
            .iter()
            .find(|op| op.op == "obligation" && op.operands["name"] == name)
            .unwrap()
            .path
            .as_str()
    };
    let trap_path = obligation_path("trap");
    let captured = json!({
        "values": {"in": inputs},
        "settled": [],
        "obligation_frames": {},
        "settled_obligations": [],
        "path": "",
        "epochs": [],
        "hook_trigger": null,
        "decision_hook": null,
        "bench_roots": {},
        "exit_bench_roots": {},
        "value_trust": {},
    });
    // Restore obligations from a completed frame, in registration order.
    let obligations = ["finish", "trap"].map(|name| {
        let path = obligation_path(name);
        let frame = FrameKey::new(format!("fk1:{path}")).unwrap();
        store
            .register_obligation("test", name, &frame, "always")
            .unwrap();
        json!({
            "name": name, "path": path, "frame": frame, "on_mode": "always", "captured": captured,
        })
    });
    let checkpoint = json!({
        "schema": "afl/structural-checkpoint@7",
        "control": {"transition": "bind", "value": true},
        "obligations": obligations,
    });
    store
        .record_checkpoint(
            "test",
            &FrameKey::new("fk1:registered").unwrap(),
            &serde_json::to_vec(&checkpoint).unwrap(),
        )
        .unwrap();
    if bad_checkpoint {
        let frame = FrameKey::new(format!("fk1:{trap_path}/overflow")).unwrap();
        store
            .record_checkpoint(
                "test",
                &frame,
                br#"{"schema":"afl/structural-checkpoint@5","control":{"transition":"next"}}"#,
            )
            .unwrap();
    }

    let result = program.resume(&mut store, "test");
    for (name, settled) in [("trap", false), ("finish", !bad_checkpoint)] {
        let frame = FrameKey::new(format!("fk1:{}", obligation_path(name))).unwrap();
        assert_eq!(
            store.obligation_settled("test", &frame).unwrap(),
            Some(settled),
        );
    }
    result
}

#[test]
fn a_trapping_obligation_does_not_skip_the_remaining_obligations() {
    assert!(matches!(
        run_with_obligations(true, false),
        Err(Error::ObligationUnsettled(name)) if name == "trap"
    ));
}

#[test]
fn a_trapping_obligation_preserves_cancellation() {
    assert_eq!(
        run_with_obligations(false, false).unwrap(),
        Outcome::Cancelled("requested cancellation".into())
    );
}

#[test]
fn a_resumable_obligation_error_stops_teardown() {
    for proceed in [true, false] {
        assert!(matches!(
            run_with_obligations(proceed, true),
            Err(Error::Invalid("checkpoint schema"))
        ));
    }
}

fn binding_value(program: &Program, store: &Store, run_id: &str, name: &str) -> Option<Value> {
    let op = program
        .ir()
        .opcodes
        .iter()
        .find(|op| op.op == "let" && op.path.rsplit('/').next() == Some(name))
        .unwrap();
    let frame = FrameKey::new(format!("fk1:{}", op.path)).unwrap();
    store.checkpoint(run_id, &frame).unwrap().map(|bytes| {
        let checkpoint: Value = serde_json::from_slice(&bytes).unwrap();
        checkpoint["control"]["value"].clone()
    })
}

#[test]
fn pure_run_executes_a_top_level_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow pure_cleanup {
  limits { max_wall: 5m, max_active_wall: 5m }
  let initial = 41
  cleanup(on: always) {
    let witness = initial + 1
  }
  outputs { result: initial }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    assert_eq!(
        program.start(&mut store, "run", &empty, &empty).unwrap(),
        Outcome::Succeeded(json!({"result": 41}))
    );
    assert_eq!(
        binding_value(&program, &store, "run", "witness"),
        Some(json!(42))
    );
}

const BRANCH_CLEANUP_SOURCE: &str = r#"afl 1
workflow branch_cleanup {
  inputs { first: Bool }
  limits { max_wall: 5m, max_active_wall: 5m }
  step picked = branch in.first {
    true => {
      let first_local = 41
      cleanup(on: always) {
        let first_witness = first_local + 1
      }
      emit first_local
    }
    else => {
      let fallback_local = 6
      cleanup(on: always) {
        let fallback_witness = fallback_local + 1
      }
      emit fallback_local
    }
  }
  outputs { picked: picked }
}
"#;

#[test]
fn only_the_taken_branch_registers_its_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), BRANCH_CLEANUP_SOURCE);
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    for (run_id, first, picked, taken, untaken) in [
        ("first", true, 41, "first_witness", "fallback_witness"),
        ("fallback", false, 6, "fallback_witness", "first_witness"),
    ] {
        assert_eq!(
            program
                .start(&mut store, run_id, &json!({"first": first}), &json!({}))
                .unwrap(),
            Outcome::Succeeded(json!({"picked": picked}))
        );
        assert_eq!(
            binding_value(&program, &store, run_id, taken),
            Some(json!(picked + 1))
        );
        assert_eq!(binding_value(&program, &store, run_id, untaken), None);
    }
}

#[test]
fn a_second_store_handle_restores_the_completed_branch_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), BRANCH_CLEANUP_SOURCE);
    let path = dir.path().join("store.sqlite");
    let mut first = Store::create(&path).unwrap();
    program
        .start(&mut first, "seed", &json!({"first": true}), &json!({}))
        .unwrap();
    let header = first.run("seed").unwrap().unwrap();
    let frame = FrameKey::new("fk1:picked").unwrap();
    let branch = first.checkpoint("seed", &frame).unwrap().unwrap();
    let schema = serde_json::from_str(include_str!(
        "../../../schemas/afl-structural-checkpoint-v8.json"
    ))
    .unwrap();
    let record: Value = serde_json::from_slice(&branch).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&record), "{record}");

    // Leave the second run at the branch checkpoint, before terminal teardown.
    first.record_run("resumed", &header).unwrap();
    first.record_checkpoint("resumed", &frame, &branch).unwrap();
    drop(first);

    let mut second = Store::open(&path).unwrap();
    assert_eq!(
        program.resume(&mut second, "resumed").unwrap(),
        Outcome::Succeeded(json!({"picked": 41}))
    );
    assert_eq!(
        binding_value(&program, &second, "resumed", "first_witness"),
        Some(json!(42))
    );
    assert_eq!(
        binding_value(&program, &second, "resumed", "first_local"),
        None
    );
    assert_eq!(
        binding_value(&program, &second, "resumed", "fallback_witness"),
        None
    );
}

#[test]
fn nested_obligations_drain_after_cleanup_and_after_an_outer_trap() {
    let dir = tempfile::tempdir().unwrap();
    let source = BRANCH_CLEANUP_SOURCE
        .replace(
            "        let first_witness = first_local + 1",
            "        obligation from_cleanup(on: always) { let witness = first_local + 1 }",
        )
        .replace(
            "  outputs { picked: picked }",
            r#"  obligation outer(on: always) {
    obligation from_trap(on: always) { let witness = true }
    let trap = in.n + 1
  }
  outputs { picked: picked }"#,
        )
        .replace("inputs { first: Bool }", "inputs { first: Bool, n: Int }");
    let program = compile(dir.path(), &source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let check = |store: &Store, run_id: &str| {
        for name in ["from_cleanup", "from_trap"] {
            let op = program
                .ir()
                .opcodes
                .iter()
                .find(|op| op.op == "obligation" && op.operands["name"] == name)
                .unwrap();
            let frame = FrameKey::new(format!("fk1:{}", op.path)).unwrap();
            assert_eq!(
                store.obligation_settled(run_id, &frame).unwrap(),
                Some(true)
            );
        }
    };
    assert!(matches!(
        program.start(
            &mut store,
            "seed",
            &json!({"first": true, "n": i64::MAX}),
            &json!({}),
        ),
        Err(Error::ObligationUnsettled(name)) if name == "outer"
    ));
    check(&store, "seed");

    let header = store.run("seed").unwrap().unwrap();
    let frame = FrameKey::new("fk1:picked").unwrap();
    let bytes = store.checkpoint("seed", &frame).unwrap().unwrap();
    store.record_run("resumed", &header).unwrap();
    store.record_checkpoint("resumed", &frame, &bytes).unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert!(matches!(
        program.resume(&mut store, "resumed"),
        Err(Error::ObligationUnsettled(name)) if name == "outer"
    ));
    check(&store, "resumed");
}

#[test]
fn restart_checks_the_body_of_a_copied_cleanup_registration() {
    let changed = BRANCH_CLEANUP_SOURCE.replace("first_local + 1", "first_local + 2");
    let removed = BRANCH_CLEANUP_SOURCE.replace(
        "      cleanup(on: always) {\n        let first_witness = first_local + 1\n      }\n",
        "",
    );
    let with_obligation = BRANCH_CLEANUP_SOURCE.replace(
        "      emit first_local",
        "      obligation finish(on: always) { let finished = true }\n      emit first_local",
    );
    for (case, source, compatible) in [
        ("changed", changed.as_str(), false),
        ("removed", removed.as_str(), false),
        ("unchanged", BRANCH_CLEANUP_SOURCE, true),
        ("obligation", with_obligation.as_str(), true),
    ] {
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old_source = if case == "obligation" {
            source
        } else {
            BRANCH_CLEANUP_SOURCE
        };
        let old = compile(old_dir.path(), old_source);
        let new = compile(new_dir.path(), source);
        let mut store = Store::create(old_dir.path().join("store.sqlite")).unwrap();
        let inputs = json!({"first": true});
        let empty = json!({});
        old.start(&mut store, "source", &inputs, &empty).unwrap();
        new.start(&mut store, "pin-fixture", &inputs, &empty)
            .unwrap();
        let old_pin = store.run("source").unwrap().unwrap();
        let new_pin = store.run("pin-fixture").unwrap().unwrap();
        let from_step = old
            .ir()
            .opcodes
            .iter()
            .find(|op| op.path.ends_with("/first_local"))
            .unwrap()
            .path
            .as_str();
        let frame = FrameKey::new("fk1:picked").unwrap();
        let branch = store.checkpoint("source", &frame).unwrap().unwrap();

        if case == "removed" {
            store.record_run("unverified", &new_pin).unwrap();
            store
                .record_checkpoint("unverified", &frame, &branch)
                .unwrap();
            assert!(
                matches!(
                    new.resume(&mut store, "unverified"),
                    Err(Error::Reference(path)) if path.starts_with("picked/")
                ),
                "an absent cleanup opcode must fail at runtime"
            );
        }

        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: old_pin.pin_digest.clone(),
            new_pin_digest: new_pin.pin_digest.clone(),
            from_step: from_step.into(),
            fence_owner_id: "owner".into(),
        };
        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: &old_pin.pin_digest,
            new_pin_digest: &new_pin.pin_digest,
            old_ir: old.ir(),
            old_pin_bytes: &old_pin.bytes,
            source_execution: None,
            new_ir: new.ir(),
            new_pin_bytes: &new_pin.bytes,
            from_step,
            active_fence: None,
        };
        if case == "obligation" {
            let mut checkpoint: Value = serde_json::from_slice(&branch).unwrap();
            let invalid_epoch = checkpoint["obligations"][0]["frame"]
                .as_str()
                .unwrap()
                .replacen("fk1:picked/", "fk1:picked@99/", 1);
            for (run_id, invalid_frame) in [
                ("mismatched-obligation", format!("fk1:{from_step}")),
                ("invalid-obligation-epoch", invalid_epoch),
            ] {
                let invalid_frame = FrameKey::new(invalid_frame).unwrap();
                checkpoint["obligations"][0]["frame"] = json!(invalid_frame);
                store.record_run(run_id, &old_pin).unwrap();
                store
                    .register_obligation(run_id, "finish", &invalid_frame, "always")
                    .unwrap();
                store
                    .record_checkpoint(run_id, &frame, &serde_json::to_vec(&checkpoint).unwrap())
                    .unwrap();
                let result = verify_migration(
                    &store,
                    &VerificationInput {
                        source_run_id: run_id,
                        ..input.clone()
                    },
                );
                assert!(
                    matches!(&result, Err(MigrationError::InvalidEffectReplay(detail))
                        if detail.starts_with(invalid_frame.as_str())),
                    "{run_id}: {result:?}"
                );
            }
        }
        let result = execute_cutover(
            &mut store,
            &request,
            &input,
            TargetRunAdmission::structural("target", new_pin.clone()),
            100,
        );
        if compatible {
            result.unwrap();
            if case == "obligation" {
                let obligation = old
                    .ir()
                    .opcodes
                    .iter()
                    .find(|op| op.op == "obligation")
                    .unwrap();
                let frame = FrameKey::new(format!("fk1:{}", obligation.path)).unwrap();
                for run_id in ["source", "target"] {
                    assert_eq!(
                        store.obligation_settled(run_id, &frame).unwrap(),
                        Some(true)
                    );
                }
            }
            assert_eq!(
                new.resume(&mut store, "target").unwrap(),
                Outcome::Succeeded(json!({"picked": 41}))
            );
            assert_eq!(
                binding_value(&new, &store, "target", "first_witness"),
                Some(json!(42))
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(MigrationError::PrefixDivergence { ref detail, .. })
                        if detail.contains("cleanup registered by checkpoint")
                ),
                "{case}: {result:?}"
            );
            assert!(store.run("target").unwrap().is_none());
        }
    }
}

#[test]
fn restart_checks_the_body_of_a_copied_top_level_obligation() {
    let source = r#"afl 1
workflow teardown {
  limits { max_wall: 5m, max_active_wall: 5m }
  obligation finish(on: always) {
    let witness = true
  }
  outputs { done: true }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let old = compile(dir.path(), source);
    let new = compile(
        dir.path(),
        &source.replace("witness = true", "witness = false"),
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    old.start(&mut store, "source", &empty, &empty).unwrap();
    new.start(&mut store, "pin-fixture", &empty, &empty)
        .unwrap();
    let frame = FrameKey::new("fk1:finish").unwrap();
    assert_eq!(
        store.obligation_settled("source", &frame).unwrap(),
        Some(true)
    );
    let old_pin = store.run("source").unwrap().unwrap();
    let new_pin = store.run("pin-fixture").unwrap().unwrap();
    let input = VerificationInput {
        source_run_id: "source",
        old_pin_digest: &old_pin.pin_digest,
        new_pin_digest: &old_pin.pin_digest,
        old_ir: old.ir(),
        old_pin_bytes: &old_pin.bytes,
        source_execution: None,
        new_ir: old.ir(),
        new_pin_bytes: &old_pin.bytes,
        from_step: "finish/witness",
        active_fence: None,
    };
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
                if step == "finish" && detail.contains("obligation registered")
        ),
        "{result:?}"
    );
}

#[test]
fn restart_verifies_decision_hook_registration_checkpoints() {
    check_decision_hook_registrations(false);
}

#[test]
fn unsatisfiable_decision_keeps_its_hook_obligation() {
    check_decision_hook_registrations(true);
}

fn check_decision_hook_registrations(revoke_owner: bool) {
    use std::collections::BTreeSet;

    use afl_engine::approval::{KeyQuorum, Proof, RunContext, TrustAnchor, VerifiedTrust};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};

    const REQUESTER: &str = "principal:requester@example.test";
    const OWNER: &str = "principal:owner@example.test";
    let requester_key = SigningKey::from_bytes(&[11; 32]);
    let owner_key = SigningKey::from_bytes(&[22; 32]);
    let public_key = |key: &SigningKey| {
        format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        )
    };
    let sign = |signer: &str, bytes: &[u8]| Proof {
        signer: signer.into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(requester_key.sign(bytes).to_bytes())
        ),
    };
    let quorum = || KeyQuorum {
        threshold: 1,
        keys: [("fixture".into(), public_key(&requester_key))].into(),
    };
    let body = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"
[principals."{REQUESTER}"]
pubkey = "{}"
[principals."{OWNER}"]
pubkey = "{}"
[owners]
maintainers = ["{OWNER}"]
[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]
[workflows.teardown]
repositories = ["local/example"]
allowed_ops = ["@std/control@1.decide@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
        public_key(&requester_key),
        public_key(&owner_key),
    );
    let signature = sign("fixture", &VerifiedTrust::signing_bytes(&body).unwrap()).signature;
    let trust = VerifiedTrust::verify(
        &format!(
            r#"root_signatures = [{{ signer = "fixture", signature = "{signature}" }}]
policy_admin_signatures = [{{ signer = "fixture", signature = "{signature}" }}]
{body}"#
        ),
        &TrustAnchor {
            minimum_serial: 1,
            roots: quorum(),
            policy_admins: quorum(),
        },
        0,
    )
    .unwrap();

    let source = r#"afl 1
workflow teardown {
  inputs { ticket: Text }
  limits { max_wall: 10m, max_active_wall: 5m }
  hook requested on_decision_requested(target: gate) for teardown {
    obligation finish(on: always) {
      let witness = true
    }
  }
  step gate = decide(
    choice: ["approve", "reject"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    expires: 105s,
    bind: [in.ticket]
  )
  require gate is "approve" else cancel("declined")
  outputs { done: true }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let old = compile(dir.path(), source);
    let new = compile(
        dir.path(),
        &source.replace("witness = true", "witness = false"),
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let inputs = json!({"ticket": "42"});
    let policy = json!({"maintainers": [OWNER]});
    for (program, id) in [(&old, "old-pin"), (&new, "new-pin")] {
        // The run cannot pass its decision without a signer; it only records the pin.
        assert!(program.start(&mut store, id, &inputs, &policy).is_err());
    }
    let old_pin = store.run("old-pin").unwrap().unwrap();
    let new_pin = store.run("new-pin").unwrap().unwrap();
    let run = RunContext {
        pin_digest: old_pin.pin_digest.clone(),
        trust_digest: trust.digest().into(),
        trust_serial: trust.serial(),
        workflow: "teardown".into(),
        run_id: "source".into(),
        repository: "local/example".into(),
        inputs_digest: format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(serde_json::to_vec(&inputs).unwrap()))
        ),
        on_behalf_of: REQUESTER.into(),
        started_by: REQUESTER.into(),
    };
    let revoked = BTreeSet::new();
    let challenge =
        approval::issue_auth_challenge(&mut store, run.clone(), &trust, &revoked, 0).unwrap();
    let proof = sign(REQUESTER, &challenge.signing_bytes().unwrap());
    approval::admit_requester(
        &mut store,
        &run,
        challenge.nonce(),
        &proof,
        &trust,
        &revoked,
        0,
    )
    .unwrap();
    let admission = approval::Admission {
        trust: &trust,
        revoked: &revoked,
        now_ms: 0,
    };
    assert!(matches!(
        old.replay_admitted(
            &mut store,
            &run.run_id,
            &inputs,
            &policy,
            &json!({}),
            &admission,
        ),
        Ok(Outcome::Waiting(_))
    ));

    let frame = FrameKey::new("fk1:gate/$hook/requested").unwrap();
    let checkpoint = store.checkpoint(&run.run_id, &frame).unwrap().unwrap();
    if revoke_owner {
        let obligation = FrameKey::new("fk1:gate/$hook/requested/finish").unwrap();
        assert_eq!(
            store.obligation_settled(&run.run_id, &obligation).unwrap(),
            Some(false)
        );
        let revoked = BTreeSet::from([OWNER.into()]);
        let admission = approval::Admission {
            revoked: &revoked,
            ..admission
        };
        assert_eq!(
            old.replay_admitted(
                &mut store,
                &run.run_id,
                &inputs,
                &policy,
                &json!({}),
                &admission,
            )
            .unwrap(),
            Outcome::Escalated("decide_unsatisfiable_escalated".into())
        );
        assert_eq!(
            store.obligation_settled(&run.run_id, &obligation).unwrap(),
            Some(true)
        );
        return;
    }
    let input = VerificationInput {
        source_run_id: &run.run_id,
        old_pin_digest: &old_pin.pin_digest,
        new_pin_digest: &old_pin.pin_digest,
        old_ir: old.ir(),
        old_pin_bytes: &old_pin.bytes,
        source_execution: None,
        new_ir: old.ir(),
        new_pin_bytes: &old_pin.bytes,
        from_step: "$outputs",
        active_fence: None,
    };
    let report = verify_migration(&store, &input).unwrap();
    assert!(
        report
            .prefix_checkpoints_to_copy
            .iter()
            .any(|path| path == frame.as_str())
    );

    store.record_run("missing-obligation", &old_pin).unwrap();
    store
        .record_checkpoint("missing-obligation", &frame, &checkpoint)
        .unwrap();
    assert!(matches!(
        verify_migration(
            &store,
            &VerificationInput {
                source_run_id: "missing-obligation",
                ..input.clone()
            },
        ),
        Err(MigrationError::InvalidEffectReplay(detail))
            if detail.contains("checkpoint registers a missing obligation")
    ));

    let result = verify_migration(
        &store,
        &VerificationInput {
            new_pin_digest: &new_pin.pin_digest,
            new_pin_bytes: &new_pin.bytes,
            new_ir: new.ir(),
            ..input
        },
    );
    assert!(
        matches!(&result, Err(MigrationError::PrefixDivergence { .. })),
        "{result:?}"
    );
}

#[test]
fn a_trapping_cleanup_fails_an_otherwise_successful_run() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow trapping_cleanup {
  inputs { value: Int }
  limits { max_wall: 5m, max_active_wall: 5m }
  cleanup(on: always) {
    let remaining = true
  }
  cleanup(on: always) {
    let trap = in.value + 1
  }
  outputs { result: in.value }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let error = program
        .start(&mut store, "run", &json!({"value": i64::MAX}), &json!({}))
        .unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    assert!(
        store
            .checkpoint("run", &FrameKey::new("fk1:$outputs").unwrap())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        binding_value(&program, &store, "run", "remaining"),
        Some(json!(true))
    );
}
