//! Stage 7B (`@std/control@1.spawn_subrun@1`) runtime and fault-injection tests.

use std::collections::BTreeSet;

use afl_engine::{
    storage::{EffectState, FrameKey, Reservation, RunHeader, Store},
    subrun::{
        DEPTH_TIER_COUNT, DepthTierQuota, Error, MAX_SUBRUN_DEPTH, OwnerFence, RunLifecycle,
        RunSlotSpec, SpawnOutcome, SubrunCoordinator, SubrunOutcome, SubrunSpawnRequest,
        SubrunState, WorkerCapacity, derive_child_run_id, durable_reserve_subrun,
    },
};

const PIN_A: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const PIN_B: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const INPUTS_DIGEST: &str =
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OUTPUTS_DIGEST: &str =
    "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn default_quotas(
    slots_per_tier: usize,
    bytes_per_tier: u64,
) -> [DepthTierQuota; DEPTH_TIER_COUNT] {
    [DepthTierQuota {
        max_active_slots: slots_per_tier,
        max_suspended_slots: slots_per_tier,
        max_state_bytes: bytes_per_tier,
    }; DEPTH_TIER_COUNT]
}

fn ops(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| (*s).to_owned()).collect()
}

fn root_spec(run_id: &str, deadline_ms: i64) -> RunSlotSpec {
    RunSlotSpec {
        run_id: run_id.to_owned(),
        workflow_id: "root_wf".to_owned(),
        pin_digest: PIN_A.to_owned(),
        depth: 0,
        fence: OwnerFence::new(1, 1),
        state_bytes: 1024,
        deadline_ms,
        active_deadline_ms: deadline_ms,
        authority_ops: ops(&[
            "@std/control@1.spawn_subrun@1",
            "@std/exec@1.run@1",
            "@std/notify@1.send@1",
        ]),
        preferred_worker: None,
    }
}

fn spawn_req(parent_run_id: &str, fence: OwnerFence, frame: &str, wf: &str) -> SubrunSpawnRequest {
    SubrunSpawnRequest {
        parent_run_id: parent_run_id.to_owned(),
        parent_fence: fence,
        frame_key: FrameKey::new(frame).expect("valid frame key"),
        workflow_id: wf.to_owned(),
        pin_digest: PIN_A.to_owned(),
        inputs_digest: INPUTS_DIGEST.to_owned(),
        child_max_active_wall_ms: 10_000,
        child_max_wall_ms: 30_000,
        child_state_bytes: 1024,
        authority_ops: ops(&["@std/control@1.spawn_subrun@1", "@std/exec@1.run@1"]),
        preferred_worker: None,
    }
}

fn assert_all_resources_released(coord: &SubrunCoordinator, worker_ids: &[&str]) {
    for depth in 0..=MAX_SUBRUN_DEPTH {
        let usage = coord.tier_usage(depth).expect("valid depth");
        assert_eq!(usage.active_slots, 0, "depth {depth} leaked active_slots");
        assert_eq!(
            usage.suspended_slots, 0,
            "depth {depth} leaked suspended_slots"
        );
        assert_eq!(
            usage.reserved_return_slots, 0,
            "depth {depth} leaked reserved_return_slots"
        );
        assert_eq!(usage.used_bytes, 0, "depth {depth} leaked used_bytes");
    }
    for worker_id in worker_ids {
        let worker = coord.worker(worker_id).expect("worker exists");
        assert_eq!(worker.used_slots, 0, "worker {worker_id} leaked slots");
        assert_eq!(worker.used_bytes, 0, "worker {worker_id} leaked bytes");
    }
}

#[test]
fn deterministic_child_run_id_is_stable_and_domain_separated() {
    let f1 = FrameKey::new("fk1:step_a").unwrap();
    let f2 = FrameKey::new("fk1:step_b").unwrap();

    let id1 = derive_child_run_id("run-parent-1", &f1).unwrap();
    let id1_repeat = derive_child_run_id("run-parent-1", &f1).unwrap();
    assert_eq!(id1, id1_repeat);
    assert!(id1.starts_with("subrun:"));
    assert_eq!(id1.len(), "subrun:".len() + 64);

    assert_ne!(id1, derive_child_run_id("run-parent-1", &f2).unwrap());
    assert_ne!(id1, derive_child_run_id("run-parent-2", &f1).unwrap());

    // Length-prefixing prevents concatenation boundary collisions.
    let left = derive_child_run_id("ab", &FrameKey::new("fk1:c").unwrap()).unwrap();
    let right = derive_child_run_id("a", &FrameKey::new("fk1:bc").unwrap()).unwrap();
    assert_ne!(left, right);
}

#[test]
fn depth_4_boundary_succeeds_and_depth_5_is_refused_without_mutation() {
    let mut coord = SubrunCoordinator::new(
        default_quotas(2, 16 * 1024),
        vec![WorkerCapacity::new("w1", 4, 32 * 1024)],
    )
    .unwrap();

    let now = 1_000;
    coord.admit_root(root_spec("root-0", 100_000), now).unwrap();

    // Spawn chain: depth 0 -> 1 -> 2 -> 3 -> 4.
    let mut chain = vec![("root-0".to_owned(), OwnerFence::new(1, 1))];
    for depth in 1..=MAX_SUBRUN_DEPTH {
        let (parent_id, parent_fence) = chain.last().unwrap().clone();
        let req = spawn_req(
            &parent_id,
            parent_fence,
            &format!("fk1:spawn_d{depth}"),
            &format!("wf_d{depth}"),
        );
        let child_fence = OwnerFence::new(1, u64::from(depth) + 1);
        let outcome = coord.spawn_subrun(&req, child_fence, None, now).unwrap();
        let record = outcome.record();
        assert_eq!(record.child_depth, depth);
        assert_eq!(record.state, SubrunState::Running);
        assert_eq!(
            coord.run_state(&parent_id),
            Some(RunLifecycle::SubrunSuspended)
        );
        chain.push((record.child_run_id.clone(), child_fence));
    }

    // Depth 4 attempting to spawn depth 5 MUST be refused fail-closed.
    let (d4_id, d4_fence) = chain.last().unwrap().clone();
    let d5_req = spawn_req(&d4_id, d4_fence, "fk1:spawn_d5", "wf_d5");
    let err = coord
        .spawn_subrun(&d5_req, OwnerFence::new(1, 99), None, now)
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::DepthExceeded {
                requested: 5,
                max: 4
            }
        ),
        "unexpected error: {err:?}"
    );
    // Depth 4 run remains active with zero leaked mutations.
    assert_eq!(coord.run_state(&d4_id), Some(RunLifecycle::Active));
    assert_eq!(coord.tier_usage(4).unwrap().active_slots, 1);
    assert_eq!(coord.tier_usage(4).unwrap().suspended_slots, 0);

    // Unwind bottom-up: 4 -> 3 -> 2 -> 1 -> 0, verifying parent slot reacquisition at every tier.
    for depth in (1..=MAX_SUBRUN_DEPTH as usize).rev() {
        let child_id = chain[depth].0.clone();
        let parent_id = chain[depth - 1].0.clone();
        let parent_next_fence = OwnerFence::new(2, depth as u64);

        coord
            .complete_child(
                &child_id,
                SubrunState::Succeeded,
                SubrunOutcome {
                    child_run_id: child_id.clone(),
                    status: "succeeded".to_owned(),
                    outputs_digest: OUTPUTS_DIGEST.to_owned(),
                    output_summary: format!("done depth {depth}"),
                },
                None,
            )
            .unwrap();

        let (_worker, outcome) = coord
            .reacquire_parent_slot(&parent_id, &child_id, parent_next_fence, None, now + 500)
            .unwrap();
        assert_eq!(outcome.status, "succeeded");
        assert_eq!(coord.run_state(&parent_id), Some(RunLifecycle::Active));
        assert_eq!(coord.run_fence(&parent_id), Some(parent_next_fence));
    }

    coord.complete_run("root-0", true).unwrap();
    assert_all_resources_released(&coord, &["w1"]);
}

#[test]
fn idempotent_child_spawn_replay_across_parent_crash_and_store_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("subrun.store");
    let mut store = Store::create(&store_path).unwrap();
    store
        .record_run(
            "root-crash",
            &RunHeader {
                pin_digest: PIN_A.to_owned(),
                bytes: b"root-header".to_vec(),
            },
        )
        .unwrap();

    let mut coord = SubrunCoordinator::new(
        default_quotas(2, 16 * 1024),
        vec![WorkerCapacity::new("w1", 2, 16 * 1024)],
    )
    .unwrap();
    let now = 10_000;
    coord
        .admit_root(root_spec("root-crash", 100_000), now)
        .unwrap();

    // Stale owner fence is refused before recording anything.
    let stale_req = spawn_req("root-crash", OwnerFence::new(0, 9), "fk1:child", "child_wf");
    assert!(matches!(
        coord.record_and_suspend_parent(&stale_req, Some(&mut store), now),
        Err(Error::StaleOwnerFence { .. })
    ));
    assert_eq!(coord.run_state("root-crash"), Some(RunLifecycle::Active));

    // Valid fence records child atomically in both coordinator and SQLite before dispatch.
    let req = spawn_req("root-crash", OwnerFence::new(1, 1), "fk1:child", "child_wf");
    let first = coord
        .record_and_suspend_parent(&req, Some(&mut store), now)
        .unwrap();
    let child_id = match first {
        SpawnOutcome::Recorded(record) => record.child_run_id,
        other => panic!("expected Recorded, got {other:?}"),
    };
    assert_eq!(
        coord.run_state("root-crash"),
        Some(RunLifecycle::SubrunSuspended)
    );
    assert_eq!(coord.tier_usage(0).unwrap().reserved_return_slots, 1);

    // Simulated parent crash before child dispatch: replaying returns Replayed with identical
    // child_run_id and does NOT double-charge depth-0 reserved_return_slots or create an orphan.
    let replay = coord
        .record_and_suspend_parent(&req, Some(&mut store), now + 100)
        .unwrap();
    assert!(matches!(replay, SpawnOutcome::Replayed(ref r) if r.child_run_id == child_id));
    assert_eq!(coord.tier_usage(0).unwrap().reserved_return_slots, 1);
    assert_eq!(coord.tier_usage(0).unwrap().suspended_slots, 1);

    // Conflicting replay (mutated pin_digest) is refused fail-closed.
    let mut conflicting = req.clone();
    conflicting.pin_digest = PIN_B.to_owned();
    assert!(matches!(
        coord.record_and_suspend_parent(&conflicting, Some(&mut store), now + 100),
        Err(Error::SubrunConflict { .. })
    ));

    // Close and reopen SQLite store to prove cross-process crash idempotency.
    drop(store);
    let mut reopened = Store::open(&store_path).unwrap();
    let (replayed_id, reservation) =
        durable_reserve_subrun(&mut reopened, &req, 1, 40_000, 20_000).unwrap();
    assert_eq!(replayed_id, child_id);
    assert_eq!(reservation, Reservation::Replay(EffectState::Reserved));

    // Now dispatch the recorded child, complete it with store persistence, and verify
    // SQLite replays Completed outcome.
    coord
        .admit_recorded_child(&child_id, OwnerFence::new(1, 1), None, now + 200)
        .unwrap();
    let outcome = SubrunOutcome {
        child_run_id: child_id.clone(),
        status: "succeeded".to_owned(),
        outputs_digest: OUTPUTS_DIGEST.to_owned(),
        output_summary: "ok".to_owned(),
    };
    coord
        .complete_child(
            &child_id,
            SubrunState::Succeeded,
            outcome.clone(),
            Some(&mut reopened),
        )
        .unwrap();

    let (_, completed_replay) =
        durable_reserve_subrun(&mut reopened, &req, 1, 40_000, 20_000).unwrap();
    assert!(matches!(
        completed_replay,
        Reservation::Replay(EffectState::Completed(_))
    ));

    let (_worker, woken) = coord
        .reacquire_parent_slot(
            "root-crash",
            &child_id,
            OwnerFence::new(2, 1),
            None,
            now + 500,
        )
        .unwrap();
    assert_eq!(woken, outcome);
    coord.complete_run("root-crash", true).unwrap();
    assert_all_resources_released(&coord, &["w1"]);
}

#[test]
fn reserved_return_slot_prevents_cross_parent_same_depth_starvation_cycle() {
    // Depth 0 has exactly 2 slots; workers have 2 total physical slots.
    // Parents A and B occupy both depth-0 slots, then suspend for depth-1 children.
    // Their physical worker slots are released for the depth-1 children, while their
    // depth-0 slots convert into reserved_return_slots so new depth-0 roots C and D
    // CANNOT steal them and cause a starvation cycle.
    let mut coord = SubrunCoordinator::new(
        default_quotas(2, 16 * 1024),
        vec![WorkerCapacity::new("w1", 2, 16 * 1024)],
    )
    .unwrap();
    let now = 5_000;

    coord
        .admit_root(root_spec("parent-a", 100_000), now)
        .unwrap();
    coord
        .admit_root(root_spec("parent-b", 100_000), now)
        .unwrap();

    let req_a = spawn_req("parent-a", OwnerFence::new(1, 1), "fk1:child", "child_a");
    let req_b = spawn_req("parent-b", OwnerFence::new(1, 1), "fk1:child", "child_b");

    // Both parents suspend and release their physical worker slots; their children take
    // the freed worker slots at depth 1!
    let child_a = coord
        .spawn_subrun(&req_a, OwnerFence::new(1, 1), None, now)
        .unwrap()
        .record()
        .child_run_id
        .clone();
    let child_b = coord
        .spawn_subrun(&req_b, OwnerFence::new(1, 1), None, now)
        .unwrap()
        .record()
        .child_run_id
        .clone();

    let d0 = coord.tier_usage(0).unwrap();
    assert_eq!(d0.active_slots, 0);
    assert_eq!(d0.suspended_slots, 2);
    assert_eq!(d0.reserved_return_slots, 2);
    assert_eq!(coord.tier_usage(1).unwrap().active_slots, 2);

    // Even if we finish child_a (freeing a physical worker slot!), a new root C MUST
    // still be blocked from depth 0 because both depth-0 slots are reserved for A and B!
    coord
        .complete_child(
            &child_a,
            SubrunState::Succeeded,
            SubrunOutcome {
                child_run_id: child_a.clone(),
                status: "succeeded".to_owned(),
                outputs_digest: OUTPUTS_DIGEST.to_owned(),
                output_summary: "a-done".to_owned(),
            },
            None,
        )
        .unwrap();

    let err_c = coord
        .admit_root(root_spec("root-c", 100_000), now + 100)
        .unwrap_err();
    assert!(
        matches!(err_c, Error::DepthTierSaturated { depth: 0, .. }),
        "expected depth-0 reserved return saturation, got {err_c:?}"
    );

    // Parent A immediately reacquires its reserved depth-0 slot!
    coord
        .reacquire_parent_slot("parent-a", &child_a, OwnerFence::new(2, 1), None, now + 200)
        .unwrap();
    assert_eq!(coord.run_state("parent-a"), Some(RunLifecycle::Active));
    assert_eq!(coord.tier_usage(0).unwrap().active_slots, 1);
    assert_eq!(coord.tier_usage(0).unwrap().reserved_return_slots, 1);

    // Finish child_b and wake parent_b.
    coord
        .complete_child(
            &child_b,
            SubrunState::Succeeded,
            SubrunOutcome {
                child_run_id: child_b.clone(),
                status: "succeeded".to_owned(),
                outputs_digest: OUTPUTS_DIGEST.to_owned(),
                output_summary: "b-done".to_owned(),
            },
            None,
        )
        .unwrap();
    coord
        .reacquire_parent_slot("parent-b", &child_b, OwnerFence::new(2, 1), None, now + 300)
        .unwrap();

    coord.complete_run("parent-a", true).unwrap();
    coord.complete_run("parent-b", true).unwrap();

    // Now depth 0 has free capacity and root C is admitted cleanly.
    coord
        .admit_root(root_spec("root-c", 100_000), now + 400)
        .unwrap();
    coord.complete_run("root-c", true).unwrap();
    assert_all_resources_released(&coord, &["w1"]);
}

#[test]
fn atomic_per_depth_slot_byte_and_worker_fit_checks_have_zero_partial_mutation() {
    let mut quotas = default_quotas(2, 16 * 1024);
    // Tight depth-1 quota: 1 slot, 2048 bytes.
    quotas[1] = DepthTierQuota {
        max_active_slots: 1,
        max_suspended_slots: 1,
        max_state_bytes: 2048,
    };
    let mut coord =
        SubrunCoordinator::new(quotas, vec![WorkerCapacity::new("w1", 2, 1500)]).unwrap();
    let now = 1_000;

    coord.admit_root(root_spec("p1", 100_000), now).unwrap();

    // 1. Byte budget check fails atomically (child_state_bytes = 4096 > depth-1 max 2048).
    let mut big_req = spawn_req("p1", OwnerFence::new(1, 1), "fk1:big", "big_wf");
    big_req.child_state_bytes = 4096;
    let rec = coord
        .record_and_suspend_parent(&big_req, None, now)
        .unwrap()
        .record()
        .clone();
    let err = coord
        .admit_recorded_child(&rec.child_run_id, OwnerFence::new(1, 1), None, now)
        .unwrap_err();
    assert!(matches!(err, Error::ByteBudgetExceeded { depth: 1, .. }));
    assert_eq!(coord.tier_usage(1).unwrap().active_slots, 0);
    assert_eq!(coord.tier_usage(1).unwrap().used_bytes, 0);
    assert_eq!(coord.worker("w1").unwrap().used_slots, 0);
    assert_eq!(
        coord.subrun(&rec.child_run_id).unwrap().state,
        SubrunState::Recorded
    );

    // Cancel p1 to reset cleanly.
    coord.cancel_run("p1", "reset").unwrap();
    assert_all_resources_released(&coord, &["w1"]);

    // 2. Worker byte capacity check fails atomically (child_state_bytes = 1800 fits depth-1
    //    2048B quota, but exceeds w1's 1500B capacity).
    coord.admit_root(root_spec("p2", 100_000), now).unwrap();
    let mut worker_miss = spawn_req("p2", OwnerFence::new(1, 1), "fk1:wmiss", "wmiss_wf");
    worker_miss.child_state_bytes = 1800;
    let rec2 = coord
        .record_and_suspend_parent(&worker_miss, None, now)
        .unwrap()
        .record()
        .clone();
    let err2 = coord
        .admit_recorded_child(&rec2.child_run_id, OwnerFence::new(1, 1), None, now)
        .unwrap_err();
    assert!(matches!(err2, Error::NoEligibleWorker { depth: 1, .. }));
    assert_eq!(coord.tier_usage(1).unwrap().active_slots, 0);
    assert_eq!(coord.tier_usage(1).unwrap().used_bytes, 0);
    coord.cancel_run("p2", "reset").unwrap();
    assert_all_resources_released(&coord, &["w1"]);

    // 3. Depth-1 slot saturation refuses second child without mutating depth-1 counters.
    coord.admit_root(root_spec("p3", 100_000), now).unwrap();
    let r3 = spawn_req("p3", OwnerFence::new(1, 1), "fk1:c3", "wf3");
    let c3 = coord
        .spawn_subrun(&r3, OwnerFence::new(1, 1), None, now)
        .unwrap()
        .record()
        .child_run_id
        .clone();
    assert_eq!(coord.tier_usage(1).unwrap().active_slots, 1);

    // Admit p4 at depth 0 (fits in remaining depth-0 slot; w1 has 1 free slot & 476B? Give p4 400B).
    let mut p4_spec = root_spec("p4", 100_000);
    p4_spec.state_bytes = 400;
    coord.admit_root(p4_spec, now).unwrap();
    let mut r4 = spawn_req("p4", OwnerFence::new(1, 1), "fk1:c4", "wf4");
    r4.child_state_bytes = 400;
    let rec4 = coord
        .record_and_suspend_parent(&r4, None, now)
        .unwrap()
        .record()
        .clone();
    let err4 = coord
        .admit_recorded_child(&rec4.child_run_id, OwnerFence::new(1, 1), None, now)
        .unwrap_err();
    assert!(matches!(err4, Error::DepthTierSaturated { depth: 1, .. }));
    assert_eq!(coord.tier_usage(1).unwrap().active_slots, 1);
    assert_eq!(
        coord.subrun(&rec4.child_run_id).unwrap().state,
        SubrunState::Recorded
    );

    // Clean up both subtrees.
    coord.cancel_run("p3", "done").unwrap();
    coord.cancel_run("p4", "done").unwrap();
    assert_eq!(coord.subrun(&c3).unwrap().state, SubrunState::Cancelled);
    assert_all_resources_released(&coord, &["w1"]);
}

#[test]
fn deadline_truncation_cancellation_propagation_and_orphaned_child_cleanup() {
    let mut coord = SubrunCoordinator::new(
        default_quotas(2, 16 * 1024),
        vec![WorkerCapacity::new("w1", 4, 32 * 1024)],
    )
    .unwrap();
    let now = 10_000;

    // Parent deadline is 25_000 (15s remaining), while child asks for 30s -> truncated to 25_000.
    coord.admit_root(root_spec("root-dl", 25_000), now).unwrap();
    let req1 = spawn_req("root-dl", OwnerFence::new(1, 1), "fk1:d1", "wf1");
    let c1_rec = coord
        .spawn_subrun(&req1, OwnerFence::new(1, 1), None, now)
        .unwrap()
        .record()
        .clone();
    assert_eq!(c1_rec.propagated_deadline_ms, 25_000);

    // Spawn depth-2 grandchild under depth-1 child.
    let req2 = spawn_req(&c1_rec.child_run_id, OwnerFence::new(1, 1), "fk1:d2", "wf2");
    let c2_rec = coord
        .spawn_subrun(&req2, OwnerFence::new(1, 1), None, now + 1_000)
        .unwrap()
        .record()
        .clone();
    assert_eq!(c2_rec.propagated_deadline_ms, 25_000);

    // Enforce deadlines at t = 25_000: propagates cancellation across root, d1, and d2!
    let expired = coord.enforce_deadlines(25_000);
    assert!(expired.contains(&"root-dl".to_owned()));
    assert!(expired.contains(&c1_rec.child_run_id));
    assert!(expired.contains(&c2_rec.child_run_id));
    assert_all_resources_released(&coord, &["w1"]);

    // Orphaned child cleanup: parent fails/terminates while child + grandchild are still live.
    coord
        .admit_root(root_spec("root-orphan", 100_000), now)
        .unwrap();
    let o1 = coord
        .spawn_subrun(
            &spawn_req("root-orphan", OwnerFence::new(1, 1), "fk1:o1", "wf_o1"),
            OwnerFence::new(1, 1),
            None,
            now,
        )
        .unwrap()
        .record()
        .child_run_id
        .clone();
    let o2 = coord
        .spawn_subrun(
            &spawn_req(&o1, OwnerFence::new(1, 1), "fk1:o2", "wf_o2"),
            OwnerFence::new(1, 1),
            None,
            now,
        )
        .unwrap()
        .record()
        .child_run_id
        .clone();

    // Parent terminates abnormally without reaping children.
    coord.complete_run("root-orphan", false).unwrap();
    assert_eq!(coord.run_state("root-orphan"), Some(RunLifecycle::Failed));
    assert_eq!(coord.subrun(&o1).unwrap().state, SubrunState::Running);
    assert_eq!(coord.subrun(&o2).unwrap().state, SubrunState::Running);

    // Orphan reaper detects and cleans up the entire orphaned subtree!
    let reaped = coord.reap_orphaned_children(now + 100);
    assert!(reaped.contains(&o1));
    assert!(reaped.contains(&o2));
    assert_eq!(coord.subrun(&o1).unwrap().state, SubrunState::Cancelled);
    assert_eq!(coord.subrun(&o2).unwrap().state, SubrunState::Cancelled);
    assert_all_resources_released(&coord, &["w1"]);
}

#[test]
fn authority_escalation_is_refused_fail_closed() {
    let mut coord = SubrunCoordinator::new(
        default_quotas(2, 16 * 1024),
        vec![WorkerCapacity::new("w1", 2, 16 * 1024)],
    )
    .unwrap();
    let now = 1_000;
    coord
        .admit_root(root_spec("root-auth", 100_000), now)
        .unwrap();

    let mut req = spawn_req("root-auth", OwnerFence::new(1, 1), "fk1:esc", "esc_wf");
    req.authority_ops.insert("@af/git@1.merge@1".to_owned());

    let err = coord
        .record_and_suspend_parent(&req, None, now)
        .unwrap_err();
    assert!(matches!(err, Error::AuthorityEscalation { ref op } if op == "@af/git@1.merge@1"));
    assert_eq!(coord.run_state("root-auth"), Some(RunLifecycle::Active));

    coord.complete_run("root-auth", true).unwrap();
    assert_all_resources_released(&coord, &["w1"]);
}
