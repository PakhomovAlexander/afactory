use super::*;

fn claim_run(dir: &Path) -> String {
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    id
}

#[test]
fn restrictive_umask_never_exposes_a_partial_claim_to_concurrent_readers() {
    use std::io::{BufRead, BufReader};
    for point in ["created", "synced", "published"] {
        let (f, doc) = prepared();
        f.activate(&doc);
        let mut runner = f
            .protected(RUN)
            .env("AF_TEST_AFL_CLAIM_UMASK_077", "1")
            .env("AF_TEST_AFL_PAUSE_CLAIM", point)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(runner.stderr.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), point);
        let records = f.dir.path().join("control/records");
        let dir = records.join("job-1");
        let published = point == "published";
        assert_eq!(dir.exists(), published);
        let staged = if published {
            dir.clone()
        } else {
            fs::read_dir(&records)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".claim-")
                })
                .unwrap()
        };
        let mode = fs::metadata(&staged).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, if point == "created" { 0o700 } else { 0o750 });
        if point != "created" {
            let claim = fs::File::open(staged.join("claim")).unwrap();
            assert_eq!(
                fs2::FileExt::try_lock_shared(&claim).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            let id = claim_run(&staged);
            assert_eq!(f.checked(&["status", &id], 3)["code"], "E_PROOF_PENDING");
        }
        assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
        runner.stdin.take().unwrap().write_all(b"1").unwrap();
        let completed = Fixture::json_output(RUN, 0, runner.wait_with_output().unwrap());
        assert_eq!(completed["run_id"], claim_run(&dir));
        assert_eq!(f.checked(VERIFY, 0)["run_id"], completed["run_id"]);
        if !published {
            assert!(!staged.exists());
        }
    }
}

#[test]
fn claim_publication_never_replaces_an_existing_directory() {
    use std::os::unix::fs::MetadataExt;
    for occupied in [false, true] {
        let (f, doc) = prepared();
        f.activate(&doc);
        let root = f.dir.path().join("control");
        let dir = root.join("records/job-1");
        fs::create_dir(&dir).unwrap();
        let original = fs::metadata(&dir).unwrap().ino();
        if occupied {
            fs::write(dir.join("claim"), b"original").unwrap();
        }
        assert_eq!(
            f.checked(RUN, 3)["code"],
            "E_EXECUTION_AUTHORITY_UNAVAILABLE"
        );
        assert_eq!(fs::metadata(&dir).unwrap().ino(), original);
        if occupied {
            assert_eq!(fs::read(dir.join("claim")).unwrap(), b"original");
        } else {
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        }
        assert!(!root.join("afl/runs.sqlite").exists());
        assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    }
}

#[test]
fn invalid_exchange_permissions_leave_admission_and_input_untouched() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let root = f.dir.path().join("control");
    for (name, bad_mode, restored) in [
        ("records", 0o700, 0o750),
        ("records", 0o740, 0o750),
        ("issued", 0o710, 0o750),
        ("issued", 0o770, 0o750),
        ("records/.claims.sqlite", 0o640, 0o600),
    ] {
        let path = root.join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(bad_mode)).unwrap();
        assert_eq!(
            f.checked(RUN, 3)["code"],
            "E_EXECUTION_AUTHORITY_UNAVAILABLE"
        );
        f.assert_unclaimed();
        assert!(!root.join("afl/runs.sqlite").exists());
        assert!(
            !root
                .join("afl")
                .join(format!(
                    "inputs-{}",
                    digest_name(&digest(INPUT.as_bytes())).unwrap()
                ))
                .exists()
        );
        fs::set_permissions(path, fs::Permissions::from_mode(restored)).unwrap();
    }
    assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
}

#[test]
fn exchanged_files_retain_the_service_group_but_private_state_stays_private() {
    use std::os::unix::fs::MetadataExt;
    let (f, doc) = prepared();
    f.activate(&doc);
    let root = f.dir.path().join("control");
    let mode = if cfg!(target_os = "linux") {
        0o2750
    } else {
        0o750
    };
    for name in ["records", "issued"] {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
    let group = fs::metadata(root.join("records")).unwrap().gid();
    for (name, expected) in [
        ("records/job-1", mode),
        ("records/job-1/claim", 0o640),
        ("records/job-1/ready", 0o640),
        ("records/job-1/result", 0o640),
        ("issued/job-1", 0o640),
    ] {
        let meta = fs::metadata(root.join(name)).unwrap();
        assert_eq!(meta.gid(), group, "{name}");
        assert_eq!(meta.mode() & 0o7777, expected, "{name}");
    }
    for (name, expected) in [("records/.claims.sqlite", 0o600), ("execution.key", 0o400)] {
        assert_eq!(
            fs::metadata(root.join(name)).unwrap().mode() & 0o7777,
            expected
        );
    }
    assert_eq!(fs::metadata(root.join("afl")).unwrap().mode() & 0o077, 0);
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
fn signed_noncanonical_results_cannot_be_verified_exported_or_resumed() {
    use afl_engine::execution_receipt::{self, Job};

    let (f, mut doc) = prepared();
    f.activate(&doc);
    let completed = f.checked(RUN, 0);
    let id = completed["run_id"].as_str().unwrap();
    let issued_at = f.checked(VERIFY, 0)["issued_at_ms"].as_i64().unwrap();
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let job: Job = serde_json::from_value(doc["job"].clone()).unwrap();
    // The existing public test vector can reproduce a correctly signed,
    // noncanonical result without going through the repaired issuer.
    let key = SigningKey::from_bytes(&[1; 32]);
    doc["checkpoint_ms"] = json!(issued_at);
    fs::create_dir(root.join("history")).unwrap();
    f.write("control/history/job-1.json", &doc.to_string());
    let mut offline = VERIFY.to_vec();
    offline.extend([
        "--offline",
        "--bundle",
        "control/issued/job-1",
        "--result",
        "control/records/job-1/result",
    ]);
    assert_eq!(f.checked(&offline, 4)["verdict"], "historical");
    let export = &[
        "execution",
        "export",
        "--job",
        "job-1",
        "--out",
        "proof.json",
    ][..];
    for bytes in [&b"{\"value\":4}\n"[..], b"not JSON"] {
        let bundle = execution_receipt::issue(&job, id, vec![], bytes, issued_at, &key).unwrap();
        let ready =
            serde_json::to_vec(&(id, digest(bytes), Vec::<execution_receipt::Effect>::new()))
                .unwrap();
        fs::write(dir.join("result"), bytes).unwrap();
        fs::write(dir.join("ready"), ready).unwrap();
        fs::write(root.join("issued/job-1"), &bundle).unwrap();
        for args in [
            VERIFY,
            &offline,
            export,
            &["status", id],
            &["wait", id],
            &["trace", id],
            &["resume", id],
        ] {
            let rejected = f.checked(args, 1);
            assert_eq!(rejected["code"], "E_INVALID_EXECUTION_PROOF", "{args:?}");
            assert_eq!(rejected["publish"], false);
            assert!(rejected.get("outputs").is_none());
        }
        assert!(!f.dir.path().join("proof.json").exists());
        assert_eq!(fs::read(root.join("issued/job-1")).unwrap(), bundle);
        assert_eq!(fs::read(dir.join("result")).unwrap(), bytes);
    }
}

#[cfg(target_os = "linux")]
fn fill_queue(
    listener: &std::os::unix::net::UnixListener,
    path: &Path,
) -> Vec<rustix::fd::OwnedFd> {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    net::listen(listener, 1).unwrap();
    let address = SocketAddrUnix::new(path).unwrap();
    let mut queued = Vec::new();
    for _ in 0..8 {
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        match net::connect(&fd, &address) {
            Ok(()) => queued.push(fd),
            Err(rustix::io::Errno::AGAIN) if !queued.is_empty() => return queued,
            other => panic!("unexpected listener state: {other:?}"),
        }
    }
    panic!("fixture did not saturate the Unix accept queue");
}

#[test]
fn stalled_issuer_releases_launch_lock_and_resume_seals_the_original_run() {
    use std::{
        os::unix::net::UnixListener,
        time::{Duration, Instant},
    };
    let (f, doc) = prepared();
    f.activate(&doc);
    let sockets = tempfile::tempdir().unwrap();
    let path = sockets.path().join("i");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    // Only stall SEAL. On Linux connect would block before the old read and
    // write timeouts took effect. Elsewhere leave the acknowledgement idle.
    #[cfg(target_os = "linux")]
    let _queued = fill_queue(&listener, &path);
    let mut child = f
        .protected(RUN)
        .env("AF_TEST_SEAL_SOCKET", &path)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("issuer contact held the launch lock beyond its deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let blocked = Fixture::json_output(RUN, 3, child.wait_with_output().unwrap());
    assert_eq!(blocked["code"], "E_EXECUTION_AUTHORITY_UNAVAILABLE");
    assert_eq!(blocked["publish"], false);
    drop(listener);
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let id = claim_run(&dir);
    let claim = fs::File::open(dir.join("claim")).unwrap();
    fs2::FileExt::try_lock_shared(&claim).unwrap();
    drop(claim);
    let state = State(root.join("afl"));
    let terminal = || {
        state
            .store_readonly()
            .unwrap()
            .checkpoint(&id, &terminal_frame())
            .unwrap()
            .unwrap()
    };
    let committed = terminal();
    let ready = fs::read(dir.join("ready")).unwrap();
    assert!(!root.join("issued/job-1").exists());
    assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
    let recovered = f.checked(&["resume", &id], 0);
    assert_eq!(recovered["run_id"], id);
    assert_eq!(recovered["outputs"], json!({"value":4}));
    assert_eq!(f.checked(VERIFY, 0)["run_id"], id);
    assert_eq!(fs::read(dir.join("ready")).unwrap(), ready);
    assert_eq!(terminal(), committed);
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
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
        if result_only {
            fs::rename(root.join("issued/job-1"), root.join("withheld")).unwrap();
            fs::rename(dir.join("ready"), root.join("withheld-ready")).unwrap();
            fs::write(dir.join("result"), br#"{"value":999}"#).unwrap();
        } else {
            let mut ready = fs::read(dir.join("ready")).unwrap();
            ready.push(b'\n');
            fs::write(dir.join("ready"), ready).unwrap();
            for args in [VERIFY, &["status", id], &["resume", id]] {
                assert_eq!(f.checked(args, 1)["code"], "E_INVALID_EXECUTION_PROOF");
            }
            fs::rename(root.join("issued/job-1"), root.join("withheld")).unwrap();
        }
        for args in [VERIFY, &["resume", id], VERIFY] {
            assert_eq!(f.checked(args, 1)["code"], "E_INVALID_EXECUTION_PROOF");
        }
        assert!(!root.join("issued/job-1").exists());
    }
}
