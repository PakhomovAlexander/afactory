use super::{
    ConsumerBinding, DecisionKey, DecisionReceipt, DecisionStatus, EffectKey, EffectRequest,
    EffectState, Error, FrameKey, PendingDecision, Reservation, RunHeader, Store,
};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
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
        signed_bytes: b"test receipt".to_vec(),
        decision: decision.key.clone(),
        pin_digest: header().pin_digest,
        expires_at_ms: decision.expires_at_ms,
        prepared_choice: decision.consuming_choice.clone(),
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
fn commit_observer_reports_transitions_and_ignores_replay_and_refusal() {
    use super::{DecisionChange, RunCommit};

    let dir = tempdir().unwrap();
    let mut store = Store::create(dir.path().join("run.sqlite")).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    store.observe_commits(move |run, event| {
        assert_eq!(run, "run-1");
        let event = match event {
            RunCommit::Admission => "admitted",
            RunCommit::Checkpoint(key) => {
                assert_eq!(key, &frame());
                "checkpoint"
            }
            RunCommit::Barrier(key) => {
                assert_eq!(key, &frame());
                "barrier"
            }
            RunCommit::Decision(key, change) => {
                assert_eq!(key, &decision().key);
                match change {
                    DecisionChange::Pending => "decision pending",
                    DecisionChange::Consumed => "decision consumed",
                    _ => panic!("unexpected decision transition"),
                }
            }
        };
        send.send(event).unwrap();
    });
    store.record_run("run-1", &header()).unwrap();
    store.record_run("run-1", &header()).unwrap();
    assert!(
        store
            .record_checkpoint("missing", &frame(), b"bad")
            .is_err()
    );
    assert_eq!(store.allocate_barrier_epoch("run-1", &frame()).unwrap(), 1);
    assert_eq!(store.allocate_barrier_epoch("run-1", &frame()).unwrap(), 1);
    let decision = decision();
    store
        .record_pending_decision(&decision, b"preimage")
        .unwrap();
    store
        .record_pending_decision(&decision, b"preimage")
        .unwrap();
    assert!(
        store
            .consume_and_reserve(&receipt(&decision), &effect(), 501, None, None)
            .is_err()
    );
    assert_eq!(
        store
            .consume_and_reserve(&receipt(&decision), &effect(), 100, None, None)
            .unwrap(),
        Reservation::Send
    );
    assert!(matches!(
        store
            .consume_and_reserve(&receipt(&decision), &effect(), 100, None, None)
            .unwrap(),
        Reservation::Replay(_)
    ));
    store.record_checkpoint("run-1", &frame(), b"ok").unwrap();
    store.record_checkpoint("run-1", &frame(), b"ok").unwrap();
    assert!(
        store
            .record_checkpoint("run-1", &frame(), b"conflict")
            .is_err()
    );
    let outbox = super::BarrierOutbox::default();
    for checkpoint in [b"next".as_slice(), b"next"] {
        store
            .commit_memory_barrier_with_checkpoint(&outbox, "run-1", &frame(), checkpoint)
            .unwrap();
    }
    assert_eq!(
        receive.try_iter().collect::<Vec<_>>(),
        [
            "admitted",
            "barrier",
            "decision pending",
            "decision consumed",
            "checkpoint",
            "checkpoint"
        ]
    );
}

fn replay_across_spellings(first: &Path, second: &Path) {
    let mut store = Store::create(first).unwrap();
    store.record_run("run-1", &header()).unwrap();
    drop(store);

    let first_metadata = fs::metadata(first).unwrap();
    let second_metadata = fs::metadata(second).unwrap();
    assert_eq!(
        (first_metadata.dev(), first_metadata.ino()),
        (second_metadata.dev(), second_metadata.ino())
    );
    assert_eq!(second_metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        Store::open(second).unwrap().run("run-1").unwrap(),
        Some(header())
    );
}

#[test]
fn store_reopens_via_plain_unix_paths() {
    let dir = tempdir().unwrap();
    let physical = dir.path().canonicalize().unwrap();
    fs::create_dir(physical.join("subdir")).unwrap();
    replay_across_spellings(
        &physical.join("store.sqlite"),
        &physical.join("subdir/../store.sqlite"),
    );
}

#[cfg(target_os = "macos")]
#[test]
fn store_reopens_across_macos_system_aliases() {
    // Production paths are never canonicalized this way. The test uses an
    // OS-provided directory to establish both spellings of the same fixture.
    let output = std::process::Command::new("/usr/bin/getconf")
        .arg("DARWIN_USER_TEMP_DIR")
        .output()
        .unwrap();
    assert!(output.status.success());
    let default = std::str::from_utf8(&output.stdout).unwrap().trim();
    let var = match tempfile::tempdir_in(default) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            // A sealed gate can place writable scratch under the same system alias.
            let scratch = std::env::var_os("AF_CHECK_SCRATCH")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .canonicalize()
                .unwrap();
            assert!(scratch.starts_with("/private/var"), "{error}");
            tempfile::tempdir_in(scratch).unwrap()
        }
        result => result.unwrap(),
    };
    let var_path = var.path().canonicalize().unwrap();
    let tmp = tempfile::tempdir_in("/private/tmp").unwrap();
    for (physical_dir, physical_root, alias_root) in [
        (var_path.as_path(), "/private/var", "/var"),
        (tmp.path(), "/private/tmp", "/tmp"),
    ] {
        let alias_dir =
            Path::new(alias_root).join(physical_dir.strip_prefix(physical_root).unwrap());
        assert_eq!(alias_dir.canonicalize().unwrap(), physical_dir);
        replay_across_spellings(
            &alias_dir.join("alias.sqlite"),
            &physical_dir.join("alias.sqlite"),
        );
        replay_across_spellings(
            &physical_dir.join("physical.sqlite"),
            &alias_dir.join("physical.sqlite"),
        );
        if alias_root == "/var" {
            for spelling in [&alias_dir, physical_dir] {
                let rename = tempfile::tempdir_in(spelling).unwrap();
                verify_live_store_rename(rename.path());
            }
        }
    }
}

#[test]
fn arbitrary_links_cannot_redirect_store_or_sidecar_access() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    drop(Store::create(&path).unwrap());
    let original = fs::read(&path).unwrap();
    let unrelated = dir.path().join("unrelated");
    let absent = dir.path().join("absent");
    fs::write(&unrelated, b"leave these bytes alone").unwrap();

    let redirected = dir.path().join("redirected");
    symlink(dir.path().canonicalize().unwrap(), &redirected).unwrap();
    assert!(Store::open(redirected.join("store.sqlite")).is_err());
    assert!(Store::create(redirected.join("unexpected.sqlite")).is_err());
    assert!(!dir.path().join("unexpected.sqlite").exists());
    let subdir = dir.path().join("subdir");
    fs::create_dir(&subdir).unwrap();
    fs::remove_file(&redirected).unwrap();
    symlink(subdir, &redirected).unwrap();
    assert!(Store::open(redirected.join("../store.sqlite")).is_err());

    let leaf = dir.path().join("leaf.sqlite");
    for target in [&path, &unrelated, &absent] {
        symlink(target, &leaf).unwrap();
        assert!(Store::open(&leaf).is_err());
        assert!(matches!(Store::create(&leaf), Err(Error::AlreadyExists)));
        fs::remove_file(&leaf).unwrap();
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = dir.path().join(format!("store.sqlite{suffix}"));
        let fresh = dir.path().join("fresh.sqlite");
        let fresh_sidecar = dir.path().join(format!("fresh.sqlite{suffix}"));
        for target in [&unrelated, &absent] {
            symlink(target, &sidecar).unwrap();
            symlink(target, &fresh_sidecar).unwrap();
            assert!(Store::open(&path).is_err());
            assert!(matches!(Store::create(&fresh), Err(Error::AlreadyExists)));
            assert!(!fresh.exists());
            assert_eq!(fs::read_link(&sidecar).unwrap(), *target);
            assert_eq!(fs::read_link(&fresh_sidecar).unwrap(), *target);
            fs::remove_file(&sidecar).unwrap();
            fs::remove_file(&fresh_sidecar).unwrap();
        }
    }
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read(&unrelated).unwrap(), b"leave these bytes alone");
    assert!(!absent.exists());
}

#[derive(Debug, PartialEq, Eq)]
struct FileFingerprint {
    device: u64,
    inode: u64,
    mode: u32,
    owner: u32,
    links: u64,
    bytes: Vec<u8>,
}

fn fingerprint(dir: &Path) -> BTreeMap<OsString, FileFingerprint> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let stat = entry.metadata().unwrap();
            (
                entry.file_name(),
                FileFingerprint {
                    device: stat.dev(),
                    inode: stat.ino(),
                    mode: stat.mode(),
                    owner: stat.uid(),
                    links: stat.nlink(),
                    // Reading via a child keeps the fixture from releasing any
                    // POSIX locks held by a live SQLite connection in this process.
                    bytes: {
                        let output = std::process::Command::new("/bin/cat")
                            .arg(entry.path())
                            .output()
                            .unwrap();
                        assert!(output.status.success());
                        output.stdout
                    },
                },
            )
        })
        .collect()
}

#[test]
fn store_refuses_hard_links_and_insecure_file_modes_without_changes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    drop(Store::create(&path).unwrap());
    let unrelated = dir.path().join("unrelated");
    fs::write(&unrelated, b"leave these bytes alone").unwrap();
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o600)).unwrap();

    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = dir.path().join(format!("store.sqlite{suffix}"));
        fs::hard_link(&unrelated, &sidecar).unwrap();
        let before = fingerprint(dir.path());
        assert!(matches!(Store::open(&path), Err(Error::Invalid(_))));
        assert!(
            fingerprint(dir.path()) == before,
            "refusal changed fixture files"
        );
        fs::remove_file(&sidecar).unwrap();

        fs::write(&sidecar, b"existing sidecar").unwrap();
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o644)).unwrap();
        let before = fingerprint(dir.path());
        let expected_uid = format!("uid {}", nix::unistd::geteuid().as_raw());
        let expected_sidecar = fs::canonicalize(&sidecar).unwrap();
        let sidecar_err = Store::open(&path).err().expect("expected NotPrivate");
        assert!(
            matches!(
                &sidecar_err,
                Error::NotPrivate(detail)
                    if detail.contains(&expected_sidecar.display().to_string())
                        && detail.contains(&expected_uid)
                        && detail.contains("0644")
            ),
            "expected exact sidecar path, uid, and mode in NotPrivate: {sidecar_err}"
        );
        assert!(
            fingerprint(dir.path()) == before,
            "refusal changed fixture files"
        );
        fs::remove_file(&sidecar).unwrap();
    }

    let linked = dir.path().join("linked.sqlite");
    fs::hard_link(&path, &linked).unwrap();
    let before = fingerprint(dir.path());
    assert!(matches!(Store::open(&path), Err(Error::Invalid(_))));
    assert!(matches!(Store::open(&linked), Err(Error::Invalid(_))));
    assert!(
        fingerprint(dir.path()) == before,
        "refusal changed fixture files"
    );
    fs::remove_file(&linked).unwrap();

    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let before = fingerprint(dir.path());
    let expected_uid = format!("uid {}", nix::unistd::geteuid().as_raw());
    let expected_main = fs::canonicalize(&path).unwrap();
    let err = Store::open(&path).err().expect("expected NotPrivate");
    assert!(
        matches!(
            &err,
            Error::NotPrivate(detail)
                if detail.contains(&expected_main.display().to_string())
                    && detail.contains(&expected_uid)
                    && detail.contains("0640")
        ),
        "expected main path, uid, and mode diagnostic in NotPrivate: {err}"
    );
    assert!(
        fingerprint(dir.path()) == before,
        "refusal changed fixture files"
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut store = Store::open(&path).unwrap();
    // Subrun lease with insecure mode reports complete lease path, uid, and octal mode.
    let lease_file = dir.path().join("store.sqlite-afl-subrun");
    fs::write(&lease_file, b"").unwrap();
    fs::set_permissions(&lease_file, fs::Permissions::from_mode(0o644)).unwrap();
    let expected_lease = fs::canonicalize(&lease_file).unwrap();
    let lease_err = store
        .subrun_execution_lease()
        .expect_err("expected NotPrivate for insecure lease");
    assert!(
        matches!(
            &lease_err,
            Error::NotPrivate(detail)
                if detail.contains(&expected_lease.display().to_string())
                    && detail.contains(&expected_uid)
                    && detail.contains("0644")
        ),
        "expected full lease path, uid, and mode in NotPrivate: {lease_err}"
    );
    fs::remove_file(&lease_file).unwrap();
    store.record_run("run-1", &header()).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let stat = fs::metadata(dir.path().join(format!("store.sqlite{suffix}"))).unwrap();
        assert_eq!(stat.mode() & 0o777, 0o600);
        assert_eq!(stat.uid(), nix::unistd::geteuid().as_raw());
        assert_eq!(stat.nlink(), 1);
    }
}

#[test]
fn store_refuses_a_parent_that_other_users_can_replace_entries_in() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let subdir = dir.path().join("subdir");
    fs::create_dir(&subdir).unwrap();
    drop(Store::create(&path).unwrap());
    let original = fs::read(&path).unwrap();

    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let expected_uid = format!("uid {}", nix::unistd::geteuid().as_raw());
    let expected_dir = fs::canonicalize(dir.path()).unwrap();
    let open_err = Store::open(&path).err().expect("expected NotPrivate");
    assert!(
        matches!(
            &open_err,
            Error::NotPrivate(detail)
                if detail.contains("0777")
                    && detail.contains(&expected_uid)
                    && detail.contains(&expected_dir.display().to_string())
        ),
        "expected path, uid, and mode in NotPrivate: {open_err}"
    );
    let create_err = Store::create(subdir.join("unexpected.sqlite"))
        .err()
        .expect("expected NotPrivate");
    assert!(
        matches!(
            &create_err,
            Error::NotPrivate(detail)
                if detail.contains("0777")
                    && detail.contains(&expected_uid)
                    && detail.contains(&expected_dir.display().to_string())
        ),
        "expected ancestor path, uid, and mode in NotPrivate: {create_err}"
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read_dir(subdir).unwrap().count(), 0);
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
    for version in [18, 20, 21, 22, 24, 25] {
        let path = dir.path().join(format!("foreign-{version}.sqlite"));
        let legacy = Connection::open(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // AFL-marked cases must fail admission, including the current version.
        legacy.pragma_update(None, "user_version", version).unwrap();
        if version >= 20 {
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
        let before = fingerprint(dir.path());
        assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
        assert!(matches!(Store::create(&path), Err(Error::AlreadyExists)));
        assert!(
            fingerprint(dir.path()) == before,
            "refusal changed fixture files"
        );
        let message: String = legacy
            .query_row("SELECT message FROM legacy", [], |row| row.get(0))
            .unwrap();
        assert_eq!(message, "only in WAL");
        drop(legacy);
        for suffix in ["-wal", "-shm"] {
            assert!(
                !dir.path()
                    .join(format!("foreign-{version}.sqlite{suffix}"))
                    .exists()
            );
        }
        let before = fingerprint(dir.path());
        assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
        assert!(
            fingerprint(dir.path()) == before,
            "refusal changed fixture files"
        );
    }

    let malformed = dir.path().join("malformed.sqlite");
    fs::write(&malformed, b"truncated SQLite").unwrap();
    fs::set_permissions(&malformed, fs::Permissions::from_mode(0o600)).unwrap();
    let before = fingerprint(dir.path());
    assert!(matches!(Store::open(&malformed), Err(Error::Unrecognized)));
    assert!(
        fingerprint(dir.path()) == before,
        "refusal changed fixture files"
    );
}

#[test]
fn schema_changed_in_uncheckpointed_wal_is_refused_without_changes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    drop(Store::create(&path).unwrap());
    let foreign = Connection::open(&path).unwrap();
    foreign
        .execute("CREATE TABLE unexpected (value TEXT)", [])
        .unwrap();
    let before = fingerprint(dir.path());
    assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
    assert!(
        fingerprint(dir.path()) == before,
        "refusal changed fixture files"
    );
}

#[test]
fn refused_cold_wal_does_not_create_shared_memory() {
    let source = tempdir().unwrap();
    let path = source.path().join("store.sqlite");
    drop(Store::create(&path).unwrap());
    let writer = Connection::open(&path).unwrap();
    writer
        .execute("CREATE TABLE unexpected (value TEXT)", [])
        .unwrap();

    let cold = tempdir().unwrap();
    let reopened_path = cold.path().join("store.sqlite");
    let source_files = fingerprint(source.path());
    for name in ["store.sqlite", "store.sqlite-wal"] {
        write_private(
            &cold.path().join(name),
            &source_files[std::ffi::OsStr::new(name)].bytes,
        );
    }
    let before = fingerprint(cold.path());
    assert!(matches!(
        Store::open(&reopened_path),
        Err(Error::Unrecognized)
    ));
    assert_eq!(fingerprint(cold.path()), before);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn live_store_commits_across_an_ordinary_directory_rename() {
    let dir = tempdir().unwrap();
    verify_live_store_rename(dir.path());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn verify_live_store_rename(dir: &Path) {
    let original = dir.join("original");
    let moved = dir.join("moved");
    fs::create_dir(&original).unwrap();
    let mut store = Store::create(original.join("store.sqlite")).unwrap();
    store.record_run("before", &header()).unwrap();
    assert_eq!(store.run("before").unwrap(), Some(header()));

    fs::rename(&original, &moved).unwrap();
    store.record_run("after", &header()).unwrap();
    drop(store);

    let path = moved.join("store.sqlite");
    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.run("before").unwrap(), Some(header()));
    assert_eq!(reopened.run("after").unwrap(), Some(header()));
    drop(reopened);
    assert!(!original.exists());

    let sqlite = Connection::open(&path).unwrap();
    for (pragma, expected) in [("journal_mode", "wal"), ("integrity_check", "ok")] {
        let value: String = sqlite
            .pragma_query_value(None, pragma, |row| row.get(0))
            .unwrap();
        assert_eq!(value, expected);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn live_store_follows_its_directory_after_rename() {
    let dir = tempdir().unwrap();
    let original = dir.path().join("original");
    let moved = dir.path().join("moved");
    fs::create_dir(&original).unwrap();
    let mut store = Store::create(original.join("store.sqlite")).unwrap();

    fs::rename(&original, &moved).unwrap();
    fs::create_dir(&original).unwrap();
    let mut unrelated = Store::create(original.join("store.sqlite")).unwrap();
    unrelated.record_run("unrelated", &header()).unwrap();
    drop(unrelated);
    fs::write(original.join("store.sqlite-wal"), b"unrelated").unwrap();
    let before = fingerprint(&original);
    store.record_run("run-1", &header()).unwrap();
    let moved_database = moved.join("store.sqlite");
    let mut peer = Store::open(&moved_database).unwrap();
    assert_eq!(peer.run("run-1").unwrap(), Some(header()));
    for suffix in ["", "-wal", "-shm"] {
        let mode = fs::metadata(moved.join(format!("store.sqlite{suffix}")))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    drop(store);
    peer.record_run("run-2", &header()).unwrap();
    drop(peer);
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);

    let reopened = Store::open(moved_database).unwrap();
    assert_eq!(reopened.run("run-1").unwrap(), Some(header()));
    assert_eq!(reopened.run("run-2").unwrap(), Some(header()));
    assert_eq!(fingerprint(&original), before);
}

#[cfg(target_os = "linux")]
#[test]
fn read_only_main_is_refused_while_sqlite_has_a_writable_handle() {
    let fixture = tempdir().unwrap();
    let path = fixture.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("first", &header()).unwrap();
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    // SQLite can retain the closed peer's writable descriptor to preserve locks.
    drop(Store::open(&path).unwrap());
    if nix::unistd::geteuid().is_root() {
        return; // A privileged opener can write despite the file mode.
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    let before = fingerprint(fixture.path());
    assert!(matches!(
        Store::open(&path),
        Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::PermissionDenied
    ));
    assert_eq!(fingerprint(fixture.path()), before);

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut peer = Store::open(&path).unwrap();
    assert_eq!(peer.run("first").unwrap(), Some(header()));
    peer.record_run("second", &header()).unwrap();
    assert_eq!(store.run("second").unwrap(), Some(header()));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires disposable read-only and writable bind aliases; see store-validation.md"]
fn linux_bind_mounts_preserve_store_authority() {
    let writable = std::env::var_os("AFL_TEST_STORE_RW").unwrap();
    let readonly = std::env::var_os("AFL_TEST_STORE_RO").unwrap();
    let second_writable = std::env::var_os("AFL_TEST_STORE_PEER").unwrap();
    assert!(!nix::unistd::geteuid().is_root());
    let fixture = tempfile::tempdir_in(writable).unwrap();
    let name = fixture.path().file_name().unwrap();
    let readonly = Path::new(&readonly).join(name);
    let second_writable = Path::new(&second_writable).join(name);
    let path = fixture.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("first", &header()).unwrap();

    let identity = |dir: &Path| {
        let stat = fs::metadata(dir).unwrap();
        (stat.dev(), stat.ino())
    };
    assert_eq!(identity(fixture.path()), identity(&readonly));
    assert_eq!(identity(fixture.path()), identity(&second_writable));
    let denied = fs::File::create(readonly.join("mount-control")).unwrap_err();
    assert_eq!(denied.raw_os_error(), Some(nix::libc::EROFS));

    let before = fingerprint(fixture.path());
    for result in [
        Store::open(readonly.join("store.sqlite")),
        Store::create(readonly.join("new.sqlite")),
    ] {
        assert!(matches!(
            result,
            Err(Error::Io(err)) if err.raw_os_error() == Some(nix::libc::EROFS)
        ));
    }
    assert_eq!(fingerprint(fixture.path()), before);

    let mut peer = Store::open(second_writable.join("store.sqlite")).unwrap();
    assert_eq!(peer.run("first").unwrap(), Some(header()));
    drop(store);
    peer.record_run("second", &header()).unwrap();
    drop(peer);
    assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 1);
    assert_eq!(
        Store::open(path).unwrap().run("second").unwrap(),
        Some(header())
    );
}

#[test]
fn constructors_and_readers_can_overlap_a_writer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut writer = Store::create(&path).unwrap();
    writer.record_run("first", &header()).unwrap();

    let start = Barrier::new(4);
    thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                start.wait();
                for _ in 0..25 {
                    let reader = Store::open(&path).unwrap();
                    assert_eq!(reader.run("first").unwrap(), Some(header()));
                }
            });
        }
        start.wait();
        for i in 0..100 {
            writer.record_run(&format!("run-{i}"), &header()).unwrap();
        }
    });
    assert_eq!(
        Store::open(&path).unwrap().run("run-99").unwrap(),
        Some(header())
    );
}

#[test]
fn opening_another_handle_preserves_process_owned_database_locks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut writer = Store::create(&path).unwrap();
    writer.record_run("run-1", &header()).unwrap();

    let assert_locked = || {
        // F_GETLK in this process would ignore our own POSIX locks.
        let output = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, sys
with open(sys.argv[1], 'rb+') as db:
    try:
        fcntl.lockf(db, fcntl.LOCK_EX | fcntl.LOCK_NB, 510, 0x40000002)
    except BlockingIOError:
        sys.exit(0)
    sys.exit('SQLite shared lock was missing')",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    assert_locked();
    drop(Store::open(&path).unwrap());
    assert_locked();
    let ro = Store::open_readonly(&path).unwrap();
    assert_eq!(ro.run("run-1").unwrap(), Some(header()));
    assert_locked();
    drop(ro);
    assert_locked();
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
    store
        .record_pending_decision(&pending, b"test preimage")
        .unwrap();

    let mut changed = request.clone();
    changed.consumer.args_jcs = br#"{"base_sha":"xyz","pr_body":"different text"}"#.to_vec();
    assert!(matches!(
        store.consume_and_reserve(&original_receipt, &changed, 400, None, None),
        Err(Error::BindingMismatch)
    ));
    let mut rejected = original_receipt.clone();
    rejected.prepared_choice = "reject".into();
    assert!(matches!(
        store.consume_and_reserve(&rejected, &request, 400, None, None),
        Err(Error::BindingMismatch)
    ));
    assert!(matches!(
        store.consume_and_reserve(&original_receipt, &request, 500, None, None),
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
        store.record_pending_decision(&replacement, b"test preimage"),
        Err(Error::Conflict(_))
    ));
    store.revoke_decision(&pending.key).unwrap();
    store
        .record_pending_decision(&replacement, b"test preimage")
        .unwrap();
    store
        .record_pending_decision(&pending, b"test preimage")
        .unwrap();
    assert!(matches!(
        store.consume_and_reserve(&original_receipt, &request, 400, None, None),
        Err(Error::StaleDecision)
    ));
    assert_eq!(other.effect(&request.key).unwrap(), None);
    assert_eq!(
        store
            .consume_and_reserve(&receipt(&replacement), &request, 400, None, None)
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
    store
        .record_pending_decision(&pending, b"test preimage")
        .unwrap();
    assert_eq!(
        store
            .consume_and_reserve(&signed, &request, 400, None, None)
            .unwrap(),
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
        store
            .consume_and_reserve(&signed, &request, 900, None, None)
            .unwrap(),
        Reservation::Replay(EffectState::Reserved),
    );
    assert!(matches!(
        store.reserve_effect(&request),
        Err(Error::Conflict(_))
    ));
    let mut divergent = request.clone();
    divergent.idempotency_key = "different".into();
    assert!(matches!(
        store.consume_and_reserve(&signed, &divergent, 400, None, None),
        Err(Error::Conflict(_))
    ));
    divergent.key.effect_id = "other-effect".into();
    assert!(matches!(
        store.consume_and_reserve(&signed, &divergent, 400, None, None),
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
        store
            .consume_and_reserve(&signed, &request, 900, None, None)
            .unwrap(),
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
        store
            .consume_and_reserve(&signed, &request, 900, None, None)
            .unwrap(),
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
        store
            .record_pending_decision(&pending, b"test preimage")
            .unwrap();
        let barrier = Barrier::new(2);

        let run = |request: &EffectRequest| {
            let mut handle = Store::open(&path);
            barrier.wait();
            handle
                .as_mut()
                .unwrap()
                .consume_and_reserve(&signed, request, 400, None, None)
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
    let mut request = effect();
    request.consumer.op_id = "@test/read@1".into();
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
    first
        .record_pending_decision(&pending, b"test preimage")
        .unwrap();
    assert_eq!(
        first
            .consume_and_reserve(&receipt(&pending), &effect(), 400, None, None)
            .unwrap(),
        Reservation::Send,
    );

    let mut second = Store::open(&path).unwrap();
    let mut other_decision = pending;
    other_decision.key.frame = FrameKey::new("fk1:dev_loop/revise@4/approve").unwrap();
    second
        .record_pending_decision(&other_decision, b"test preimage")
        .unwrap();
    let mut reused = receipt(&other_decision);
    let mut other_effect = effect();
    other_effect.key.effect_id = "effect-2".into();
    other_effect.idempotency_key = "idem-2".into();
    assert!(matches!(
        second.consume_and_reserve(&reused, &other_effect, 400, None, None),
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
            .consume_and_reserve(&reused, &other_effect, 400, None, None)
            .unwrap(),
        Reservation::Send
    );
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn wal_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-wal");
    name.into()
}

#[test]
fn malformed_wal_is_refused_without_changing_store_entries() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let source = dir.path().join("source.sqlite");
    drop(Store::create(&path).unwrap());
    let mut writer = Store::create(&source).unwrap();
    writer.record_run("committed", &header()).unwrap();
    let valid = fs::read(wal_path(&source)).unwrap();
    drop(writer);
    fs::remove_file(source).unwrap();

    let mut header_checksum = valid.clone();
    header_checksum[24] ^= 1;
    let mut frame_checksum = valid.clone();
    frame_checksum[32 + 16] ^= 1;
    let mut frame_salt = valid;
    frame_salt[32 + 8] ^= 0x80;
    for bytes in [
        &b"foreign"[..],
        &[0; 32],
        &header_checksum,
        &frame_checksum,
        &frame_salt,
    ] {
        write_private(&wal_path(&path), bytes);
        let before = fingerprint(dir.path());
        assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
        assert_eq!(fingerprint(dir.path()), before);
    }
}

#[test]
fn recovery_replays_commits_and_ignores_spills_and_partial_frames() {
    let source_dir = tempdir().unwrap();
    let source = source_dir.path().join("store.sqlite");
    drop(Store::create(&source).unwrap());
    let writer = Connection::open(&source).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT INTO runs (run_id, pin_digest, header) VALUES ('committed', 'fixture-pin', x'686561646572');",
        )
        .unwrap();
    let committed = fs::metadata(wal_path(&source)).unwrap().len() as usize;
    writer
        .execute_batch(
            "PRAGMA cache_size = 4;
             BEGIN IMMEDIATE;
             INSERT INTO runs (run_id, pin_digest, header) VALUES ('unfinished', 'fixture-pin', zeroblob(1048576));",
        )
        .unwrap();
    let mut wal = fs::read(wal_path(&source)).unwrap();
    let page_size = u32::from_be_bytes(wal[8..12].try_into().unwrap()) as usize;
    assert!(wal.len() > committed + (page_size + 24) * 2);
    wal.truncate(committed + page_size + 24 + 113);
    let live = Store::open(&source).unwrap();
    assert_eq!(live.run("committed").unwrap(), Some(header()));
    assert_eq!(live.run("unfinished").unwrap(), None);
    drop(live);
    let snapshot = fingerprint(source_dir.path());
    writer.execute_batch("ROLLBACK").unwrap();

    let crash = tempdir().unwrap();
    let path = crash.path().join("store.sqlite");
    write_private(&path, &snapshot[std::ffi::OsStr::new("store.sqlite")].bytes);
    write_private(&wal_path(&path), &wal);
    let recovered = Store::open(&path).unwrap();
    assert_eq!(recovered.run("committed").unwrap(), Some(header()));
    assert_eq!(recovered.run("unfinished").unwrap(), None);
    drop(recovered);
    assert_eq!(
        Store::open(&path).unwrap().run("committed").unwrap(),
        Some(header())
    );
}

#[test]
fn recovery_accepts_checkpointed_and_reused_wal_storage() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    drop(Store::create(&path).unwrap());
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT INTO runs (run_id, pin_digest, header) VALUES ('first', 'fixture-pin', zeroblob(1048576));
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    assert_eq!(fs::metadata(wal_path(&path)).unwrap().len(), 0);
    assert!(Store::open(&path).unwrap().run("first").unwrap().is_some());

    writer
        .execute_batch(
            "INSERT INTO runs (run_id, pin_digest, header) VALUES ('second', 'fixture-pin', zeroblob(1048576));
             PRAGMA wal_checkpoint(PASSIVE);
             INSERT INTO runs (run_id, pin_digest, header) VALUES ('third', 'fixture-pin', x'686561646572');",
        )
        .unwrap();
    let wal = fs::read(wal_path(&path)).unwrap();
    let frame_size = u32::from_be_bytes(wal[8..12].try_into().unwrap()) as usize + 24;
    assert!(
        wal[32..]
            .chunks_exact(frame_size)
            .any(|frame| frame[8..16] != wal[16..24])
    );
    let store = Store::open(&path).unwrap();
    assert!(store.run("second").unwrap().is_some());
    assert_eq!(store.run("third").unwrap(), Some(header()));
}

#[test]
fn live_large_wal_opens_without_a_writable_temp_directory() {
    fn large_header() -> RunHeader {
        RunHeader {
            bytes: vec![0xa5; 5 * 1024 * 1024],
            ..header()
        }
    }

    const CHILD_STORE: &str = "AFL_TEST_LARGE_WAL_STORE";
    if let Some(path) = std::env::var_os(CHILD_STORE) {
        assert!(
            tempdir().is_err(),
            "the test must deny temporary allocation"
        );
        for _ in 0..3 {
            let reader = Store::open(&path).unwrap();
            assert_eq!(reader.run("large").unwrap(), Some(large_header()));
        }
        return;
    }

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut writer = Store::create(&path).unwrap();
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM runs;")
        .unwrap();
    writer.record_run("large", &large_header()).unwrap();
    assert!(fs::metadata(wal_path(&path)).unwrap().len() > 5 * 1024 * 1024);
    assert!(fs::metadata(&path).unwrap().len() < 256 * 1024);

    let unusable = dir.path().join("file-instead-of-directory");
    fs::write(&unusable, b"").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "storage::tests::live_large_wal_opens_without_a_writable_temp_directory",
        ])
        .env(CHILD_STORE, &path)
        .env("TMPDIR", unusable)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
}

#[test]
fn provider_usage_settles_once_and_ambiguous_attempt_keeps_its_ceiling() {
    use super::{Allowance, AttemptBudget};

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let provider_effect = |id: &str| {
        let mut request = effect();
        request.key.effect_id = id.into();
        request.idempotency_key = id.into();
        request.frame = FrameKey::new(format!("fk1:{id}")).unwrap();
        request.consumer.op_id = "@std/agent@1.run@1".into();
        request
    };
    let first = provider_effect("first");
    let second = provider_effect("second");
    let third = provider_effect("third");
    let budget = AttemptBudget {
        attempt: Allowance {
            cost_microusd: 10,
            tokens: 20,
        },
        run: Allowance {
            cost_microusd: 14,
            tokens: 25,
        },
    };
    assert_eq!(
        store.reserve_operation(&first, budget).unwrap(),
        Reservation::Send
    );
    assert!(store.claim_operation_launch(&first.key, None).unwrap());
    assert!(matches!(
        store.reserve_operation(&second, budget),
        Err(Error::Budget)
    ));
    let receipt = Allowance {
        cost_microusd: 4,
        tokens: 5,
    };
    store
        .complete_operation(&first, b"{}".to_vec(), Some(receipt))
        .unwrap();
    assert!(matches!(
        store.complete_operation(&first, b"{}".to_vec(), Some(receipt)),
        Err(Error::Conflict(_))
    ));
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.reserve_operation(&first, budget).unwrap(),
        Reservation::Replay(EffectState::Completed(b"{}".to_vec())),
    );
    assert!(!store.claim_operation_launch(&first.key, None).unwrap());
    assert_eq!(
        store.reserve_operation(&second, budget).unwrap(),
        Reservation::Send
    );
    assert!(store.claim_operation_launch(&second.key, None).unwrap());
    store.note_unknown(&second.key).unwrap();
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.reserve_operation(&second, budget).unwrap(),
        Reservation::Replay(EffectState::Ambiguous)
    );
    assert!(!store.claim_operation_launch(&second.key, None).unwrap());
    assert!(matches!(
        store.reserve_operation(&third, budget),
        Err(Error::Budget)
    ));
    assert!(store.effect(&third.key).unwrap().is_none());
}

#[test]
fn operation_budget_counts_committed_lineage_once_after_reopen() {
    use super::{Allowance, AttemptBudget, CommitMigrationParams, NewMigrationRow};
    use crate::migration::{RecoveryAction, recover_migration};

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let header = header();
    store.record_run("a", &header).unwrap();
    let budget = |cost_microusd, tokens| AttemptBudget {
        attempt: Allowance {
            cost_microusd,
            tokens,
        },
        run: Allowance {
            cost_microusd: 20,
            tokens: 30,
        },
    };
    let request = |run: &str| {
        let mut request = effect();
        request.run_id = run.into();
        request.key.effect_id = format!("effect-{run}");
        request.idempotency_key = request.key.effect_id.clone();
        request.frame = FrameKey::new(format!("fk1:call-{run}")).unwrap();
        request.consumer.op_id = "@std/agent@1.run@1".into();
        request
    };
    for (source, target, attempt, usage) in [
        (
            "a",
            "b",
            budget(12, 20),
            Some(Allowance {
                cost_microusd: 3,
                tokens: 7,
            }),
        ),
        ("b", "c", budget(8, 10), None),
    ] {
        let effect = request(source);
        assert_eq!(
            store.reserve_operation(&effect, attempt).unwrap(),
            Reservation::Send
        );
        assert!(store.claim_operation_launch(&effect.key, None).unwrap());
        if usage.is_none() {
            store.note_unknown(&effect.key).unwrap();
        }
        // A definite result without observed usage retains its entire reservation.
        store
            .complete_operation(&effect, b"true".to_vec(), usage)
            .unwrap();
        assert!(matches!(
            store.reserve_operation(&effect, attempt).unwrap(),
            Reservation::Replay(_)
        ));
        store
            .record_checkpoint(source, &effect.frame, b"checkpoint")
            .unwrap();

        let row = NewMigrationRow {
            migration_id: format!("migration-{source}"),
            source_run_id: source.into(),
            target_run_id: target.into(),
            old_pin_digest: header.pin_digest.clone(),
            new_pin_digest: header.pin_digest.clone(),
            from_step: "tail".into(),
            fence_owner_id: "owner".into(),
            now_ms: 100,
        };
        let abandoned = store
            .begin_migration_cutover(&NewMigrationRow {
                migration_id: format!("abandoned-{source}"),
                target_run_id: format!("abandoned-target-{source}"),
                ..row.clone()
            })
            .unwrap();
        store
            .abort_migration_cutover(
                &abandoned.migration_id,
                "owner",
                abandoned.fence_epoch,
                "aborted",
                101,
            )
            .unwrap();
        let pending = store.begin_migration_cutover(&row).unwrap();
        let active = store
            .transition_migration_reconciling(&row.migration_id, "owner", pending.fence_epoch, 102)
            .unwrap();
        let copied = store.list_checkpoints(source).unwrap();
        let committed = store
            .commit_migration_cutover(&CommitMigrationParams {
                migration_id: row.migration_id.clone(),
                fence_owner_id: "owner".into(),
                fence_epoch: active.fence_epoch,
                target_header: header.clone(),
                target_challenge: None,
                prefix_checkpoints: copied,
                restored_checkpoints: Vec::new(),
                prefix_obligations: Vec::new(),
                now_ms: 103,
            })
            .unwrap();
        drop(store);
        store = Store::open(&path).unwrap();
        assert_eq!(
            recover_migration(&mut store, &row.migration_id, "repeat", 104).unwrap(),
            RecoveryAction::AlreadyCommitted(committed),
        );
        assert!(store.run(&abandoned.target_run_id).unwrap().is_none());
    }

    let final_effect = request("c");
    for excess in [budget(10, 13), budget(9, 14)] {
        assert!(matches!(
            store.reserve_operation(&final_effect, excess),
            Err(Error::Budget)
        ));
        assert!(store.effect(&final_effect.key).unwrap().is_none());
        assert!(
            !store
                .claim_operation_launch(&final_effect.key, None)
                .unwrap()
        );
    }
    assert_eq!(
        store
            .reserve_operation(&final_effect, budget(9, 13))
            .unwrap(),
        Reservation::Send
    );
    assert!(
        store
            .claim_operation_launch(&final_effect.key, None)
            .unwrap()
    );
    assert!(
        !store
            .claim_operation_launch(&final_effect.key, None)
            .unwrap()
    );
}

#[test]
fn granted_first_launch_checks_expiry_again_after_reserving() {
    use super::{Allowance, AttemptBudget, GrantChargeRequest, GrantRecord};

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let request = effect();
    let grant_frame = frame();
    store
        .record_grant(&GrantRecord {
            run_id: request.run_id.clone(),
            frame: grant_frame.clone(),
            grant_name: "grant".into(),
            authority_json: br#"{"group":"owners","kind":"owner_group"}"#.to_vec(),
            scope_jcs: br#"{"repo":"owner/project"}"#.to_vec(),
            targets_json: br#"["@af/git@1.open_pr@1"]"#.to_vec(),
            max_sends: 1,
            expires_at_ms: 500,
        })
        .unwrap();
    store
        .charge_grant(&GrantChargeRequest {
            key: &request.key,
            run_id: &request.run_id,
            grant_frame: &grant_frame,
            call_frame: &request.frame,
            op_id: &request.consumer.op_id,
            now_ms: 499,
        })
        .unwrap();
    let ceiling = Allowance {
        cost_microusd: 0,
        tokens: 0,
    };
    assert_eq!(
        store
            .reserve_granted_operation(
                &request,
                AttemptBudget {
                    attempt: ceiling,
                    run: ceiling
                }
            )
            .unwrap(),
        Reservation::Send
    );
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert!(matches!(
        store.claim_operation_launch(&request.key, Some(500)),
        Err(Error::GrantExpired)
    ));
    assert!(!store.launch_recorded(&request.key).unwrap());
    assert_eq!(
        store.grant_usage(&request.run_id, &grant_frame).unwrap(),
        Some((1, 1))
    );
}

#[test]
fn rejected_provider_usage_survives_reopen_and_counts_against_run_budget() {
    use super::{Allowance, AttemptBudget};

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let mut request = effect();
    request.consumer.op_id = "@std/agent@1.run@1".into();
    let budget = AttemptBudget {
        attempt: Allowance {
            cost_microusd: 100,
            tokens: 10,
        },
        run: Allowance {
            cost_microusd: 200,
            tokens: 20,
        },
    };
    assert_eq!(
        store.reserve_operation(&request, budget).unwrap(),
        Reservation::Send
    );
    assert!(store.claim_operation_launch(&request.key, None).unwrap());
    let usage = Allowance {
        cost_microusd: 60,
        tokens: 12,
    };
    store.record_provider_failure(&request.key, usage).unwrap();
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.provider_failure_usage(&request.key).unwrap(),
        Some(usage)
    );
    // Replaying the exact same signed failure receipt is idempotent without double-charging.
    store.record_provider_failure(&request.key, usage).unwrap();
    assert_eq!(
        store.provider_failure_usage(&request.key).unwrap(),
        Some(usage)
    );
    // A conflicting failure receipt for the same attempt is rejected.
    let conflicting = Allowance {
        cost_microusd: usage.cost_microusd + 1,
        tokens: usage.tokens,
    };
    assert!(matches!(
        store.record_provider_failure(&request.key, conflicting),
        Err(Error::Conflict(_))
    ));
    assert_eq!(
        store.reserve_operation(&request, budget).unwrap(),
        Reservation::Replay(EffectState::Ambiguous)
    );
    assert!(!store.claim_operation_launch(&request.key, None).unwrap());
    let mut next = request;
    next.key.effect_id = "next".into();
    next.idempotency_key = "next".into();
    next.frame = FrameKey::new("fk1:next").unwrap();
    assert!(matches!(
        store.reserve_operation(&next, budget),
        Err(Error::Budget)
    ));
}

#[test]
fn granted_first_launch_waits_for_migration_abort() {
    use super::{Allowance, AttemptBudget, GrantChargeRequest, GrantRecord};

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    store.record_run("run-1", &header()).unwrap();
    let request = effect();
    let grant_frame = frame();
    store
        .record_grant(&GrantRecord {
            run_id: request.run_id.clone(),
            frame: grant_frame.clone(),
            grant_name: "grant".into(),
            authority_json: br#"{"group":"owners","kind":"owner_group"}"#.to_vec(),
            scope_jcs: br#"{"repo":"owner/project"}"#.to_vec(),
            targets_json: br#"["@af/git@1.open_pr@1"]"#.to_vec(),
            max_sends: 1,
            expires_at_ms: 500,
        })
        .unwrap();
    store
        .charge_grant(&GrantChargeRequest {
            key: &request.key,
            run_id: &request.run_id,
            grant_frame: &grant_frame,
            call_frame: &request.frame,
            op_id: &request.consumer.op_id,
            now_ms: 499,
        })
        .unwrap();
    let ceiling = Allowance {
        cost_microusd: 0,
        tokens: 0,
    };
    assert_eq!(
        store
            .reserve_granted_operation(
                &request,
                AttemptBudget {
                    attempt: ceiling,
                    run: ceiling
                }
            )
            .unwrap(),
        Reservation::Send
    );
    drop(store);

    let mut store = Store::open(&path).unwrap();
    let pending = store
        .begin_migration_cutover(&super::NewMigrationRow {
            migration_id: "suspend".into(),
            source_run_id: request.run_id.clone(),
            target_run_id: "restarted".into(),
            old_pin_digest: header().pin_digest,
            new_pin_digest: header().pin_digest,
            from_step: "first".into(),
            fence_owner_id: "owner".into(),
            now_ms: 499,
        })
        .unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert!(
        !store
            .claim_operation_launch(&request.key, Some(499))
            .unwrap()
    );
    assert!(!store.launch_recorded(&request.key).unwrap());
    let active = store
        .transition_migration_reconciling("suspend", "owner", pending.fence_epoch, 499)
        .unwrap();
    assert!(
        !store
            .claim_operation_launch(&request.key, Some(499))
            .unwrap()
    );
    assert!(!store.launch_recorded(&request.key).unwrap());
    let aborted = store
        .abort_migration_with_unlaunched_effects("suspend", "owner", active.fence_epoch, 499)
        .unwrap()
        .unwrap();
    assert_eq!(aborted.state, super::CutoverState::AbortedUnfenced);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert!(
        store
            .claim_operation_launch(&request.key, Some(499))
            .unwrap()
    );
    assert!(
        !store
            .claim_operation_launch(&request.key, Some(499))
            .unwrap()
    );
    assert_eq!(
        store.grant_usage(&request.run_id, &grant_frame).unwrap(),
        Some((1, 1))
    );
}

#[test]
fn clustered_journal_refuses_publication_prepared_before_lease_loss() {
    use crate::cluster::{ClusterCoordinator, EtcdBackend, InMemoryEtcd, RunRootHeader};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    let mut old = Store::create(&path).unwrap();
    old.record_run("run-1", &header()).unwrap();
    let mut coordinator = ClusterCoordinator::new(InMemoryEtcd::default(), Default::default());
    coordinator.init_depth_quotas(&Default::default()).unwrap();
    coordinator
        .register_run(
            &RunRootHeader::new("run-1", 0, None, format!("sha256:{}", "a".repeat(64)), 1).unwrap(),
        )
        .unwrap();
    let lease = coordinator.backend_mut().grant_lease(30).unwrap();
    let fence = coordinator
        .acquire_slot("run-1", "root", "first", 0, Some(lease))
        .unwrap();
    let epoch = fence.owner_epoch;
    let coordinator = Arc::new(Mutex::new(coordinator));
    let publication_coordinator = Arc::clone(&coordinator);
    let expire = Arc::new(AtomicBool::new(false));
    let publication_expire = Arc::clone(&expire);
    old.fence_journal("run-1", epoch, None, move |token| {
        let mut coordinator = publication_coordinator.lock().unwrap();
        let prepared = coordinator
            .prepare_root_journal("run-1", &fence, token)
            .unwrap();
        if publication_expire.load(Ordering::Acquire) {
            coordinator.backend_mut().revoke_lease(lease).unwrap();
        }
        coordinator
            .publish_root_journal(prepared)
            .map_err(|_| Error::JournalFence)
    })
    .unwrap();
    old.record_checkpoint("run-1", &frame(), b"first").unwrap();
    let head = coordinator
        .lock()
        .unwrap()
        .root_journal_head("run-1")
        .unwrap();
    assert!(head.is_some());

    expire.store(true, Ordering::Release);
    let next = FrameKey::new("fk1:next").unwrap();
    assert!(matches!(
        old.record_checkpoint("run-1", &next, b"stale"),
        Err(Error::JournalFence)
    ));
    let mut coordinator = coordinator.lock().unwrap();
    assert_eq!(coordinator.root_journal_head("run-1").unwrap(), head);
    let lease = coordinator.backend_mut().grant_lease(30).unwrap();
    let fence = coordinator
        .acquire_slot("run-1", "root", "second", 0, Some(lease))
        .unwrap();
    let mut resumed = Store::open(&path).unwrap();
    resumed
        .fence_journal("run-1", fence.owner_epoch, head.as_deref(), |_| Ok(()))
        .unwrap();
    assert_eq!(resumed.checkpoint("run-1", &next).unwrap(), None);
    assert_eq!(
        resumed.checkpoint("run-1", &frame()).unwrap().as_deref(),
        Some(b"first".as_slice())
    );
    resumed
        .record_checkpoint("run-1", &next, b"resumed")
        .unwrap();
    assert_eq!(
        resumed.checkpoint("run-1", &next).unwrap().as_deref(),
        Some(b"resumed".as_slice())
    );
}

#[test]
fn clustered_journal_recovers_only_quorum_published_redo() {
    use std::sync::{Arc, Mutex};

    for committed in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("runs.sqlite");
        let mut old = Store::create(&path).unwrap();
        old.record_run("run-1", &header()).unwrap();
        let head = Arc::new(Mutex::new(None));
        let quorum = Arc::clone(&head);
        old.fence_journal("run-1", 1, None, move |token| {
            if committed {
                *quorum.lock().unwrap() = Some(token.to_owned());
            }
            // Model losing authority or the reply before materialization.
            Err(Error::JournalFence)
        })
        .unwrap();
        assert!(matches!(
            old.record_checkpoint("run-1", &frame(), b"checkpoint\0with binary bytes"),
            Err(Error::JournalFence)
        ));
        let mut successor = Store::open(&path).unwrap();
        assert_eq!(successor.checkpoint("run-1", &frame()).unwrap(), None);
        let published = head.lock().unwrap();
        successor
            .fence_journal("run-1", 2, published.as_deref(), |_| Ok(()))
            .unwrap();
        let expected = committed.then(|| b"checkpoint\0with binary bytes".to_vec());
        assert_eq!(successor.checkpoint("run-1", &frame()).unwrap(), expected);
        let stale_frame = FrameKey::new("fk1:stale").unwrap();
        assert!(matches!(
            old.record_checkpoint("run-1", &stale_frame, b"stale"),
            Err(Error::JournalFence)
        ));
        assert_eq!(successor.checkpoint("run-1", &stale_frame).unwrap(), None);
        let mut recovered = Store::open(&path).unwrap();
        recovered
            .fence_journal("run-1", 3, published.as_deref(), |_| Ok(()))
            .unwrap();
        assert_eq!(recovered.checkpoint("run-1", &frame()).unwrap(), expected);
    }
}

#[test]
fn clustered_entity_appends_allocate_sequences_in_projection_order() {
    use super::{EventLogAppend, EventLogAppendResult, MemoryScopeKey};
    use std::sync::{Arc, Mutex};

    let dir = tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    let mut first = Store::create(&path).unwrap();
    first.record_run("first", &header()).unwrap();
    first.record_run("second", &header()).unwrap();
    let scope = MemoryScopeKey::for_entity("tenant", br#""entity""#).unwrap();
    let frame = frame();
    let entry = |run_id, payload| EventLogAppend {
        run_id,
        scope: &scope,
        memory_name: "shared",
        idempotency_key: "append",
        join_barrier_epoch: 0,
        canonical_frame_key: &frame,
        local_seq: 0,
        payload,
    };
    let first_head = Arc::new(Mutex::new(None));
    let second_head = Arc::new(Mutex::new(None));
    let first_token = Arc::clone(&first_head);
    let second_token = Arc::clone(&second_head);
    let peer_path = path.clone();
    let peer_scope = scope.clone();
    let peer_frame = frame.clone();
    first
        .fence_journal("first", 1, None, move |token| {
            *first_token.lock().unwrap() = Some(token.to_owned());
            // The first snapshot has allocated sequence 1 and staged its redo,
            // but the shared journal still exposes the same empty entity sequence.
            let mut peer = Store::open(&peer_path)?;
            assert!(
                peer.memory_event_log_recent(&peer_scope, "shared", 2)?
                    .is_empty()
            );
            let second_token = Arc::clone(&second_token);
            peer.fence_journal("second", 1, None, move |token| {
                *second_token.lock().unwrap() = Some(token.to_owned());
                Ok(())
            })?;
            let second = peer.memory_event_log_append(&EventLogAppend {
                run_id: "second",
                scope: &peer_scope,
                memory_name: "shared",
                idempotency_key: "append",
                join_barrier_epoch: 0,
                canonical_frame_key: &peer_frame,
                local_seq: 0,
                payload: b"second",
            })?;
            assert_eq!(
                second,
                EventLogAppendResult {
                    seq: 1,
                    replayed: false
                }
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(
        first
            .memory_event_log_append(&entry("first", b"first"))
            .unwrap(),
        EventLogAppendResult {
            seq: 2,
            replayed: false
        }
    );
    drop(first);

    let revision = || {
        Connection::open(&path)
            .unwrap()
            .query_row("SELECT revision FROM store_identity", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(revision(), 4);
    let mut reopened = Store::open(&path).unwrap();
    for (run, payload, seq, head) in [
        ("first", b"first".as_slice(), 2, first_head),
        ("second", b"second".as_slice(), 1, second_head),
    ] {
        reopened
            .fence_journal(run, 2, head.lock().unwrap().as_deref(), |_| {
                panic!("replayed append must not publish")
            })
            .unwrap();
        assert_eq!(
            reopened
                .memory_event_log_append(&entry(run, payload))
                .unwrap(),
            EventLogAppendResult {
                seq,
                replayed: true
            }
        );
        assert!(matches!(
            reopened.memory_event_log_append(&entry(run, b"different")),
            Err(Error::Conflict("memory event_log idempotency key"))
        ));
    }
    let entries = reopened
        .memory_event_log_recent(&scope, "shared", 10)
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.seq, e.payload.as_slice()))
            .collect::<Vec<_>>(),
        [(1, b"second".as_slice()), (2, b"first".as_slice())]
    );
    assert_eq!(revision(), 4);
}

#[test]
fn refuses_previous_store_v32_layout() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("previous-v32.sqlite");
    let legacy = Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    legacy
        .pragma_update(None, "application_id", i32::from_be_bytes(*b"AFL\0"))
        .unwrap();
    legacy.pragma_update(None, "user_version", 32).unwrap();
    legacy
        .execute_batch(
            "CREATE TABLE store_identity (
                 format TEXT PRIMARY KEY CHECK (format = 'afl/store@32')
             ) STRICT, WITHOUT ROWID;
             INSERT INTO store_identity VALUES ('afl/store@32');",
        )
        .unwrap();
    drop(legacy);
    assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
}

#[test]
fn open_readonly_reads_cold_wal_and_readonly_store_without_checkpointing_or_mutating() {
    let source = tempdir().unwrap();
    let source_path = source.path().join("store.sqlite");
    let mut writer = Store::create(&source_path).unwrap();
    writer.record_run("wal-run", &header()).unwrap();
    let fk = FrameKey::new("fk1:refine@0/$exit").unwrap();
    writer
        .record_checkpoint("wal-run", &fk, b"wal-only-checkpoint")
        .unwrap();

    // Capture the live Store directory while committed frames sit only in `-wal`
    // (simulating an interrupted writer that never ran final checkpoint cleanup).
    let live_files = fingerprint(source.path());
    assert!(
        live_files
            .get(std::ffi::OsStr::new("store.sqlite-wal"))
            .is_some_and(|file| !file.bytes.is_empty()),
        "expected non-empty uncheckpointed WAL"
    );

    // 1. Cold WAL without `-shm`: read-only open sees committed WAL data and
    //    leaves main + WAL untouched without creating `-shm` or checkpointing.
    let cold = tempdir().unwrap();
    let cold_path = cold.path().join("store.sqlite");
    for name in ["store.sqlite", "store.sqlite-wal"] {
        write_private(
            &cold.path().join(name),
            &live_files[std::ffi::OsStr::new(name)].bytes,
        );
    }
    let cold_before = fingerprint(cold.path());
    {
        let mut ro = Store::open_readonly(&cold_path).unwrap();
        let ro_conn = ro.conn.as_ref().unwrap();
        let query_only: i64 = ro_conn
            .pragma_query_value(None, "query_only", |row| row.get(0))
            .unwrap();
        assert_eq!(query_only, 1);
        assert!(
            ro_conn
                .execute("CREATE TABLE forbidden (x INT)", [])
                .is_err(),
            "read-only Store snapshot must refuse DDL write transactions"
        );
        assert!(
            ro_conn.execute("DELETE FROM runs", []).is_err(),
            "read-only Store snapshot must refuse DML write transactions"
        );
        assert_eq!(ro.run("wal-run").unwrap(), Some(header()));
        assert_eq!(
            ro.checkpoint("wal-run", &fk).unwrap().as_deref(),
            Some(b"wal-only-checkpoint".as_slice())
        );
        let snap = ro.inspect_run("wal-run").unwrap().unwrap();
        assert_eq!(snap.checkpoints.len(), 1);
        assert_eq!(snap.checkpoints[0].frame, fk);
        assert!(matches!(
            ro.record_run("denied", &header()),
            Err(Error::Invalid("read-only Store"))
        ));
    }
    assert_eq!(
        fingerprint(cold.path()),
        cold_before,
        "read-only open must not checkpoint WAL or create -shm"
    );

    // 1b. Fully checkpointed Store (no `-wal`) also opens strictly read-only with zero write tx.
    drop(writer);
    let checkpointed_ro = Store::open_readonly(&source_path).unwrap();
    let cp_conn = checkpointed_ro.conn.as_ref().unwrap();
    let cp_query_only: i64 = cp_conn
        .pragma_query_value(None, "query_only", |row| row.get(0))
        .unwrap();
    assert_eq!(cp_query_only, 1);
    assert!(
        cp_conn.execute("DELETE FROM runs", []).is_err(),
        "checkpointed read-only Store must refuse SQLite write transactions"
    );
    assert_eq!(
        checkpointed_ro
            .checkpoint("wal-run", &fk)
            .unwrap()
            .as_deref(),
        Some(b"wal-only-checkpoint".as_slice())
    );
    drop(checkpointed_ro);
    let mut writer = Store::open(&source_path).unwrap();

    // 2. Read-only permissions (`0400` DB + `0400` WAL in `0500` dir) succeed.
    if !nix::unistd::geteuid().is_root() {
        fs::set_permissions(&cold_path, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(wal_path(&cold_path), fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(cold.path(), fs::Permissions::from_mode(0o500)).unwrap();

        let ro = Store::open_readonly(&cold_path).unwrap();
        assert_eq!(
            ro.checkpoint("wal-run", &fk).unwrap().as_deref(),
            Some(b"wal-only-checkpoint".as_slice())
        );
        drop(ro);

        fs::set_permissions(cold.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&cold_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(wal_path(&cold_path), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fingerprint(cold.path()), cold_before);
    }

    // 3. Single read transaction (`with_read_transaction`) keeps snapshot and auxiliary
    //    queries pinned to one committed revision even if a concurrent writer commits.
    let reader = Store::open(&source_path).unwrap();
    let fk2 = FrameKey::new("fk1:refine").unwrap();
    let (before_cp, snap_cp_count) = reader
        .with_read_transaction("wal-run", |snap| {
            let snap = snap.expect("run exists");
            // Concurrent writer commits a new checkpoint AFTER our read tx started.
            writer
                .record_checkpoint("wal-run", &fk2, b"later-commit")
                .unwrap();
            let observed_later = reader.checkpoint("wal-run", &fk2).unwrap();
            (observed_later, snap.checkpoints.len())
        })
        .unwrap();
    assert_eq!(snap_cp_count, 1);
    assert_eq!(
        before_cp, None,
        "reads inside with_read_transaction must not see commits after snapshot start"
    );
    assert_eq!(
        reader.checkpoint("wal-run", &fk2).unwrap().as_deref(),
        Some(b"later-commit".as_slice())
    );
}

#[test]
fn open_readonly_does_not_expose_unpublished_wal_commit_before_shm_publication() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let wal_file = dir.path().join("store.sqlite-wal");
    let shm_file = dir.path().join("store.sqlite-shm");
    let mut writer = Store::create(&path).unwrap();
    writer.record_run("live-run", &header()).unwrap();
    let fk1 = FrameKey::new("fk1:refine@0/$exit").unwrap();
    let fk2 = FrameKey::new("fk1:refine@1/$exit").unwrap();
    writer
        .record_checkpoint("live-run", &fk1, b"published-v1")
        .unwrap();

    // Perform raw file reads/writes on `store.sqlite` and `-shm` in a child process so
    // the test harness itself never closes an in-process descriptor on those inodes
    // (which on POSIX would drop `writer`'s SQLite locks).
    let read_child = |target: &std::path::Path| -> Vec<u8> {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys; sys.stdout.buffer.write(open(sys.argv[1], 'rb').read())",
            ])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let write_shm_prefix_child = |bytes: &[u8]| {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import os, sys
with open(sys.argv[1], 'r+b') as f:
    f.seek(0)
    f.write(bytes.fromhex(sys.argv[2]))
    f.flush()
    os.fsync(f.fileno())",
            ])
            .arg(&shm_file)
            .arg(&hex)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let assert_locks_intact = || {
        let lock_check = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, sys
for p, start, length in [(sys.argv[1], 0x40000002, 510), (sys.argv[2], 128, 1)]:
    with open(p, 'rb+') as f:
        try:
            fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, length, start)
        except BlockingIOError:
            continue
        sys.exit(f'missing SQLite POSIX lock on {p}')",
            ])
            .arg(&path)
            .arg(&shm_file)
            .output()
            .unwrap();
        assert!(lock_check.status.success(), "{lock_check:?}");
    };

    // Snapshot the live WAL-index header (first 96 bytes = both copies of WalIndexHdr)
    // right after `fk1` is published in `-shm`.
    let shm_v1_hdr = read_child(&shm_file)[..96].to_vec();

    // Commit `fk2` so a genuine, SQLite-checksummed commit frame (with nonzero db_pages)
    // is appended to `-wal`, then roll back ONLY the `-shm` WAL-index header to `shm_v1_hdr`
    // to simulate a live writer paused after `walFrames` wrote the commit frame and BEFORE
    // WAL sync / `mxFrame` publication in `-shm`.
    writer
        .record_checkpoint("live-run", &fk2, b"unpublished-v2")
        .unwrap();
    let shm_v2_hdr = read_child(&shm_file)[..96].to_vec();
    assert_ne!(shm_v1_hdr, shm_v2_hdr, "expected WAL-index mxFrame advance");
    write_shm_prefix_child(&shm_v1_hdr);
    assert_locks_intact();

    // Both a normal SQLite reader AND `Store::open_readonly` must see ONLY `fk1` (never the
    // unpublished `fk2` commit frame sitting past `-shm`'s published `mxFrame`).
    let normal_reader = Store::open(&path).unwrap();
    assert_eq!(
        normal_reader
            .checkpoint("live-run", &fk1)
            .unwrap()
            .as_deref(),
        Some(b"published-v1".as_slice())
    );
    assert_eq!(normal_reader.checkpoint("live-run", &fk2).unwrap(), None);

    let ro_reader = Store::open_readonly(&path).unwrap();
    assert_eq!(
        ro_reader.checkpoint("live-run", &fk1).unwrap().as_deref(),
        Some(b"published-v1".as_slice())
    );
    assert_eq!(
        ro_reader.checkpoint("live-run", &fk2).unwrap(),
        None,
        "Store::open_readonly must not expose a live WAL commit frame before -shm publication"
    );
    drop(ro_reader);
    drop(normal_reader);
    assert_locks_intact();

    // Once `-shm` publishes `mxFrame` (`shm_v2_hdr`), `Store::open_readonly` observes `fk2`
    // without modifying a single byte of `store.sqlite`, `-wal`, or `-shm` and without
    // releasing the live writer's POSIX locks on either `store.sqlite` or `-shm`.
    write_shm_prefix_child(&shm_v2_hdr);
    let main_before = read_child(&path);
    let wal_before = read_child(&wal_file);
    let shm_before = read_child(&shm_file);
    let ro_after = Store::open_readonly(&path).unwrap();
    assert_eq!(
        ro_after.checkpoint("live-run", &fk2).unwrap().as_deref(),
        Some(b"unpublished-v2".as_slice())
    );
    drop(ro_after);
    assert_eq!(read_child(&path), main_before);
    assert_eq!(read_child(&wal_file), wal_before);
    assert_eq!(
        read_child(&shm_file),
        shm_before,
        "live Store::open_readonly must never write reader marks or mutate -shm bytes"
    );
    assert_locks_intact();
    drop(writer);
}

#[test]
fn open_readonly_external_writer_concurrent_readers_and_last_writer_close_never_mutate_or_drop_locks()
 {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let wal_file = dir.path().join("store.sqlite-wal");
    let shm_file = dir.path().join("store.sqlite-shm");
    let ready_file = dir.path().join("writer-ready");
    let close_file = dir.path().join("writer-close");

    let fk1 = FrameKey::new("fk1:ext@0/$exit").unwrap();
    let fk2 = FrameKey::new("fk1:ext@1/$exit").unwrap();
    {
        let mut store = Store::create(&path).unwrap();
        store.record_run("ext-run", &header()).unwrap();
        store
            .record_checkpoint("ext-run", &fk1, b"initial-v1")
            .unwrap();
    }

    // Spawn an external SQLite writer process holding a live WAL connection and an
    // uncheckpointed commit (`fk2`), keeping the Store live until `close_file` appears.
    let mut child = Command::new("python3")
        .args([
            "-I",
            "-c",
            "import os, sqlite3, sys, time
os.umask(0o077)
db, ready, close_sig, fk2 = sys.argv[1:5]
conn = sqlite3.connect(db)
conn.execute('PRAGMA wal_autocheckpoint = 0')
conn.execute('PRAGMA foreign_keys = ON')
conn.execute('INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?, ?, ?)', ('ext-run', fk2, b'external-v2'))
conn.commit()
open(ready, 'wb').close()
while not os.path.exists(close_sig):
    time.sleep(0.01)
conn.close()",
        ])
        .arg(&path)
        .arg(&ready_file)
        .arg(&close_file)
        .arg(fk2.as_str())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    for _ in 0..500 {
        if ready_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        ready_file.exists(),
        "external writer failed to signal ready"
    );
    assert!(wal_file.exists() && shm_file.exists());

    let main_before = fs::read(&path).unwrap();
    let wal_before = fs::read(&wal_file).unwrap();
    let shm_before = fs::read(&shm_file).unwrap();

    // Two concurrent read-only opens against an externally-owned live Store (zero local
    // LiveLease handles) must both see `fk2`, preserve exact sidecar bytes, and never
    // create or release any SQLite POSIX locks.
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    for _ in 0..5 {
                        let ro = Store::open_readonly(&path).unwrap();
                        assert_eq!(
                            ro.checkpoint("ext-run", &fk1).unwrap().as_deref(),
                            Some(b"initial-v1".as_slice())
                        );
                        assert_eq!(
                            ro.checkpoint("ext-run", &fk2).unwrap().as_deref(),
                            Some(b"external-v2".as_slice())
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });

    assert_eq!(fs::read(&path).unwrap(), main_before);
    assert_eq!(fs::read(&wal_file).unwrap(), wal_before);
    assert_eq!(
        fs::read(&shm_file).unwrap(),
        shm_before,
        "concurrent external-writer read-only opens must not mutate -shm"
    );

    // Overlap continuous read-only opens with the last external writer closing and
    // unlinking `-wal` and `-shm`: must never recreate `-shm` or `-wal`.
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let reader = scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                let ro = Store::open_readonly(&path).unwrap();
                assert_eq!(
                    ro.checkpoint("ext-run", &fk2).unwrap().as_deref(),
                    Some(b"external-v2".as_slice())
                );
            }
        });
        thread::sleep(Duration::from_millis(20));
        fs::write(&close_file, b"").unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "external writer failed: {status:?}");
        thread::sleep(Duration::from_millis(30));
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
    });

    assert!(
        !shm_file.exists() && !wal_file.exists(),
        "last-writer-close race must never leave a recreated -shm or -wal sidecar"
    );
    let final_ro = Store::open_readonly(&path).unwrap();
    assert_eq!(
        final_ro.checkpoint("ext-run", &fk2).unwrap().as_deref(),
        Some(b"external-v2".as_slice())
    );
    assert!(!shm_file.exists() && !wal_file.exists());
}

#[test]
fn open_readonly_refused_shm_probe_preserves_live_store_locks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let shm_file = dir.path().join("store.sqlite-shm");
    let mut writer = Store::create(&path).unwrap();
    writer.record_run("refused-shm-run", &header()).unwrap();

    // Change `-shm` mode to group-readable (`0644`) from a child process so the test
    // itself never closes an in-process fd on `-shm`.
    let chmod_shm = |mode: &str| {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import os, sys; os.chmod(sys.argv[1], int(sys.argv[2], 8))",
            ])
            .arg(&shm_file)
            .arg(mode)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let assert_locks_intact = || {
        let lock_check = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, sys
for p, start, length in [(sys.argv[1], 0x40000002, 510), (sys.argv[2], 128, 1)]:
    with open(p, 'rb+') as f:
        try:
            fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, length, start)
        except BlockingIOError:
            continue
        sys.exit(f'missing SQLite POSIX lock on {p}')",
            ])
            .arg(&path)
            .arg(&shm_file)
            .output()
            .unwrap();
        assert!(lock_check.status.success(), "{lock_check:?}");
    };

    let location = super::path::Location::admit_readonly(&path).unwrap();
    let shm_stat = location.stat("-shm").unwrap().unwrap();
    chmod_shm("0644");

    // Exercise the exact post-check_entries SHM probe failure path (`check_private`
    // rejecting a newly opened `-shm` fd) and full `Store::open_readonly`.
    assert!(matches!(
        super::schema::read_shm_header_retained(&location, &shm_stat),
        Err(Error::NotPrivate(_))
    ));
    assert!(matches!(
        Store::open_readonly(&path),
        Err(Error::NotPrivate(_))
    ));
    assert_locks_intact();

    chmod_shm("0600");
    let ro = Store::open_readonly(&path).unwrap();
    assert_eq!(ro.run("refused-shm-run").unwrap(), Some(header()));
    assert_locks_intact();
    drop(ro);
    drop(writer);
}

#[test]
fn open_readonly_follows_admitted_directory_across_rename_and_replacement() {
    let dir = tempdir().unwrap();
    let original_dir = dir.path().join("store-dir");
    let moved_dir = dir.path().join("store-dir-moved");
    fs::create_dir(&original_dir).unwrap();

    {
        let mut orig = super::schema::create_admitted(
            &super::path::Location::fixture_parent(&original_dir, "store.sqlite").unwrap(),
        )
        .unwrap();
        orig.record_run("original-run", &header()).unwrap();
    }

    // 1. Rename + replacement BEFORE `open_readonly_admitted` starts: must follow the
    //    admitted directory descriptor to the moved Store.
    let admitted = super::path::Location::fixture_parent(&original_dir, "store.sqlite").unwrap();
    fs::rename(&original_dir, &moved_dir).unwrap();
    fs::create_dir(&original_dir).unwrap();
    {
        let mut replacement = super::schema::create_admitted(
            &super::path::Location::fixture_parent(&original_dir, "store.sqlite").unwrap(),
        )
        .unwrap();
        replacement
            .record_run("replacement-run", &header())
            .unwrap();
    }

    let ro = super::schema::open_readonly_admitted(&admitted).unwrap();
    assert_eq!(
        ro.run("original-run").unwrap(),
        Some(header()),
        "read-only admission must stay pinned to the admitted directory across rename+replacement"
    );
    assert_eq!(
        ro.run("replacement-run").unwrap(),
        None,
        "read-only admission must never return bytes from a replacement Store at the old pathname"
    );

    // 2. Rename + replacement MID-ADMISSION (immediately after `location.database_path()`
    //    resolves and immediately before `checkpointed(path)` opens): must discard the
    //    replacement open and retry against the moved admitted directory.
    let moved_again_dir = dir.path().join("store-dir-moved-again");
    let swapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let swapped_in_hook = swapped.clone();
    let moved_dir_for_hook = moved_dir.clone();
    let moved_again_for_hook = moved_again_dir.clone();
    let ro_mid_race = super::schema::with_before_readonly_checkpointed_hook(
        move || {
            if !swapped_in_hook.swap(true, std::sync::atomic::Ordering::SeqCst) {
                fs::rename(&moved_dir_for_hook, &moved_again_for_hook).unwrap();
                fs::create_dir(&moved_dir_for_hook).unwrap();
                let mut trap = super::schema::create_admitted(
                    &super::path::Location::fixture_parent(&moved_dir_for_hook, "store.sqlite")
                        .unwrap(),
                )
                .unwrap();
                trap.record_run("mid-race-replacement", &header()).unwrap();
            }
        },
        || super::schema::open_readonly_admitted(&admitted).unwrap(),
    );
    assert!(swapped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        ro_mid_race.run("original-run").unwrap(),
        Some(header()),
        "mid-admission rename+replacement must retry against the moved admitted Store"
    );
    assert_eq!(
        ro_mid_race.run("mid-race-replacement").unwrap(),
        None,
        "mid-admission rename+replacement must never return the substituted Store"
    );

    // 3. Adversarial A -> B -> A swap-and-restore around main-file read: move `moved_again_dir`
    //    aside, put `replacement` at its path while `open_readonly_admitted` opens, AND restore
    //    `moved_again_dir` back to its path before post-checks run. Because main reads are
    //    pinned to `location.directory` via `openat` + `fstat`, `A` is read directly and `B`
    //    can never be substituted even when the pathname is restored immediately.
    let tmp_swap = dir.path().join("store-dir-aside");
    let replacement_src = dir.path().join("store-dir-b");
    fs::create_dir(&replacement_src).unwrap();
    {
        let mut store_b = super::schema::create_admitted(
            &super::path::Location::fixture_parent(&replacement_src, "store.sqlite").unwrap(),
        )
        .unwrap();
        store_b.record_run("aba-replacement", &header()).unwrap();
    }
    let aba_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let aba_in_hook = aba_ran.clone();
    let a_path = moved_again_dir.clone();
    let aside_path = tmp_swap.clone();
    let b_path = replacement_src.clone();
    let ro_aba = super::schema::with_before_readonly_checkpointed_hook(
        move || {
            if !aba_in_hook.swap(true, std::sync::atomic::Ordering::SeqCst) {
                fs::rename(&a_path, &aside_path).unwrap();
                fs::rename(&b_path, &a_path).unwrap();
            }
        },
        || super::schema::open_readonly_admitted(&admitted).unwrap(),
    );
    // Restore original directory and verify A was opened rather than B.
    fs::rename(&moved_again_dir, &replacement_src).unwrap();
    fs::rename(&tmp_swap, &moved_again_dir).unwrap();
    assert!(aba_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(ro_aba.run("original-run").unwrap(), Some(header()));
    assert_eq!(ro_aba.run("aba-replacement").unwrap(), None);
}

#[test]
fn open_readonly_recovers_cold_wal_when_abandoned_shm_is_truncated_or_uninitialized() {
    use std::os::unix::fs::PermissionsExt;

    let src_dir = tempdir().unwrap();
    let src_path = src_dir.path().join("store.sqlite");
    let fk1 = FrameKey::new("fk1:abandoned@0/$exit").unwrap();
    let mut writer = Store::create(&src_path).unwrap();
    writer.record_run("abandoned-run", &header()).unwrap();
    writer
        .record_checkpoint("abandoned-run", &fk1, b"durable-wal-payload")
        .unwrap();

    // Snapshot cold main + WAL (uncheckpointed) while writer holds WAL open.
    let main_bytes = fs::read(&src_path).unwrap();
    let wal_bytes = fs::read(src_dir.path().join("store.sqlite-wal")).unwrap();
    drop(writer);

    // Verify all three interrupted WAL-index initialization states on a cold Store
    // (0-byte truncated `-shm`, zero-filled `isInit == 0` `-shm`, and torn `h1 != h2` `-shm`)
    // recover the committed WAL frames without mutating `-shm` (including on 0400/0500 perms).
    let mut torn = vec![0u8; 32 * 1024];
    torn[12] = 1; // h1.isInit = 1, h2.isInit = 0 -> h1 != h2
    for (label, shm_bytes) in [
        ("truncated_zero_bytes", Vec::new()),
        ("uninitialized_is_init_0", vec![0u8; 32 * 1024]),
        ("torn_h1_ne_h2", torn),
    ] {
        let cold = tempdir().unwrap();
        let cold_db = cold.path().join("store.sqlite");
        let cold_wal = cold.path().join("store.sqlite-wal");
        let cold_shm = cold.path().join("store.sqlite-shm");
        fs::write(&cold_db, &main_bytes).unwrap();
        fs::write(&cold_wal, &wal_bytes).unwrap();
        fs::write(&cold_shm, &shm_bytes).unwrap();
        fs::set_permissions(&cold_db, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&cold_wal, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&cold_shm, fs::Permissions::from_mode(0o600)).unwrap();

        if !nix::unistd::geteuid().is_root() {
            fs::set_permissions(&cold_db, fs::Permissions::from_mode(0o400)).unwrap();
            fs::set_permissions(&cold_wal, fs::Permissions::from_mode(0o400)).unwrap();
            fs::set_permissions(&cold_shm, fs::Permissions::from_mode(0o400)).unwrap();
            fs::set_permissions(cold.path(), fs::Permissions::from_mode(0o500)).unwrap();
        }

        let ro = Store::open_readonly(&cold_db)
            .unwrap_or_else(|err| panic!("{label}: failed to recover cold WAL: {err}"));
        assert_eq!(
            ro.checkpoint("abandoned-run", &fk1).unwrap().as_deref(),
            Some(b"durable-wal-payload".as_slice()),
            "{label}: must recover committed WAL frames despite abandoned incomplete -shm"
        );
        drop(ro);

        if !nix::unistd::geteuid().is_root() {
            fs::set_permissions(cold.path(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&cold_db, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&cold_wal, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&cold_shm, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(
            fs::read(&cold_shm).unwrap(),
            shm_bytes,
            "{label}: read-only recovery must leave abandoned -shm bytes untouched"
        );
    }

    // 4. Conversely, when a LIVE writer holds the Store open and `-shm` is transiently torn
    //    (`h1 != h2`), `Store::open_readonly` must NOT fall back to cold WAL recovery (which
    //    would expose unpublished `fk2`); it retries until `-shm` stabilizes and observes
    //    only the published `fk1` boundary.
    let live_dir = tempdir().unwrap();
    let live_path = live_dir.path().join("store.sqlite");
    let live_shm = live_dir.path().join("store.sqlite-shm");
    let fk2 = FrameKey::new("fk1:abandoned@1/$exit").unwrap();
    let mut live_writer = Store::create(&live_path).unwrap();
    live_writer.record_run("live-torn", &header()).unwrap();
    live_writer
        .record_checkpoint("live-torn", &fk1, b"published-v1")
        .unwrap();
    let read_child = |target: &std::path::Path| -> Vec<u8> {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys; sys.stdout.buffer.write(open(sys.argv[1], 'rb').read())",
            ])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let write_shm_prefix_child = |target: &std::path::Path, bytes: &[u8]| {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import os, sys
with open(sys.argv[1], 'r+b') as f:
    f.seek(0)
    f.write(bytes.fromhex(sys.argv[2]))
    f.flush()
    os.fsync(f.fileno())",
            ])
            .arg(target)
            .arg(&hex)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let shm_v1_hdr = read_child(&live_shm)[..96].to_vec();
    live_writer
        .record_checkpoint("live-torn", &fk2, b"unpublished-v2")
        .unwrap();
    let mut torn_hdr = shm_v1_hdr.clone();
    torn_hdr[12] ^= 1; // h1 != h2
    write_shm_prefix_child(&live_shm, &torn_hdr);

    let shm_restore_path = live_shm.clone();
    let hdr_to_restore = shm_v1_hdr.clone();
    let restorer = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(40));
        write_shm_prefix_child(&shm_restore_path, &hdr_to_restore);
    });
    let ro_live = Store::open_readonly(&live_path).unwrap();
    restorer.join().unwrap();
    assert_eq!(
        ro_live.checkpoint("live-torn", &fk1).unwrap().as_deref(),
        Some(b"published-v1".as_slice())
    );
    assert_eq!(
        ro_live.checkpoint("live-torn", &fk2).unwrap(),
        None,
        "live Store with transiently torn -shm must retry rather than exposing unpublished WAL frames"
    );
    drop(ro_live);
    drop(live_writer);
}

#[test]
fn open_readonly_same_process_unregistered_connection_preserves_locks_and_published_boundary() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let shm_file = dir.path().join("store.sqlite-shm");
    let fk1 = FrameKey::new("fk1:unreg@0/$exit").unwrap();
    let fk2 = FrameKey::new("fk1:unreg@1/$exit").unwrap();

    // Create Store and drop it so LiveLease has zero registered local handles.
    {
        let mut store = Store::create(&path).unwrap();
        store.record_run("unreg-run", &header()).unwrap();
    }

    // Open a caller-owned SQLite connection directly (unregistered with LiveLease),
    // mirroring JournalTarget::prepare or an embedding caller holding rusqlite directly.
    let raw_conn = rusqlite::Connection::open(&path).unwrap();
    raw_conn
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    raw_conn.pragma_update(None, "foreign_keys", true).unwrap();
    raw_conn
        .execute(
            "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
            rusqlite::params!["unreg-run", fk1.as_str(), b"published-v1".as_slice()],
        )
        .unwrap();
    // Ensure `-shm` is private (`0600`) just like Store admission requires.
    let chmod_private = |target: &std::path::Path| {
        let out = std::process::Command::new("python3")
            .args(["-I", "-c", "import os, sys; os.chmod(sys.argv[1], 0o600)"])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    chmod_private(&shm_file);
    chmod_private(&dir.path().join("store.sqlite-wal"));

    let read_child = |target: &std::path::Path| -> Vec<u8> {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys; sys.stdout.buffer.write(open(sys.argv[1], 'rb').read())",
            ])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let write_shm_prefix_child = |bytes: &[u8]| {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import os, sys
with open(sys.argv[1], 'r+b') as f:
    f.seek(0)
    f.write(bytes.fromhex(sys.argv[2]))
    f.flush()
    os.fsync(f.fileno())",
            ])
            .arg(&shm_file)
            .arg(&hex)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let assert_locks_intact = || {
        let lock_check = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, sys
for p, start, length in [(sys.argv[1], 0x40000002, 510), (sys.argv[2], 128, 1)]:
    with open(p, 'rb+') as f:
        try:
            fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, length, start)
        except BlockingIOError:
            continue
        sys.exit(f'missing SQLite POSIX lock on {p}')",
            ])
            .arg(&path)
            .arg(&shm_file)
            .output()
            .unwrap();
        assert!(lock_check.status.success(), "{lock_check:?}");
    };

    let shm_v1_hdr = read_child(&shm_file)[..96].to_vec();
    raw_conn
        .execute(
            "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
            rusqlite::params!["unreg-run", fk2.as_str(), b"unpublished-v2".as_slice()],
        )
        .unwrap();
    let shm_v2_hdr = read_child(&shm_file)[..96].to_vec();
    write_shm_prefix_child(&shm_v1_hdr);
    assert_locks_intact();

    let ro = Store::open_readonly(&path).unwrap();
    assert_eq!(
        ro.checkpoint("unreg-run", &fk1).unwrap().as_deref(),
        Some(b"published-v1".as_slice())
    );
    assert_eq!(
        ro.checkpoint("unreg-run", &fk2).unwrap(),
        None,
        "Store::open_readonly must respect -shm publication boundary even for unregistered same-process connections"
    );
    drop(ro);
    assert_locks_intact();

    write_shm_prefix_child(&shm_v2_hdr);
    let ro_after = Store::open_readonly(&path).unwrap();
    assert_eq!(
        ro_after.checkpoint("unreg-run", &fk2).unwrap().as_deref(),
        Some(b"unpublished-v2".as_slice())
    );
    drop(ro_after);
    assert_locks_intact();
    drop(raw_conn);
}

#[test]
fn open_readonly_same_process_unregistered_connection_torn_shm_retries_without_exposing_unpublished_wal()
 {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let shm_file = dir.path().join("store.sqlite-shm");
    let fk1 = FrameKey::new("fk1:unreg-torn@0/$exit").unwrap();
    let fk2 = FrameKey::new("fk1:unreg-torn@1/$exit").unwrap();

    // Create Store and drop it so LiveLease has zero registered local handles.
    {
        let mut store = Store::create(&path).unwrap();
        store.record_run("unreg-torn", &header()).unwrap();
    }

    // Open an unregistered same-process SQLite connection (no LiveLease).
    let raw_conn = rusqlite::Connection::open(&path).unwrap();
    raw_conn
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    raw_conn.pragma_update(None, "foreign_keys", true).unwrap();
    raw_conn
        .execute(
            "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
            rusqlite::params!["unreg-torn", fk1.as_str(), b"published-v1".as_slice()],
        )
        .unwrap();

    let chmod_private = |target: &std::path::Path| {
        let out = std::process::Command::new("python3")
            .args(["-I", "-c", "import os, sys; os.chmod(sys.argv[1], 0o600)"])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    chmod_private(&shm_file);
    chmod_private(&dir.path().join("store.sqlite-wal"));

    let read_child = |target: &std::path::Path| -> Vec<u8> {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys; sys.stdout.buffer.write(open(sys.argv[1], 'rb').read())",
            ])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let write_shm_prefix_child = |target: &std::path::Path, bytes: &[u8]| {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import os, sys
with open(sys.argv[1], 'r+b') as f:
    f.seek(0)
    f.write(bytes.fromhex(sys.argv[2]))
    f.flush()
    os.fsync(f.fileno())",
            ])
            .arg(target)
            .arg(&hex)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };

    let shm_v1_hdr = read_child(&shm_file)[..96].to_vec();
    raw_conn
        .execute(
            "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
            rusqlite::params!["unreg-torn", fk2.as_str(), b"unpublished-v2".as_slice()],
        )
        .unwrap();

    // Simulate the unregistered writer pausing between writing header copy 1 and copy 2
    // while `fk2` is already sitting in `-wal`: `open_readonly` must detect the same-process
    // SQLite lock on BOTH Linux and macOS, retry instead of classifying `-shm` as abandoned,
    // and never expose unpublished `fk2`.
    let mut torn_hdr = shm_v1_hdr.clone();
    torn_hdr[48] ^= 0xff;
    write_shm_prefix_child(&shm_file, &torn_hdr);

    let shm_restore_path = shm_file.clone();
    let hdr_to_restore = shm_v1_hdr.clone();
    let restorer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        write_shm_prefix_child(&shm_restore_path, &hdr_to_restore);
    });

    let ro = Store::open_readonly(&path).unwrap();
    restorer.join().unwrap();
    assert_eq!(
        ro.checkpoint("unreg-torn", &fk1).unwrap().as_deref(),
        Some(b"published-v1".as_slice())
    );
    assert_eq!(
        ro.checkpoint("unreg-torn", &fk2).unwrap(),
        None,
        "unregistered same-process writer with transiently torn -shm must retry rather than exposing unpublished WAL frames"
    );
    drop(ro);

    // Verify POSIX locks held by the unregistered connection survived intact.
    let lock_check = std::process::Command::new("python3")
        .args([
            "-I",
            "-c",
            "import fcntl, sys
for p, start, length in [(sys.argv[1], 0x40000002, 510), (sys.argv[2], 128, 1)]:
    with open(p, 'rb+') as f:
        try:
            fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, length, start)
        except BlockingIOError:
            continue
        sys.exit(f'missing SQLite POSIX lock on {p}')",
        ])
        .arg(&path)
        .arg(&shm_file)
        .output()
        .unwrap();
    assert!(lock_check.status.success(), "{lock_check:?}");
    drop(raw_conn);
}

#[test]
fn open_readonly_recovers_cold_wal_when_abandoned_shm_has_stale_valid_header() {
    use std::os::unix::fs::PermissionsExt;

    let live_dir = tempdir().unwrap();
    let live_path = live_dir.path().join("store.sqlite");
    let fk1 = FrameKey::new("fk1:stale-shm@0/$exit").unwrap();
    let fk2 = FrameKey::new("fk1:stale-shm@1/$exit").unwrap();

    let read_child = |target: &std::path::Path| -> Vec<u8> {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys; sys.stdout.buffer.write(open(sys.argv[1], 'rb').read())",
            ])
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };

    let (main_bytes, wal_bytes, stale_shm_bytes) = {
        let mut store = Store::create(&live_path).unwrap();
        store.record_run("stale-shm-run", &header()).unwrap();
        store
            .conn
            .as_ref()
            .unwrap()
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        store
            .record_checkpoint("stale-shm-run", &fk1, b"durable-v1")
            .unwrap();
        // Capture a valid, checksummed, matching `-shm` header at commit 1.
        let shm_v1 = read_child(&live_dir.path().join("store.sqlite-shm"));
        // Durably commit a second checkpoint to `-wal`.
        store
            .record_checkpoint("stale-shm-run", &fk2, b"durable-v2")
            .unwrap();
        let main = read_child(&live_path);
        let wal = read_child(&live_dir.path().join("store.sqlite-wal"));
        (main, wal, shm_v1)
    };

    // Place the main DB, durable WAL containing both commits, and the valid-but-stale
    // commit-1 `-shm` into a cold directory with ZERO live connections (simulating a
    // writer crash after `fsync(-wal)` and before `-shm` publication/flush).
    let cold_dir = tempdir().unwrap();
    let cold_path = cold_dir.path().join("store.sqlite");
    let cold_wal = cold_dir.path().join("store.sqlite-wal");
    let cold_shm = cold_dir.path().join("store.sqlite-shm");
    fs::write(&cold_path, &main_bytes).unwrap();
    fs::write(&cold_wal, &wal_bytes).unwrap();
    fs::write(&cold_shm, &stale_shm_bytes).unwrap();
    fs::set_permissions(&cold_path, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(&cold_wal, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(&cold_shm, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(cold_dir.path(), fs::Permissions::from_mode(0o500)).unwrap();

    let ro = Store::open_readonly(&cold_path).unwrap();
    assert_eq!(
        ro.checkpoint("stale-shm-run", &fk1).unwrap().as_deref(),
        Some(b"durable-v1".as_slice())
    );
    assert_eq!(
        ro.checkpoint("stale-shm-run", &fk2).unwrap().as_deref(),
        Some(b"durable-v2".as_slice()),
        "cold Store with valid-but-stale abandoned -shm must recover all durable WAL commits like SQLite"
    );
    drop(ro);

    fs::set_permissions(cold_dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&cold_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&cold_wal, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&cold_shm, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&cold_path).unwrap(), main_bytes);
    assert_eq!(fs::read(&cold_wal).unwrap(), wal_bytes);
    assert_eq!(
        fs::read(&cold_shm).unwrap(),
        stale_shm_bytes,
        "read-only cold recovery must leave stale abandoned -shm bytes untouched"
    );
}

#[test]
fn open_readonly_concurrent_with_last_local_writer_close_never_deadlocks() {
    for round in 0..5 {
        let dir = tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let fk = FrameKey::new(format!("fk1:close-race@{round}/$exit")).unwrap();

        let mut writer = Store::create(&path).unwrap();
        writer.record_run("close-race", &header()).unwrap();
        writer
            .record_checkpoint("close-race", &fk, b"committed-before-close")
            .unwrap();

        // Populate RETAINED_FDS for both `store.sqlite` and `-shm` while the writer is live.
        let initial = Store::open_readonly(&path).unwrap();
        assert_eq!(
            initial.checkpoint("close-race", &fk).unwrap().as_deref(),
            Some(b"committed-before-close".as_slice())
        );
        drop(initial);

        // Synchronize the reader to start RIGHT AFTER the last local writer's SQLite
        // cleanup has unlinked `-shm` while the writer is still holding `openers` before
        // releasing it and calling `prune_unlinked_shm_readers()`.
        let (unlinked_tx, unlinked_rx) = std::sync::mpsc::channel();
        let (reader_done_tx, reader_done_rx) = std::sync::mpsc::channel();
        let reader_path = path.clone();
        let reader_fk = fk.clone();
        let reader = std::thread::spawn(move || {
            unlinked_rx.recv().unwrap();
            let ro = Store::open_readonly(&reader_path).unwrap();
            let cp = ro.checkpoint("close-race", &reader_fk).unwrap();
            reader_done_tx.send(cp).unwrap();
        });

        let writer_thread = std::thread::spawn(move || {
            let mut tx = Some(unlinked_tx);
            super::schema::with_after_last_writer_cleanup_hook(
                move || {
                    if let Some(tx) = tx.take() {
                        let _ = tx.send(());
                        // Hold `openers` briefly while the reader observes the newly
                        // absent `-shm` and calls into `probe_readonly_state` / `local_opener_state`.
                        std::thread::sleep(std::time::Duration::from_millis(30));
                    }
                },
                || {
                    drop(writer);
                },
            );
        });

        let cp = reader_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("read-only open deadlocked with last local writer close");
        assert_eq!(cp.as_deref(), Some(b"committed-before-close".as_slice()));
        writer_thread.join().unwrap();
        reader.join().unwrap();
    }
}

#[test]
fn open_readonly_rejected_wal_probe_preserves_other_connection_locks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let wal_path = dir.path().join("store.sqlite-wal");

    // Create and cleanly close a valid Store so `-wal` and `-shm` are absent.
    {
        let mut store = Store::create(&path).unwrap();
        store.record_run("wal-lock-run", &header()).unwrap();
    }
    assert!(!wal_path.exists());

    // Create a private SQLite database occupying the `-wal` pathname and hold an active
    // transaction on it through an unregistered same-process `rusqlite::Connection`.
    let other_conn = rusqlite::Connection::open(&wal_path).unwrap();
    other_conn
        .execute_batch("CREATE TABLE t (x INTEGER); BEGIN IMMEDIATE; INSERT INTO t VALUES (1);")
        .unwrap();

    let chmod_child = |mode: &str| {
        let out = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import os, sys; os.chmod(sys.argv[1], int(sys.argv[2], 8))",
            ])
            .arg(&wal_path)
            .arg(mode)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let assert_other_db_locked = || {
        let lock_check = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, sys
with open(sys.argv[1], 'rb+') as f:
    try:
        fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, 512, 0x40000000)
    except BlockingIOError:
        sys.exit(0)
    sys.exit('other SQLite connection POSIX lock was dropped on -wal path')",
            ])
            .arg(&wal_path)
            .output()
            .unwrap();
        assert!(lock_check.status.success(), "{lock_check:?}");
    };

    chmod_child("0600");
    assert_other_db_locked();

    // 1. Rejected malformed WAL header must NOT close the descriptor or drop POSIX locks.
    assert!(matches!(
        Store::open_readonly(&path),
        Err(Error::Unrecognized)
    ));
    assert_other_db_locked();

    // 2. Rejected privacy probe (`0644`) must NOT close the descriptor or drop POSIX locks.
    chmod_child("0644");
    assert!(matches!(
        Store::open_readonly(&path),
        Err(Error::NotPrivate(_))
    ));
    assert_other_db_locked();

    chmod_child("0600");
    other_conn.execute_batch("COMMIT;").unwrap();
    drop(other_conn);
}

#[test]
fn decoded_frame_and_scope_keys_are_validated() {
    let scope = super::MemoryScopeKey::for_run("run").unwrap();
    let frame = FrameKey::new("fk1:step").unwrap();
    let encoded = serde_json::to_string(&(&frame, &scope)).unwrap();
    assert_eq!(
        serde_json::from_str::<(FrameKey, super::MemoryScopeKey)>(&encoded).unwrap(),
        (frame, scope)
    );
    for frame in ["", "step", "fk1:"] {
        assert!(serde_json::from_value::<FrameKey>(frame.into()).is_err());
    }
    for scope in ["", "sha256:", "sha256:AB"] {
        assert!(serde_json::from_value::<super::MemoryScopeKey>(scope.into()).is_err());
    }
}
