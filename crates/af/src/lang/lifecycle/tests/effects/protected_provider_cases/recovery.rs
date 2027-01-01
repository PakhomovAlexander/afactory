use super::*;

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
        assert_eq!(
            snapshot.effects[0].state,
            afl_engine::storage::EffectStateKind::Completed
        );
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
    }
    assert!(!dir.join("failed").exists());
    for args in [&["resume", &id][..], verify] {
        assert_eq!(f.checked(args, 1)["code"], "E_INCOMPLETE_EXECUTION");
    }
    assert!(dir.join("failed").is_file());
    assert!(!root.join("issued/job-1").exists());
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    check_usage();
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}
