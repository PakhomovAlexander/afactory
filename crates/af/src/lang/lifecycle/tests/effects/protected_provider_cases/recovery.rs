use super::*;
use afl_engine::storage::{Allowance, EffectKey, EffectStateKind, FrameKey, ProviderStatus};

#[test]
fn owner_death_after_metered_provider_completion_preserves_usage_and_rejects_replay() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let socket = listener.try_clone().unwrap();
    let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(codex_completion())));
    // Interrupt on the provider step's own checkpoint, just after the
    // operation and meter commit and before the workflow terminal record.
    let output = f
        .protected(RUN)
        .env("AF_TEST_AFL_INTERRUPT_AT_COMMIT", "fk1:response")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(86));
    assert!(service.join().unwrap().is_some());
    assert_incomplete(&f, &listener, EffectStateKind::Completed, true);
}

#[test]
fn metered_reply_rejected_by_afl_type_survives_restart_without_redispatch() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    for crash in [true, false] {
        // The connector permits a string, but the pinned ReviewReport
        // requires an integer. The reducer is the first to reject this value.
        let value = json!({"blockers":"seven","summary":"private reply"});
        let (f, listener) = prepared_with("codex-personal", PROVIDER_WORKFLOW, "{}", |f| {
            let mut host: Value =
                toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            let harness = &mut host["execution"]["providers"]["fixture"]["harness"];
            harness["result_schema"]["properties"]["blockers"]["type"] =
                json!(["integer", "string"]);
            af_connector::Operation::new(
                serde_json::from_value(harness["operation"].clone()).unwrap(),
                &harness["result_schema"],
            )
            .unwrap()
            .validate_result(&value)
            .unwrap();
            f.write("host.toml", &toml::to_string(&host).unwrap());
        });
        let socket = listener.try_clone().unwrap();
        let reply = codex_completion_with("fixture-model", value);
        let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(reply)));
        if crash {
            let output = f
                .protected(RUN)
                .env("AF_TEST_INTERRUPT_AFTER_PROVIDER_TERMINAL", "1")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(86));
        } else {
            assert_eq!(f.checked(RUN, 1)["code"], "E_INCOMPLETE_EXECUTION");
        }
        let request = service.join().unwrap().unwrap();
        assert_eq!(
            request["text"]["format"]["schema"]["properties"]["blockers"]["type"],
            json!(["integer", "string"])
        );
        assert_incomplete(&f, &listener, EffectStateKind::Ambiguous, crash);
    }
}

#[test]
fn screened_provider_stream_retains_only_status_and_meter_after_restart() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    // The delta does not contribute to the final output. A clean terminal
    // object after it must still be withheld by the whole-stream screen.
    let delta = json!({"type":"response.output_text.delta","delta":"private reply fixture-bearer"});
    let echoed = codex_completion_with(
        "fixture-model",
        json!({"blockers":7,"summary":"private reply fixture-bearer"}),
    );
    for (reply, crash) in [
        (format!("data: {delta}\n\n{}", codex_completion()), true),
        (
            echoed.replace("fixture-bearer", r"fixture\u002dbearer"),
            false,
        ),
        (echoed, true),
    ] {
        let (f, listener) = prepared("codex-personal");
        let socket = listener.try_clone().unwrap();
        let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(reply)));
        let mut runner = f.protected(RUN);
        if crash {
            runner.env("AF_TEST_INTERRUPT_AFTER_PROVIDER_TERMINAL", "1");
        }
        let output = runner.output().unwrap();
        assert!(service.join().unwrap().is_some());
        let check_private = |bytes: &[u8]| {
            for marker in ["private reply", "fixture-bearer"] {
                assert!(!bytes.windows(marker.len()).any(|w| w == marker.as_bytes()));
            }
        };
        check_private(&output.stdout);
        check_private(&output.stderr);
        if crash {
            assert_eq!(output.status.code(), Some(86));
        } else {
            assert_eq!(
                Fixture::json_output(RUN, 1, output)["code"],
                "E_INCOMPLETE_EXECUTION"
            );
        }
        assert_incomplete(&f, &listener, EffectStateKind::Ambiguous, crash);
        let root = f.dir.path().join("control");
        for name in [
            "records/job-1/claim",
            "records/job-1/failed",
            "afl/runs.sqlite",
        ] {
            check_private(&fs::read(root.join(name)).unwrap());
        }
        let wal = root.join("afl/runs.sqlite-wal");
        if wal.exists() {
            check_private(&fs::read(wal).unwrap());
        }
    }
}

fn assert_incomplete(
    f: &Fixture,
    listener: &UnixListener,
    expected_state: EffectStateKind,
    crash: bool,
) {
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    let check_usage = || {
        let state = State(root.join("afl"));
        let store = state.store_readonly().unwrap();
        assert!(store.checkpoint(&id, &terminal_frame()).unwrap().is_none());
        let snapshot = store.inspect_run(&id).unwrap().unwrap();
        assert_eq!(snapshot.effects.len(), 1);
        let effect = &snapshot.effects[0];
        assert_eq!(effect.state, expected_state);
        if expected_state == EffectStateKind::Ambiguous {
            let key = EffectKey {
                authority_instance_id: effect.authority_id.clone(),
                effect_id: effect.effect_id.clone(),
            };
            let usage = Some(Allowance {
                cost_microusd: 148,
                tokens: 52,
            });
            assert_eq!(
                store.provider_terminal(&key).unwrap(),
                Some((ProviderStatus::Completed, usage))
            );
            assert_eq!(store.provider_failure_usage(&key).unwrap(), usage);
            assert!(store.execution_evidence(&id).is_err());
            let frame = FrameKey::new("fk1:response").unwrap();
            assert!(store.checkpoint(&id, &frame).unwrap().is_none());
        }
        let db = rusqlite::Connection::open_with_flags(
            state.store_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let bill: (bool, i64, i64) = db
            .query_row(
                "SELECT usage_reported, tokens, cost_microusd FROM operation_attempts WHERE run_id=?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(bill, (true, 52, 148));
    };
    check_usage();
    let verify = &["execution", "verify", "--job", "job-1"][..];
    for args in [verify, &["status", &id]] {
        let rejection = f.checked(args, 1);
        assert_eq!(rejection["code"], "E_INCOMPLETE_EXECUTION");
        assert_eq!(rejection["publish"], false);
        assert!(!rejection.to_string().contains("private reply"));
    }
    assert_eq!(dir.join("failed").exists(), !crash);
    for args in [&["resume", &id][..], verify] {
        assert_eq!(f.checked(args, 1)["code"], "E_INCOMPLETE_EXECUTION");
    }
    assert!(dir.join("failed").is_file());
    assert!(!dir.join("result").exists());
    assert!(!dir.join("ready").exists());
    assert!(!root.join("issued/job-1").exists());
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    check_usage();
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}
