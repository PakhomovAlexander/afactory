use super::*;

fn claim_run(dir: &Path) -> String {
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    id
}

#[test]
fn corrupt_host_during_reduction_blocks_without_a_terminal_failure() {
    let (f, doc) = prepared();
    f.activate(&doc);
    f.write("control/replacement.toml", "[invalid");
    let output = f
        .protected(RUN)
        .env("AF_TEST_REPLACE_ADMISSION_AT", "reducer")
        .output()
        .unwrap();
    let blocked = Fixture::json_output(RUN, 3, output);
    assert_eq!(blocked["code"], "E_ADMISSION_REQUIRED");
    assert_eq!(blocked["publish"], false);
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let id = claim_run(&dir);
    let store = State(root.join("afl")).store_readonly().unwrap();
    assert!(store.checkpoint(&id, &terminal_frame()).unwrap().is_none());
    assert!(!dir.join("failed").exists());
    assert!(!root.join("issued/job-1").exists());
}

#[test]
fn non_successes_publish_failure_before_the_final_release_check() {
    for (action, status) in [("cancel", "cancelled"), ("escalate", "escalated")] {
        let source = SIMPLE.replace(
            "  let next",
            &format!("  limits {{ max_wall: 2m, max_active_wall: 30s }}\n  require in.count == 2 else {action}(\"private reason\")\n  let next"),
        );
        let (f, doc) = fixture_for(&source, "simple", INPUT);
        f.activate(&doc);
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        host["revoked_principals"] = json!([STARTER]);
        f.write("control/replacement.toml", &toml::to_string(&host).unwrap());
        let output = f
            .protected(RUN)
            .env("AF_TEST_REPLACE_ADMISSION_AT", "terminal")
            .output()
            .unwrap();
        let rejection = Fixture::json_output(RUN, 1, output);
        assert_eq!(rejection["code"], "E_EXECUTION_FAILED");
        let root = f.dir.path().join("control");
        assert!(!root.join("replacement.toml").exists());
        let dir = root.join("records/job-1");
        let id = claim_run(&dir);
        let store = State(root.join("afl")).store_readonly().unwrap();
        let checkpoint = store.checkpoint(&id, &terminal_frame()).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&checkpoint).unwrap()["status"],
            status
        );
        let marker = fs::read_to_string(dir.join("failed")).unwrap();
        assert!(!marker.contains("private reason"));
        assert!(!root.join("issued/job-1").exists());
        for args in [VERIFY, &["status", &id], &["resume", &id]] {
            assert_eq!(f.checked(args, 1)["code"], "E_EXECUTION_FAILED");
        }
    }
}

#[test]
fn noncanonical_result_without_manifest_cannot_resume_or_stay_pending() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let completed = f.checked(RUN, 0);
    let id = completed["run_id"].as_str().unwrap();
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    fs::rename(root.join("issued/job-1"), root.join("withheld")).unwrap();
    fs::rename(dir.join("ready"), root.join("withheld-ready")).unwrap();
    assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
    let path = dir.join("result");
    let mut invalid = fs::read(&path).unwrap();
    invalid.push(b'\n');
    fs::write(&path, &invalid).unwrap();
    for args in [VERIFY, &["status", id], &["resume", id], VERIFY] {
        let rejection = f.checked(args, 1);
        assert_eq!(rejection["code"], "E_INVALID_EXECUTION_PROOF");
        assert_eq!(rejection["publish"], false);
    }
    assert_eq!(fs::read(path).unwrap(), invalid);
    assert!(!dir.join("ready").exists());
    assert!(!root.join("issued/job-1").exists());
}

#[test]
fn stopped_runner_checks_staged_bytes_against_committed_outputs() {
    for result_only in [true, false] {
        let (f, doc) = prepared();
        f.activate(&doc);
        let completed = f.checked(RUN, 0);
        let id = completed["run_id"].as_str().unwrap();
        let root = f.dir.path().join("control");
        let dir = root.join("records/job-1");
        fs::rename(root.join("issued/job-1"), root.join("withheld")).unwrap();
        if result_only {
            fs::rename(dir.join("ready"), root.join("withheld-ready")).unwrap();
            fs::write(dir.join("result"), br#"{"value":999}"#).unwrap();
        } else {
            let mut ready = fs::read(dir.join("ready")).unwrap();
            ready.push(b'\n');
            fs::write(dir.join("ready"), ready).unwrap();
        }
        for args in [VERIFY, &["resume", id], VERIFY] {
            assert_eq!(f.checked(args, 1)["code"], "E_INVALID_EXECUTION_PROOF");
        }
        assert!(!root.join("issued/job-1").exists());
    }
}
