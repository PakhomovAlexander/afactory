use super::*;
use afl_engine::{
    storage::{EffectKey, EffectState},
    subrun::{SUBRUN_OP_ID, derive_child_run_id},
};
use std::time::{Duration, Instant};

const START: i64 = 1_800_000_000_000;
const SLEW: u32 = 100500;
const UTC_ERROR: i64 = 25;
const ACTIVE: i64 = 30_000;
const TITLE: &str = "Read-only connector answered";

fn pin_parent(
    f: &Fixture,
    file: &str,
    target: &str,
    pin: &str,
    grant: &str,
    nested: bool,
) -> String {
    let depth = if nested {
        "child_max_subrun_depth: 1,"
    } else {
        ""
    };
    f.pin_source(file, &format!(r#"afl 1
import "@std/control@1" as control
workflow gated {{
  limits {{ max_wall: 3m, max_active_wall: 30s, max_subrun_depth: 2 }}
  step child = call control.spawn_subrun@1(
    target: "{target}", pin_digest: "{pin}", authority_ops: [{grant}], {depth}
    child_max_active_wall: 12s, child_max_wall: 55s,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  step confirm = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1m, bind: [child.outputs_digest])
  outputs {{ status: child.status }}
}}
"#), true)
}

fn setup(uncertain: bool, tokens: u64) -> (Fixture, String, String, String) {
    let mut f = Fixture::new();
    f.fixed_clock = true;
    f.utc_ms = Some(START);
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["packages"]["@std/control@1"]["allowed_ops"] =
        toml::Value::try_from(json!(["decide", "spawn_subrun"])).unwrap();
    for (workflow, operations) in [
        (
            "gated",
            json!([SUBRUN_OP_ID, READ, "@std/control@1.decide@1"]),
        ),
        ("unavailable", json!([SUBRUN_OP_ID, READ])),
        ("simple", json!([READ])),
    ] {
        trust["workflows"][workflow]["allowed_ops"] = toml::Value::try_from(operations).unwrap();
    }
    f.sign_trust(&toml::to_string(&trust).unwrap());
    f.write(
        "env.toml",
        &format!("schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = {SLEW}\n"),
    );
    f.write("policy.toml", "schema = \"afl/policy@9\"\n");
    f.write("inputs.json", "{}");

    f.write(
        "connector.c",
        include_str!("../../../../../tests/fixtures/afl-connector.c"),
    );
    let mut cc = Command::new("cc");
    cc.current_dir(f.dir.path())
        .args(["connector.c", "-o", "worker"]);
    if uncertain {
        cc.arg("-DFIXTURE_AMBIGUOUS_ISSUE");
    }
    assert!(cc.status().unwrap().success());
    let read = descriptor(
        &f,
        READ,
        "read_only",
        &json!({"type":"object"}),
        json!({"type":"object"}),
        json!({"cost_microusd":0, "tokens":tokens}),
    );
    let mut host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    host.push_str(
        &toml::to_string(&json!({
            "execution": {
                "clock": {"max_slew_ppm": SLEW, "utc_error_ms": UTC_ERROR},
                "run_ceiling": {"cost_microusd": 0, "tokens": tokens},
                "connectors": {(READ): read},
            }
        }))
        .unwrap(),
    );
    f.write("host.toml", &host);

    let leaf = f.pin_source(
        "leaf/leaf.afl",
        r#"afl 1
import "@af/github@2" as github
workflow simple {
  limits { max_wall: 10s, max_active_wall: 5s }
  step issue = call github.fetch_issue@2(repo: "local/example", issue_number: 1, timeout: 1s)
  outputs { title: issue.title }
}
"#,
        false,
    );
    let child = f.pin_source(
        "child/child.afl",
        &format!(
            r#"afl 1
import "@std/control@1" as control
workflow unavailable {{
  limits {{ max_wall: 55s, max_active_wall: 12s, max_subrun_depth: 1 }}
  step leaf = call control.spawn_subrun@1(
    target: "simple", pin_digest: "{leaf}", authority_ops: ["{READ}"],
    child_max_active_wall: 5s, child_max_wall: 10s,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ status: leaf.status }}
}}
"#
        ),
        false,
    );
    let nested = pin_parent(
        &f,
        "pipeline.afl",
        "unavailable",
        &child,
        &format!("\"{SUBRUN_OP_ID}\", \"{READ}\""),
        true,
    );
    let direct = pin_parent(
        &f,
        "direct/root.afl",
        "simple",
        &leaf,
        &format!("\"{READ}\""),
        false,
    );
    (f, nested, direct, leaf)
}

fn start(f: &Fixture, pin: &str, code: i32) -> (String, Value) {
    start_as(f, pin, code, STARTER, &f.starter)
}

fn start_as(
    f: &Fixture,
    pin: &str,
    code: i32,
    requester: &str,
    key: &SigningKey,
) -> (String, Value) {
    let (run, args) = prepare_start(f, pin, requester, key);
    (
        run,
        f.json(&args.each_ref().map(String::as_str), code, None),
    )
}

fn prepare_start(
    f: &Fixture,
    pin: &str,
    requester: &str,
    key: &SigningKey,
) -> (String, [String; 10]) {
    let challenge = f.json(
        &[
            "auth-challenge",
            pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            requester,
        ],
        0,
        None,
    );
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let binding: Value = serde_json::from_str(preimage).unwrap();
    let run = binding["run"]["run_id"].as_str().unwrap().to_owned();
    let proof = sign(key, preimage.as_bytes());
    let mut args = Fixture::signed_args(pin, &challenge, &proof);
    args[5] = requester;
    (run, args.map(str::to_owned))
}

fn handoff(parent: &str, frame: &str) -> EffectKey {
    EffectKey {
        authority_instance_id: "afl/local-subrun@1".into(),
        effect_id: derive_child_run_id(parent, &FrameKey::new(frame).unwrap()).unwrap(),
    }
}

fn observed_issue() -> EffectState {
    EffectState::Completed(
        serde_json::to_vec(&json!({
            "author": APPROVER, "editors": [APPROVER], "title": TITLE,
            "requirements_ref": format!("artifact:{}@text/markdown:1", digest(b"observed issue")),
        }))
        .unwrap(),
    )
}

fn read_key(path: &Path, leaf: &EffectKey) -> EffectKey {
    let db = rusqlite::Connection::open(path).unwrap();
    db.query_row(
        "SELECT authority_id, effect_id FROM effects WHERE run_id = ?1 AND op_id = ?2",
        (&leaf.effect_id, READ),
        |row| {
            Ok(EffectKey {
                authority_instance_id: row.get(0)?,
                effect_id: row.get(1)?,
            })
        },
    )
    .unwrap()
}

fn confinement() -> bool {
    let available = can_confine();
    assert!(available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
    available
}

#[test]
fn installed_subrun_status_survives_pre_admission_cleanup_and_expiry() {
    for (elapsed, cancel_parent, root_exit, reason) in [
        (500, true, 3, "parent deadline or cancellation"),
        (1_001, false, 0, "child deadline"),
    ] {
        let (mut f, _, _, _) = setup(false, 0);
        let probe = pin_probe(&f);
        let (run, started) = start(&f, &probe, 0);
        let child = handoff(&run, "fk1:probe");
        let id = child.effect_id.as_str();
        assert_eq!(started["outputs"]["child"], id);
        let path = f.dir.path().join("state/afl/runs.sqlite");
        let store = Store::open(&path).unwrap();
        let child_pin = store.run(id).unwrap().unwrap().pin_digest;
        drop(store);

        // Restore the exact interruption point after reservation using the real handoff.
        let mut db = rusqlite::Connection::open(&path).unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(
            tx.execute(
                "UPDATE effects SET state = 'reserved', result = NULL
                 WHERE authority_id = ?1 AND effect_id = ?2 AND state = 'completed'",
                (&child.authority_instance_id, id),
            )
            .unwrap(),
            1
        );
        tx.execute(
            "DELETE FROM checkpoints WHERE run_id IN (?1, ?2)",
            (&run, id),
        )
        .unwrap();
        tx.execute("DELETE FROM run_clocks WHERE run_id = ?1", [id])
            .unwrap();
        assert_eq!(
            tx.execute("DELETE FROM runs WHERE run_id = ?1", [id])
                .unwrap(),
            1
        );
        tx.commit().unwrap();
        drop(db);

        let store = Store::open(&path).unwrap();
        let (request, state) = store.effect(&child).unwrap().unwrap();
        assert_eq!(state, EffectState::Reserved);
        assert!(store.run(id).unwrap().is_none());
        let pending = approval::recorded_run(&store, id).unwrap();
        assert_eq!(pending.run_id, id);
        assert_eq!(pending.pin_digest, child_pin);
        assert_eq!(pending.workflow, "publish");
        assert_eq!(approval::recorded_root_id(&store, id).unwrap(), run);

        // Inject the inconsistent checkpoint after Store admission so the status
        // resolver must enforce admission independently of the foreign key check.
        let db = rusqlite::Connection::open(&path).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        let forged = serde_json::to_vec(&json!({
            "schema": TERMINAL_SCHEMA,
            "run_id": id,
            "pin_digest": child_pin,
            "status": "succeeded",
            "outputs": {"value": 1},
        }))
        .unwrap();
        let frame = terminal_frame();
        assert_eq!(
            db.execute(
                "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
                (id, frame.as_str(), &forged),
            )
            .unwrap(),
            1
        );
        assert!(store.run(id).unwrap().is_none());
        assert_eq!(store.checkpoint(id, &frame).unwrap(), Some(forged));
        let terminal_status =
            terminal(&store, &pending).unwrap_or_else(|err| panic!("{}", err.message));
        assert!(
            terminal_status.is_none(),
            "unadmitted child reported a terminal status"
        );
        assert_eq!(
            db.execute("DELETE FROM checkpoints WHERE run_id = ?1", [id])
                .unwrap(),
            1
        );
        drop(db);
        drop(store);
        let status = f.json(&["status", id], 0, None);
        assert_eq!(status["status"], "running");
        assert_eq!(status["run_id"], id);
        assert_eq!(status["pin_digest"], child_pin);
        assert_eq!(f.json(&["wait", id], 0, None), status);
        let root_utc = || -> i64 {
            rusqlite::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT utc_upper_ms FROM run_clocks WHERE run_id = ?1",
                    [&run],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let before = root_utc();
        f.utc_ms = Some(START + 250);
        f.json(&["resume", id], 3, None);
        assert_eq!(root_utc(), before);
        let store = Store::open(&path).unwrap();
        assert!(store.run(id).unwrap().is_none());
        assert_eq!(
            store.effect(&child).unwrap(),
            Some((request.clone(), EffectState::Reserved))
        );
        drop(store);

        f.utc_ms = Some(START + elapsed);
        f.cancelled = cancel_parent;
        let result = f.json(&["resume", &run], root_exit, None);
        let store = Store::open(&path).unwrap();
        let (saved, state) = store.effect(&child).unwrap().unwrap();
        assert_eq!(saved, request);
        let EffectState::Completed(bytes) = &state else {
            panic!("expected a settled handoff")
        };
        let completion: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(completion["settled_at_ms"], START + elapsed + UTC_ERROR);
        assert_eq!(approval::recorded_run(&store, id).unwrap(), pending);
        assert_eq!(approval::recorded_root_id(&store, id).unwrap(), run);
        assert!(store.run(id).unwrap().is_none());
        drop(store);
        let status = f.json(&["status", id], 0, None);
        assert_eq!(status["status"], "cancelled");
        assert_eq!(status["reason"], reason);
        assert_eq!(status["pin_digest"], child_pin);
        assert_eq!(f.json(&["resume", &run], root_exit, None), result);
        assert_eq!(f.json(&["wait", id], 0, None), status);
        let store = Store::open(&path).unwrap();
        assert!(store.run(id).unwrap().is_none());
        assert_eq!(store.effect(&child).unwrap(), Some((request, state)));
    }
}

#[test]
fn installed_subruns_bind_only_delegated_child_reads() {
    let (f, nested, direct, leaf_pin) = setup(false, 0);
    let confined = confinement();
    let code = if confined { 0 } else { 3 };
    let path = f.dir.path().join("state/afl/runs.sqlite");
    for (pin, is_nested) in [(&direct, false), (&nested, true)] {
        let (run, started) = start(&f, pin, code);
        let child = handoff(&run, "fk1:child");
        let leaf = if is_nested {
            handoff(&child.effect_id, "fk1:leaf")
        } else {
            child
        };
        if !confined {
            assert!(
                started["error"]
                    .as_str()
                    .unwrap()
                    .contains("ConfinementUnavailable")
            );
            let mut store = Store::open(&path).unwrap();
            let (request, state) = store.effect(&read_key(&path, &leaf)).unwrap().unwrap();
            assert_eq!(state, EffectState::Ambiguous);
            store
                .record_reconciliation(&request, &observed_issue())
                .unwrap();
            drop(store);
            assert_eq!(
                f.json(&["resume", &leaf.effect_id], 0, None)["outputs"],
                json!({"title": TITLE})
            );
        }
        let status = f.json(&["status", &leaf.effect_id], 0, None);
        assert_eq!(status["pin_digest"], leaf_pin);
        assert_eq!(status["outputs"], json!({"title": TITLE}));
        assert_eq!(f.json(&["resume", &leaf.effect_id], 0, None), status);
    }

    let no_grant = pin_parent(&f, "denied/root.afl", "simple", &leaf_pin, "", false);
    let (_, rejection) = start(&f, &no_grant, 1);
    assert!(
        rejection["reason"]
            .as_str()
            .unwrap()
            .contains("attenuated subrun authority")
    );

    let (f, _, paid, _) = setup(false, 1);
    let (_, rejection) = start(&f, &paid, 1);
    assert!(
        rejection["reason"]
            .as_str()
            .unwrap()
            .contains("attenuated subrun authority")
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cleanup {
    Cancellation,
    ParentExpiry,
    ChildExpiry,
    Revocation,
}

#[test]
fn installed_subrun_ambiguity_survives_cleanup_and_reconciliation() {
    for mode in [
        Cleanup::Cancellation,
        Cleanup::ParentExpiry,
        Cleanup::ChildExpiry,
        Cleanup::Revocation,
    ] {
        for attemptless in [false, true] {
            ambiguity_case(mode, attemptless);
        }
    }
}

fn ambiguity_case(mode: Cleanup, attemptless: bool) {
    let confined = confinement();
    let (mut f, nested, _, _) = setup(true, 0);
    let path = f.dir.path().join("state/afl/runs.sqlite");
    let probe = pin_probe(&f);
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    let alternate_host = host.replace(
        &format!(r#""{}" = "{STARTER}""#, nix::unistd::geteuid().as_raw()),
        &format!(r#""{}" = "{APPROVER}""#, nix::unistd::geteuid().as_raw()),
    );
    let (run, args) = prepare_start(&f, &nested, STARTER, &f.starter);

    // The signed origin precedes the first durable handoff by two seconds.
    f.utc_ms = Some(START + 2_000);
    let trace = f.dir.path().join("subrun-connector-trace");
    fs::create_dir(&trace).unwrap();
    f.write("subrun-connector-trace/hold", "");
    let args = args.each_ref().map(String::as_str);
    let mut process = f.spawn(&args, false, false);
    let expires = Instant::now() + Duration::from_secs(30);
    let receipt = loop {
        if let Ok(receipt) = fs::read_to_string(trace.join("receipts"))
            && receipt.ends_with('\n')
        {
            break receipt;
        }
        assert!(
            Instant::now() < expires,
            "connector did not report its outcome"
        );
        assert!(
            process.try_wait().unwrap().is_none(),
            "original CLI exited before reporting"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let child = handoff(&run, "fk1:child");
    let leaf = handoff(&child.effect_id, "fk1:leaf");
    let key = read_key(&path, &leaf);
    // A separate CLI process tests the Store-wide execution lease. The
    // engine lifecycle regression exercises the original coordinator itself.
    let (probe_run, busy) = if mode == Cleanup::Revocation {
        f.write("host.toml", &alternate_host);
        let result = start_as(&f, &probe, 3, APPROVER, &f.approver);
        f.write("host.toml", &host);
        result
    } else {
        start(&f, &probe, 3)
    };
    assert!(busy["error"].as_str().unwrap().contains("subrun capacity"));
    assert!(
        Store::open(&path)
            .unwrap()
            .effect(&handoff(&probe_run, "fk1:probe"))
            .unwrap()
            .is_none()
    );
    fs::remove_file(trace.join("hold")).unwrap();
    let unknown = Fixture::json_output(&args, 3, process.wait_with_output().unwrap());
    let reason = unknown["error"].as_str().unwrap();
    assert!(reason.contains("AFL dispatch at fk1:issue has no confirmed outcome"));
    assert!(
        reason.ends_with(if confined {
            "extension error: Delegated issue read received without a result"
        } else {
            "ConfinementUnavailable"
        }),
        "{reason}"
    );
    let delivery = if confined { "received" } else { "unavailable" };
    assert_eq!(
        receipt,
        format!("{delivery} {} {}\n", leaf.effect_id, key.effect_id)
    );
    let store = Store::open(&path).unwrap();
    let (request, state) = store.effect(&key).unwrap().unwrap();
    assert_eq!(state, EffectState::Ambiguous);
    assert_eq!(request.run_id, leaf.effect_id);
    assert_eq!(request.frame, FrameKey::new("fk1:issue").unwrap());
    assert_eq!(request.consumer.op_id, READ);
    let outcome = observed_issue();
    let pending = [&child, &leaf].map(|key| store.effect(key).unwrap().unwrap());
    assert!(pending.iter().all(|entry| entry.1 == EffectState::Reserved));
    let root_header = store.run(&run).unwrap().unwrap();
    let headers = [&child, &leaf].map(|key| store.run(&key.effect_id).unwrap().unwrap());
    let root_handoff: Value = serde_json::from_slice(&pending[0].0.consumer.args_jcs).unwrap();
    assert_eq!(root_handoff["recorded_at_ms"], START + UTC_ERROR + 2_000);
    let root_grant = root_handoff["record"]["authority_ops"].as_array().unwrap();
    assert_eq!(root_grant.len(), 2);
    assert!(root_grant.contains(&json!(SUBRUN_OP_ID)) && root_grant.contains(&json!(READ)));
    let leaf_handoff: Value = serde_json::from_slice(&pending[1].0.consumer.args_jcs).unwrap();
    assert_eq!(leaf_handoff["record"]["authority_ops"], json!([READ]));
    drop(store);
    assert_attempts(&path, &key, &leaf, 1);
    if attemptless {
        // Model an independently retained observation without its local launch
        // bookkeeping. Keep the actual connector receipt and the exact effect.
        let changes = rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "DELETE FROM operation_attempts WHERE authority_id = ?1
                 AND effect_id = ?2 AND run_id = ?3 AND launched = 1
                 AND cost_microusd = 0 AND tokens = 0",
                (&key.authority_instance_id, &key.effect_id, &leaf.effect_id),
            )
            .unwrap();
        assert_eq!(changes, 1);
    }
    let expected_attempts = i64::from(!attemptless);

    let revoke_starter = |policy: &str| {
        policy.replace(
            "revoked_principals = []",
            "revoked_principals = [\"principal:starter\"]",
        )
    };
    let clock = match mode {
        Cleanup::Cancellation => {
            f.cancelled = true;
            START + 4_000
        }
        Cleanup::ParentExpiry => START + 180_000,
        Cleanup::ChildExpiry => START + 35_000,
        Cleanup::Revocation => {
            f.write("host.toml", &revoke_starter(&host));
            START + 4_000
        }
    };
    f.utc_ms = Some(clock);
    let blocked = f.json(&["resume", &run], 3, None);
    let reason = blocked["error"].as_str().unwrap();
    assert!(
        reason.contains(&leaf.effect_id) && reason.contains(&request.key.effect_id),
        "{mode:?}: {reason}"
    );
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.effect(&request.key).unwrap().unwrap(),
        (request.clone(), EffectState::Ambiguous)
    );
    assert_eq!(
        [&child, &leaf].map(|key| store.effect(key).unwrap().unwrap()),
        pending
    );
    assert_attempts(&path, &key, &leaf, expected_attempts);
    store.record_reconciliation(&request, &outcome).unwrap();
    drop(store);

    let code = if mode == Cleanup::ChildExpiry { 0 } else { 3 };
    let settled = f.json(&["resume", &run], code, None);
    let store = Store::open(&path).unwrap();
    let completed = [&child, &leaf].map(|key| store.effect(key).unwrap().unwrap());
    for (index, (saved, state)) in completed.iter().enumerate() {
        assert_eq!(saved, &pending[index].0);
        let EffectState::Completed(bytes) = state else {
            panic!("{mode:?}: pending handoff")
        };
        let value: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(value["outcome"]["child_run_id"], saved.key.effect_id);
        assert_eq!(value["settled_at_ms"], clock + UTC_ERROR);
        let disposition = if index == 0 && mode == Cleanup::ChildExpiry {
            "succeeded"
        } else {
            "cancelled"
        };
        assert_eq!(value["outcome"]["status"], disposition);
    }
    drop(store);
    assert_eq!(f.json(&["resume", &run], code, None), settled);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        [&child, &leaf].map(|key| store.effect(key).unwrap().unwrap()),
        completed
    );
    assert_eq!(
        [&child, &leaf].map(|key| store.run(&key.effect_id).unwrap().unwrap()),
        headers
    );
    assert_eq!(store.run(&run).unwrap().unwrap(), root_header);
    assert_eq!(
        store.effect(&request.key).unwrap().unwrap(),
        (request, outcome)
    );
    drop(store);

    if mode == Cleanup::ChildExpiry {
        // Nested parking exceeded the root active limit, but exactly 28s of
        // active allowance remained at the recorded wake.
        f.utc_ms = Some(clock + ACTIVE - 2_001);
        assert_eq!(f.json(&["resume", &run], 0, None), settled);
        f.utc_ms = Some(clock + ACTIVE - 2_000);
        let boundary = f.json(&["resume", &run], 3, None);
        assert!(boundary["error"].as_str().unwrap().contains("deadline"));
    }
    f.cancelled = false;
    if mode == Cleanup::Revocation {
        f.write("host.toml", &revoke_starter(&alternate_host));
    }
    let admitted = f.json(&["resume", &probe_run], 0, None);
    assert_eq!(admitted["status"], "succeeded");
    assert_eq!(admitted["run_id"], probe_run);
    let probe_child = handoff(&probe_run, "fk1:probe");
    assert_eq!(admitted["outputs"]["child"], probe_child.effect_id);
    assert_eq!(
        f.json(&["status", &probe_child.effect_id], 0, None)["outputs"],
        json!({"value": 1})
    );
    assert_eq!(f.json(&["resume", &probe_run], 0, None), admitted);
    assert_attempts(&path, &key, &leaf, expected_attempts);
    assert_eq!(fs::read_to_string(trace.join("receipts")).unwrap(), receipt);
    eprintln!(
        "{mode:?}, attemptless={attemptless}, confined={confined}: Store lease refused concurrent CLI, cleanup and replay passed, {delivery} receipts=1, original attempts={expected_attempts}"
    );
}

fn assert_attempts(path: &Path, key: &EffectKey, leaf: &EffectKey, expected: i64) {
    let db = rusqlite::Connection::open(path).unwrap();
    let attempts: (i64, i64) = db
        .query_row(
            "SELECT count(*), count(CASE WHEN authority_id = ?1 AND effect_id = ?2 AND run_id = ?3
         AND launched = 1 AND cost_microusd = 0 AND tokens = 0 THEN 1 END) FROM operation_attempts",
            (&key.authority_instance_id, &key.effect_id, &leaf.effect_id),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(attempts, (expected, expected));
}

fn pin_probe(f: &Fixture) -> String {
    let probe_child = f.pin_source(
        "probe_child/child.afl",
        r#"afl 1
workflow publish {
  limits { max_wall: 1s, max_active_wall: 1s }
  outputs { value: 1 }
}
"#,
        false,
    );
    f.pin_source(
        "probe/parent.afl",
        &format!(
            r#"afl 1
import "@std/control@1" as control
workflow gated {{
  limits {{ max_wall: 5m, max_active_wall: 4m }}
  step probe = call control.spawn_subrun@1(
    target: "publish", pin_digest: "{probe_child}",
    child_max_active_wall: 1s, child_max_wall: 1s,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ child: probe.child_run_id }}
}}
"#
        ),
        false,
    )
}
