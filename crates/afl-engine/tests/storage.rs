use afl_engine::storage::{
    ConsumerBinding, DecisionKey, DecisionReceipt, DecisionStatus, EffectKey, EffectRequest,
    EffectState, Error, FrameKey, PendingDecision, Reservation, RunHeader, Store,
};
use rusqlite::Connection;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Barrier;
use std::thread;
use tempfile::tempdir;

fn header() -> RunHeader {
    RunHeader {
        pin_digest: "fixture-pin".into(),
        bytes: b"header".to_vec(),
    }
}

fn frame() -> FrameKey {
    FrameKey::new("fk1:dev_loop/revise@3/approve").unwrap()
}

fn decision() -> PendingDecision {
    PendingDecision {
        key: DecisionKey {
            run_id: "run-1".into(),
            frame: frame(),
            step_id: "approve".into(),
            nonce: "nonce-1".into(),
        },
        expires_at_ms: 500,
        consuming_choice: "open_pr".into(),
        consumer: ConsumerBinding {
            op_id: "@af/git@1.open_pr@1".into(),
            args_jcs: br#"{"base_sha":"abc","pr_body":"approved text"}"#.to_vec(),
        },
    }
}

fn receipt(decision: &PendingDecision) -> DecisionReceipt {
    DecisionReceipt {
        receipt_id: "receipt-1".into(),
        decision: decision.key.clone(),
        pin_digest: header().pin_digest,
        expires_at_ms: decision.expires_at_ms,
        choice: decision.consuming_choice.clone(),
        consumer: decision.consumer.clone(),
    }
}

fn effect() -> EffectRequest {
    EffectRequest {
        key: EffectKey {
            authority_instance_id: "authority-1".into(),
            effect_id: "effect-1".into(),
        },
        run_id: "run-1".into(),
        frame: FrameKey::new("fk1:dev_loop/revise@3/open").unwrap(),
        idempotency_key: "idem-1".into(),
        consumer: decision().consumer,
    }
}

#[test]
fn private_store_replays_exact_run_and_structural_checkpoints() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(matches!(Store::create(&path), Err(Error::AlreadyExists)));
    assert!(FrameKey::new("dev_loop/revise@3").is_err());
    assert!(FrameKey::new("fk1:").is_err());
    store.record_run("run-1", &header()).unwrap();
    store.record_run("run-1", &header()).unwrap();
    store.record_run("run-2", &header()).unwrap();
    let mut changed = header();
    changed.pin_digest = "other-pin".into();
    assert!(matches!(
        store.record_run("run-1", &changed),
        Err(Error::Conflict(_))
    ));
    store
        .record_checkpoint("run-1", &frame(), b"first")
        .unwrap();
    store
        .record_checkpoint("run-1", &frame(), b"first")
        .unwrap();
    store
        .record_checkpoint("run-2", &frame(), b"second")
        .unwrap();
    assert!(matches!(
        store.record_checkpoint("run-1", &frame(), b"changed"),
        Err(Error::Conflict(_))
    ));
    assert!(
        store
            .record_checkpoint("missing", &frame(), b"no run")
            .is_err()
    );
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.run("run-1").unwrap(), Some(header()));
    assert_eq!(
        store.checkpoint("run-1", &frame()).unwrap().as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(
        store.checkpoint("run-2", &frame()).unwrap().as_deref(),
        Some(&b"second"[..])
    );
    assert_eq!(store.checkpoint("missing", &frame()).unwrap(), None);
}

#[test]
fn refusal_preserves_main_and_wal_bytes() {
    let dir = tempdir().unwrap();
    for version in [18, 20] {
        let path = dir.path().join(format!("foreign-{version}.sqlite"));
        let wal = path.with_file_name(format!("foreign-{version}.sqlite-wal"));
        let legacy = Connection::open(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // The second case has AFL header markers and must still fail schema admission.
        legacy.pragma_update(None, "user_version", version).unwrap();
        if version == 20 {
            legacy
                .pragma_update(None, "application_id", i32::from_be_bytes(*b"AFL\0"))
                .unwrap();
        }
        legacy.pragma_update(None, "journal_mode", "WAL").unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE legacy (message TEXT); INSERT INTO legacy VALUES ('only in WAL');",
            )
            .unwrap();
        let before = [fs::read(&path).unwrap(), fs::read(&wal).unwrap()];
        assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
        assert!(matches!(Store::create(&path), Err(Error::AlreadyExists)));
        assert_eq!([fs::read(&path).unwrap(), fs::read(&wal).unwrap()], before);
        let message: String = legacy
            .query_row("SELECT message FROM legacy", [], |row| row.get(0))
            .unwrap();
        assert_eq!(message, "only in WAL");
    }

    let malformed = dir.path().join("malformed.sqlite");
    fs::write(&malformed, b"truncated SQLite").unwrap();
    assert!(matches!(Store::open(&malformed), Err(Error::Unrecognized)));
    assert_eq!(fs::read(&malformed).unwrap(), b"truncated SQLite");
}

#[test]
fn concurrent_create_publishes_one_store_after_an_abandoned_stage() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let abandoned = dir.path().join(".afl-store-abandoned");
    fs::write(&abandoned, b"partial initialization").unwrap();
    assert!(
        matches!(Store::open(&path), Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound)
    );
    let barrier = Barrier::new(2);
    let won = thread::scope(|scope| {
        let contenders: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    match Store::create(&path) {
                        Ok(mut store) => {
                            store.record_run("run-1", &header()).unwrap();
                            true
                        }
                        Err(Error::AlreadyExists) => false,
                        Err(err) => panic!("{err}"),
                    }
                })
            })
            .collect();
        // Join both before reopening so the test observes their durable outcomes.
        contenders
            .into_iter()
            .map(|contender| contender.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(won.into_iter().filter(|result| *result).count(), 1);
    assert_eq!(
        Store::open(&path).unwrap().run("run-1").unwrap(),
        Some(header())
    );
    assert_eq!(fs::read(abandoned).unwrap(), b"partial initialization");
}

#[test]
fn receipt_rejects_changed_arguments_and_stale_decisions_without_reserving() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let pending = decision();
    let original_receipt = receipt(&pending);
    let request = effect();
    store.record_pending_decision(&pending).unwrap();

    let mut changed = request.clone();
    changed.consumer.args_jcs = br#"{"base_sha":"xyz","pr_body":"different text"}"#.to_vec();
    assert!(matches!(
        store.consume_and_reserve(&original_receipt, &changed, 400),
        Err(Error::BindingMismatch)
    ));
    let mut rejected = original_receipt.clone();
    rejected.choice = "reject".into();
    assert!(matches!(
        store.consume_and_reserve(&rejected, &request, 400),
        Err(Error::BindingMismatch)
    ));
    assert!(matches!(
        store.consume_and_reserve(&original_receipt, &request, 500),
        Err(Error::StaleDecision)
    ));
    let other = Store::open(&path).unwrap();
    assert_eq!(other.effect(&request.key).unwrap(), None);
    assert_eq!(
        other.decision(&pending.key).unwrap(),
        Some((pending.clone(), DecisionStatus::Pending))
    );

    let mut replacement = pending.clone();
    replacement.key.nonce = "nonce-2".into();
    assert!(matches!(
        store.record_pending_decision(&replacement),
        Err(Error::Conflict(_))
    ));
    store.revoke_decision(&pending.key).unwrap();
    store.record_pending_decision(&replacement).unwrap();
    store.record_pending_decision(&pending).unwrap();
    assert!(matches!(
        store.consume_and_reserve(&original_receipt, &request, 400),
        Err(Error::StaleDecision)
    ));
    assert_eq!(other.effect(&request.key).unwrap(), None);
    assert_eq!(
        store
            .consume_and_reserve(&receipt(&replacement), &request, 400)
            .unwrap(),
        Reservation::Send,
    );
}

#[test]
fn reservation_and_completion_replay_without_second_send() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let pending = decision();
    let signed = receipt(&pending);
    let request = effect();
    store.record_pending_decision(&pending).unwrap();
    assert_eq!(
        store.consume_and_reserve(&signed, &request, 400).unwrap(),
        Reservation::Send
    );
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.decision(&pending.key).unwrap(),
        Some((
            pending,
            DecisionStatus::Consumed {
                receipt_id: signed.receipt_id.clone(),
                effect: request.key.clone()
            }
        )),
    );
    assert_eq!(
        store.consume_and_reserve(&signed, &request, 900).unwrap(),
        Reservation::Replay(EffectState::Reserved),
    );
    assert!(matches!(
        store.reserve_effect(&request),
        Err(Error::Conflict(_))
    ));
    let mut divergent = request.clone();
    divergent.idempotency_key = "different".into();
    assert!(matches!(
        store.consume_and_reserve(&signed, &divergent, 400),
        Err(Error::Conflict(_))
    ));
    divergent.key.effect_id = "other-effect".into();
    assert!(matches!(
        store.consume_and_reserve(&signed, &divergent, 400),
        Err(Error::ReceiptUsed)
    ));
    assert_eq!(store.effect(&divergent.key).unwrap(), None);
    assert!(matches!(
        store.record_reconciliation(&divergent, &EffectState::Absent),
        Err(Error::Missing(_))
    ));

    store
        .record_reconciliation(&request, &EffectState::Absent)
        .unwrap();
    assert_eq!(
        store.consume_and_reserve(&signed, &request, 900).unwrap(),
        Reservation::Replay(EffectState::Absent),
    );
    assert!(matches!(
        store.record_reconciliation(&request, &EffectState::Ambiguous),
        Err(Error::Conflict(_))
    ));
    let result = EffectState::Completed(b"remote-result".to_vec());
    store.record_reconciliation(&request, &result).unwrap();
    store.record_reconciliation(&request, &result).unwrap();
    assert!(matches!(
        store.record_reconciliation(&request, &EffectState::Completed(b"changed".to_vec())),
        Err(Error::Conflict(_))
    ));
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.consume_and_reserve(&signed, &request, 900).unwrap(),
        Reservation::Replay(result.clone()),
    );
    assert_eq!(store.effect(&request.key).unwrap(), Some((request, result)));
}

#[test]
fn concurrent_identical_and_divergent_consumers_share_one_permission() {
    for divergent in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let mut store = Store::create(&path).unwrap();
        store.record_run("run-1", &header()).unwrap();
        let pending = decision();
        let signed = receipt(&pending);
        let first = effect();
        let mut second = first.clone();
        if divergent {
            second.key.effect_id = "effect-2".into();
            second.idempotency_key = "idem-2".into();
        }
        store.record_pending_decision(&pending).unwrap();
        let barrier = Barrier::new(2);

        let run = |request: &EffectRequest| {
            let mut handle = Store::open(&path);
            barrier.wait();
            handle
                .as_mut()
                .unwrap()
                .consume_and_reserve(&signed, request, 400)
        };
        let results = thread::scope(|scope| {
            let left = scope.spawn(|| run(&first));
            let right = scope.spawn(|| run(&second));
            [left.join().unwrap(), right.join().unwrap()]
        });
        let is_send = |result: &Result<Reservation, Error>| matches!(result, Ok(Reservation::Send));
        assert_eq!(results.iter().filter(|result| is_send(result)).count(), 1);
        let loser = usize::from(is_send(&results[0]));
        if divergent {
            assert!(matches!(results[loser], Err(Error::ReceiptUsed)));
            let loser = [&first, &second][loser];
            assert_eq!(store.effect(&loser.key).unwrap(), None);
        } else {
            assert!(matches!(
                results[loser],
                Ok(Reservation::Replay(EffectState::Reserved))
            ));
        }
    }
}

#[test]
fn effect_keys_dedupe_within_authority_even_without_receipts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let request = effect();
    assert_eq!(store.reserve_effect(&request).unwrap(), Reservation::Send);
    let mut duplicate = request.clone();
    duplicate.key.effect_id = "new-effect".into();
    assert!(matches!(
        store.reserve_effect(&duplicate),
        Err(Error::Conflict(_))
    ));
    assert_eq!(store.effect(&duplicate.key).unwrap(), None);
    duplicate.key.authority_instance_id = "new-authority".into();
    assert_eq!(store.reserve_effect(&duplicate).unwrap(), Reservation::Send);
    let mut divergent = duplicate.clone();
    divergent.idempotency_key = "changed".into();
    assert!(matches!(
        store.record_reconciliation(&divergent, &EffectState::Ambiguous),
        Err(Error::Conflict(_))
    ));
    store
        .record_reconciliation(&duplicate, &EffectState::Ambiguous)
        .unwrap();
    assert_eq!(
        store.reserve_effect(&duplicate).unwrap(),
        Reservation::Replay(EffectState::Ambiguous)
    );
}

#[test]
fn receipt_identity_is_single_use_across_decision_instances() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut first = Store::create(&path).unwrap();
    first.record_run("run-1", &header()).unwrap();
    let pending = decision();
    first.record_pending_decision(&pending).unwrap();
    assert_eq!(
        first
            .consume_and_reserve(&receipt(&pending), &effect(), 400)
            .unwrap(),
        Reservation::Send,
    );

    let mut second = Store::open(&path).unwrap();
    let mut other_decision = pending;
    other_decision.key.frame = FrameKey::new("fk1:dev_loop/revise@4/approve").unwrap();
    second.record_pending_decision(&other_decision).unwrap();
    let mut reused = receipt(&other_decision);
    let mut other_effect = effect();
    other_effect.key.effect_id = "effect-2".into();
    other_effect.idempotency_key = "idem-2".into();
    assert!(matches!(
        second.consume_and_reserve(&reused, &other_effect, 400),
        Err(Error::ReceiptUsed)
    ));
    assert_eq!(first.effect(&other_effect.key).unwrap(), None);
    assert_eq!(
        first.decision(&other_decision.key).unwrap(),
        Some((other_decision, DecisionStatus::Pending)),
    );
    reused.receipt_id = "receipt-2".into();
    assert_eq!(
        second
            .consume_and_reserve(&reused, &other_effect, 400)
            .unwrap(),
        Reservation::Send
    );
}
