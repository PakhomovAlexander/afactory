//! Stage 7C integration tests:
//! - Durable 4-state live migration cutover (`CutoverPending -> Reconciling -> Committed | AbortedUnfenced`)
//! - Crash recovery at every transition boundary without double-execution or split-brain fencing
//! - `verify_migration()` pass/fail checks (pin, workflow, inputs, fence, prefix IR/args, effects, lineage)
//! - Paid-Key Copy-on-Write (COW) index (read-only inheritance, overlay writes, double-spend prevention)

use afl_engine::{
    migration::{
        CutoverRequest, MigrationError, PaidKeyCowIndex, RecoveryAction, TargetRunAdmission,
        VerificationInput, abort_cutover, begin_cutover, commit_cutover, enter_reconciling,
        execute_cutover, infer_restart_step, reconcile_effect, recover_migration, verify_migration,
    },
    storage::{
        ConsumerBinding, CutoverState, EffectKey, EffectRequest, EffectState, Error as StoreError,
        FrameKey, PaidKeyOverlayRecord, PaidKeyWrite, Reservation, RunFenceStatus, RunHeader,
        Store,
    },
};
use afl_ir::Ir;
use serde_json::json;
use sha2::{Digest, Sha256};

fn make_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::create(dir.path().join("afl-store.sqlite")).expect("create store");
    (dir, store)
}

fn sample_ir(workflow_id: &str, step1_arg: &str, step2_arg: &str) -> Ir {
    let raw = json!({
        "schema": "afl/ir@3",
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
                    "operation": "@std/exec@1.run@1",
                    "args": { "cmd": step1_arg }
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

#[test]
fn four_state_cutover_commits_prefix_checkpoints_and_fences_source_permanently() {
    let (_dir, mut store) = make_store();
    let old_ir = sample_ir("release_train", "build-v1", "notify-v1");
    let new_ir = sample_ir("release_train", "build-v1", "notify-v2");
    let old_header = header(&old_ir);
    let old_pin = old_header.pin_digest.as_str();
    let new_header = header(&new_ir);
    let new_pin = new_header.pin_digest.as_str();

    store
        .record_run("run-src", &old_header.clone())
        .expect("record source run");
    let fk_fetch = FrameKey::new("fk1:fetch").unwrap();
    let fk_publish = FrameKey::new("fk1:publish").unwrap();
    store
        .record_checkpoint("run-src", &fk_fetch, b"{\"ok\":true}")
        .unwrap();
    store
        .record_checkpoint("run-src", &fk_publish, b"{\"stale\":true}")
        .unwrap();

    // Complete an effect in the committed prefix.
    let eff = effect_req("run-src", "fk1:fetch", "eff-1", "idem-fetch-1");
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
        source_execution: None,
        new_ir: &new_ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let mut empty = new_header.clone();
    empty.bytes.clear();
    assert!(matches!(
        execute_cutover(
            &mut store,
            &req,
            &v_input,
            TargetRunAdmission::structural(&req.target_run_id, empty.clone()),
            999
        ),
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
                TargetRunAdmission::structural(&req.target_run_id, new_header.clone()),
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
        &TargetRunAdmission::structural(&req.target_run_id, new_header.clone()),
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
            TargetRunAdmission::structural(&req.target_run_id, empty),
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
        TargetRunAdmission::structural("run-dst", new_header.clone()),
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
        Some(b"{\"ok\":true}".to_vec())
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
fn abort_unfences_source_run_and_allows_subsequent_retry_with_bumped_epoch() {
    let (_dir, mut store) = make_store();
    let ir = sample_ir("wf", "a", "b");
    let old_header = header(&ir);
    let old_pin = old_header.pin_digest.as_str();
    let new_header = header(&ir);
    let new_pin = new_header.pin_digest.as_str();

    store
        .record_run("run-1", &old_header.clone())
        .expect("record run");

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
        source_execution: None,
        new_ir: &ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let pending = begin_cutover(
        &mut store,
        &req1,
        &v_input,
        &TargetRunAdmission::structural(&req1.target_run_id, new_header.clone()),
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
    let eff = effect_req("run-1", "fk1:fetch", "eff-after-abort", "idem-after-abort");
    assert_eq!(store.reserve_effect(&eff).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&eff, &EffectState::Completed(b"\"done\"".to_vec()))
        .unwrap();
    let fetch_checkpoint = br#"{"schema":"afl/structural-checkpoint@4","control":{"transition":"bind","value":"done"}}"#;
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
        TargetRunAdmission::structural("run-2b", new_header.clone()),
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
    let old_header = header(&old_ir);
    let old_pin = old_header.pin_digest.as_str();
    let new_header = header(&new_ir);
    let new_pin = new_header.pin_digest.as_str();

    store.record_run("run-c", &old_header.clone()).unwrap();
    let in_flight = effect_req("run-c", "fk1:fetch", "eff-inflight", "idem-inflight");
    assert_eq!(store.reserve_effect(&in_flight).unwrap(), Reservation::Send);
    store
        .record_checkpoint("run-c", &in_flight.frame, b"reconciled checkpoint")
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
        source_execution: None,
        new_ir: &new_ir,
        new_pin_bytes: &new_header.bytes,
        from_step: "publish",
        active_fence: None,
    };
    let pending = begin_cutover(
        &mut store,
        &req,
        &v_input,
        &TargetRunAdmission::structural(&req.target_run_id, new_header.clone()),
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
        TargetRunAdmission::structural("run-c-next", new_header.clone()),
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
        TargetRunAdmission::structural("run-c-next", new_header.clone()),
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
    let h1 = header(&ir1);
    let pin1 = h1.pin_digest.as_str();
    let h2 = header(&ir2);
    let pin2 = h2.pin_digest.as_str();
    let h3 = header(&ir3);
    let pin3 = h3.pin_digest.as_str();

    // Generation 0: run-1 settles a paid effect.
    store.record_run("run-1", &h1.clone()).unwrap();
    let eff1 = effect_req("run-1", "fk1:fetch", "eff-pay-1", "idem-charge-42");
    assert_eq!(store.reserve_effect(&eff1).unwrap(), Reservation::Send);
    store
        .record_reconciliation(&eff1, &EffectState::Completed(b"{\"paid\":100}".to_vec()))
        .unwrap();

    store
        .record_checkpoint("run-1", &eff1.frame, b"checkpoint for paid effect")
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
            source_execution: None,
            new_ir: &ir2,
            new_pin_bytes: &h2.bytes,
            from_step: "publish",
            active_fence: None,
        },
        TargetRunAdmission::structural("run-2", h2.clone()),
        1_000,
    )
    .unwrap();

    // Generation 1 (run-2) writes a new paid key into its COW overlay.
    {
        let mut cow = PaidKeyCowIndex::new(&mut store);
        let inherited = cow
            .lookup("run-2", "auth-1", "idem-charge-42")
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
            source_execution: None,
            new_ir: &ir3,
            new_pin_bytes: &h3.bytes,
            from_step: "publish",
            active_fence: None,
        },
        TargetRunAdmission::structural("run-3", h3.clone()),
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
            source_execution: None,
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
        assert!(cow.is_paid("run-3", "auth-1", "idem-charge-42").unwrap());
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
            idempotency_key: "idem-charge-42".into(),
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
    for (frame, checkpoint, execute) in [
        ("fk1:publish", true, false),
        ("fk1:publish", true, true),
        ("fk1:fetch", false, false),
        ("fk1:fetch", false, true),
    ] {
        let (dir, mut store) = make_store();
        let old_ir = sample_ir("replay_wf", "build", "notify");
        let new_ir = sample_ir("replay_wf", "build", "replacement");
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
        let effect = effect_req("source", frame, "spent", "spent");
        assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
        let completed = EffectState::Completed(b"true".to_vec());
        store.record_reconciliation(&effect, &completed).unwrap();
        if checkpoint {
            store
                .record_checkpoint("source", &effect.frame, b"true")
                .unwrap();
        }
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
        if checkpoint {
            assert!(
                matches!(result, Err(MigrationError::InvalidCheckpointLineage(_))),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(MigrationError::MissingEffectCheckpoint(_))),
                "{result:?}"
            );
        }
        assert_eq!(store.migration("migration").unwrap().unwrap().state, state);
        assert!(store.run("target").unwrap().is_none());
        assert!(store.list_checkpoints("target").unwrap().is_empty());
        assert_eq!(
            store.effect(&effect.key).unwrap(),
            Some((effect, completed))
        );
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
