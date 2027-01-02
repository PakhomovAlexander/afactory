use super::*;
use std::{
    os::{fd::OwnedFd, unix::fs::DirBuilderExt, unix::net::UnixListener},
    process::Command,
};

pub(super) fn connected_pair(issuer: u32) -> Result<(Channel, UnixStream)> {
    // Exercise the same peer-credential APIs as a socket-activated service.
    // Some platforms do not attach those credentials to socketpair(2).
    let dir = tempfile::tempdir().map_err(|_| UNAVAILABLE)?;
    let path = dir.path().join("i");
    let listener = UnixListener::bind(&path).map_err(|_| UNAVAILABLE)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).map_err(|_| UNAVAILABLE)?;
    let runner = connect_listener(&path, issuer)?;
    let (socket, _) = listener.accept().map_err(|_| UNAVAILABLE)?;
    Ok((runner, socket))
}

#[test]
fn service_identities_and_listener_are_restricted() {
    assert!(!independent_services(0, 42));
    assert!(!independent_services(42, 0));
    assert!(!independent_services(42, 42));
    assert!(independent_services(42, 43));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("i");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    let uid = nix::unistd::geteuid().as_raw();
    assert_eq!(connect_listener(&path, uid).unwrap_err(), UNAVAILABLE);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    if uid != 0 {
        assert_eq!(connect_listener(&path, uid + 1).unwrap_err(), UNAVAILABLE);
    }
    let client = connect_listener(&path, uid).unwrap();
    let (accepted, _) = listener.accept().unwrap();
    assert_eq!(peer_uid(&client.socket), Ok(uid));
    assert_eq!(peer_uid(&accepted), Ok(uid));
}

fn fixture(root: &Path, runner: u32) -> Vec<u8> {
    for name in ["records", "issued"] {
        fs::DirBuilder::new()
            .mode(0o750)
            .create(root.join(name))
            .unwrap();
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o750)).unwrap();
    }
    // The same public test vector used in the protected lifecycle tests.
    let sample = [1u8; 32];
    fs::write(root.join("execution.key"), sample).unwrap();
    fs::set_permissions(
        root.join("execution.key"),
        fs::Permissions::from_mode(0o400),
    )
    .unwrap();
    let policy = serde_json::json!({"providers":{},"run_ceiling":{"cost_microusd":0,"tokens":0},
        "required_ir_digest":digest(b"ir"),"outputs_digest":digest(b"outputs")});
    let job = serde_json::json!({
        "schema":"afl/execution-job@1","job_id":"job-1","entrypoint":"example",
        "challenge":digest(b"trigger"),"runner":"test","repository":"local/example",
        "pin_digest":digest(b"pin"),"source_digest":digest(b"source"),
        "closure_digest":digest(b"closure"),"ir_digest":digest(b"ir"),
        "inputs_digest":digest(b"inputs"),"policy_digest":canonical_digest(&policy).unwrap(),
        "expires_at_ms":4_070_908_800_000_i64,"required_effects":[]
    });
    let authority = serde_json::json!({
        "schema":"afl/execution-authority@1","admitted":true,"runner_uid":runner,
        "issuer_uid":nix::unistd::geteuid().as_raw(),"checkpoint_ms":null,
        "verification_key":SigningKey::from_bytes(&sample).verifying_key().to_bytes(),
        "policy":policy,"job":job
    });
    fs::write(root.join("active.json"), authority.to_string()).unwrap();
    let mut request = vec![PREFLIGHT];
    request.extend_from_slice(canonical_digest(&job).unwrap().as_bytes());
    request
}

fn child(root: &Path, test: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.arg("--exact")
        .arg(format!("lang::managed::issuer::tests::{test}"))
        .env("AF_TEST_EXECUTION_ROOT", root)
        .env("AF_TEST_ISSUER_CHILD", "1");
    cmd
}

fn fixture_child(test: &str) -> Option<tempfile::TempDir> {
    if std::env::var_os("AF_TEST_ISSUER_CHILD").is_some() {
        assert!(std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some());
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path(), nix::unistd::geteuid().as_raw());
    let output = child(dir.path(), test).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    Some(dir)
}

#[test]
fn issuer_separates_runner_and_key_custody() {
    if fixture_child("issuer_separates_runner_and_key_custody").is_some() {
        return;
    }
    let mut access = active().unwrap();
    let path = access.root.join("execution.key");
    assert!(access.issuer_key().is_ok());
    for mode in [0o600, 0o440, 0o404] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(matches!(access.issuer_key(), Err(UNAVAILABLE)));
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    // Apply the production checks to distinct sample service identities
    // without switching the test process to another account.
    access.runner_uid = 42;
    access.issuer_uid = 43;
    assert_eq!(access.authenticate(42, 43), Ok(()));
    for (peer, local) in [(43, 42), (43, 43), (42, 42), (0, 43), (42, 0)] {
        assert_eq!(access.authenticate(peer, local), Err(DENIED));
    }
    access.issuer_uid = nix::unistd::geteuid().as_raw() + 1;
    assert!(matches!(access.issuer_key(), Err(DENIED)));
}

#[test]
fn activated_issuer_authenticates_runner_on_stdin() {
    if std::env::var_os("AF_TEST_ISSUER_CHILD").is_some() {
        assert!(std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some());
        std::process::exit(issuer_main());
    }
    let uid = nix::unistd::geteuid().as_raw();
    for runner in [uid, uid + 1] {
        let dir = tempfile::tempdir().unwrap();
        let request = fixture(dir.path(), runner);
        let (client, socket) = connected_pair(uid).unwrap();
        client.send(&request).unwrap();
        let status = child(dir.path(), "activated_issuer_authenticates_runner_on_stdin")
            .stdin(OwnedFd::from(socket))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(i32::from(uid != runner)));
        let mut ack = [0u8];
        if uid == runner {
            client.receive(&mut ack).unwrap();
            assert_eq!(ack, [PREFLIGHT]);
        } else {
            assert!(client.receive(&mut ack).is_err());
        }
    }
}

fn seal(access: &Access, issue_time: impl FnOnce() -> Result<i64>) -> Result<()> {
    let (runner, issuer) = connected_pair(access.issuer_uid)?;
    runner.send(&access.wake(SEAL)?).unwrap();
    serve(issuer, issue_time)?;
    let mut ack = [0u8];
    runner.receive(&mut ack).unwrap();
    assert_eq!(ack, [SEAL]);
    Ok(())
}

fn stage(access: &Access, run: &str, result: &[u8], effects: &[receipt::Effect]) {
    let dir = access.directory().unwrap();
    fs::DirBuilder::new().mode(0o750).create(&dir).unwrap();
    exchange::prepare_job_directory(&dir, access.runner_uid).unwrap();
    publish(&dir, "claim", &access.claim_bytes(run).unwrap()).unwrap();
    publish(&dir, "result", result).unwrap();
    let ready = serde_json::to_vec(&(run, digest(result), effects)).unwrap();
    publish(&dir, "ready", &ready).unwrap();
}

#[test]
fn equivalent_json_is_not_the_committed_manifest() {
    if fixture_child("equivalent_json_is_not_the_committed_manifest").is_some() {
        return;
    }
    let access = active().unwrap();
    let run = "run-example";
    stage(&access, run, b"42", &[]);
    let ready = access.directory().unwrap().join("ready");
    let proof = access.issued().unwrap().join(&access.job.job_id);
    let native = fs::read_to_string(&ready).unwrap();
    let variants = [
        format!("{native}\n"),
        native.replace("run-example", r"run-\u0065xample"),
    ];
    for invalid in &variants {
        fs::write(&ready, invalid).unwrap();
        assert_eq!(access.read_artifacts().unwrap_err(), BAD_RECORD);
        assert_eq!(
            seal(&access, || panic!("non-native manifest reached signing")),
            Err(BAD_RECORD)
        );
        assert!(!proof.exists());
    }
    fs::write(&ready, &native).unwrap();
    seal(&access, clock).unwrap();
    let original = fs::read(&proof).unwrap();
    for invalid in &variants {
        fs::write(&ready, invalid).unwrap();
        assert_eq!(access.read_artifacts().unwrap_err(), BAD_RECORD);
        assert_eq!(access.verified_result(Some(run)).unwrap_err(), BAD_RECORD);
        assert_eq!(seal(&access, clock), Err(BAD_RECORD));
        assert_eq!(fs::read(&proof).unwrap(), original);
    }
}

#[test]
fn matching_manifest_cannot_authorize_noncanonical_or_invalid_json() {
    if fixture_child("matching_manifest_cannot_authorize_noncanonical_or_invalid_json").is_some() {
        return;
    }
    let access = active().unwrap();
    let key = access.issuer_key().unwrap();
    let run = "run-example";
    let dir = access.directory().unwrap();
    let issued = access.issued().unwrap();
    let path = issued.join(&access.job.job_id);
    stage(&access, run, b"42", &[]);
    for (index, bytes) in [
        &b"{\"value\":4}\n"[..],
        br#"{ "value": 4 }"#,
        br#"{"a":1,"a":2}"#,
        br#"{"z":1,"a":2}"#,
        b"not JSON",
        b"\xff",
    ]
    .into_iter()
    .enumerate()
    {
        let ready =
            serde_json::to_vec(&(run, digest(bytes), Vec::<receipt::Effect>::new())).unwrap();
        fs::write(dir.join("result"), bytes).unwrap();
        fs::write(dir.join("ready"), ready).unwrap();
        assert_eq!(access.read_artifacts().unwrap_err(), BAD_RECORD);
        assert_eq!(
            seal(&access, || panic!("must refuse before signing")),
            Err(BAD_RECORD)
        );
        assert!(!path.exists());
        // Reproduce a previously issued, correctly signed proof of exactly
        // these malformed bytes. Both recovery and reading must refuse it.
        let bundle =
            receipt::issue(&access.job, run, vec![], bytes, clock().unwrap(), &key).unwrap();
        publish(&issued, &access.job.job_id, &bundle).unwrap();
        assert_eq!(access.read_artifacts().unwrap_err(), BAD_RECORD);
        assert_eq!(seal(&access, clock), Err(BAD_RECORD));
        assert_eq!(fs::read(&path).unwrap(), bundle);
        fs::rename(&path, issued.join(format!("withheld-{index}"))).unwrap();
    }
    assert_eq!(
        Access::validate_result(&vec![0; MAX_RESULT_BYTES + 1]),
        Err("E_SIZE_LIMIT")
    );
}

#[test]
fn live_reader_finishes_interrupted_publication_before_acceptance() {
    if fixture_child("live_reader_finishes_interrupted_publication_before_acceptance").is_some() {
        return;
    }
    let access = active().unwrap();
    let run = "run-example";
    let result = b"42";
    stage(&access, run, result, &[]);
    let issued = access.issued().unwrap();
    let path = issued.join(&access.job.job_id);
    let key = access.issuer_key().unwrap();
    let bundle = receipt::issue(&access.job, run, vec![], result, clock().unwrap(), &key).unwrap();
    // Stop at the same point as a publisher interrupted immediately after
    // persist_noclobber. The file was synced, its parent directory was not.
    let staged = stage_record(&issued, &bundle).unwrap();
    staged.persist_noclobber(&path).unwrap();
    let failed = access.read_with_sync(None, |dir| {
        assert_eq!(dir, issued);
        assert_eq!(fs::read(&path).unwrap(), bundle);
        Err(UNAVAILABLE)
    });
    assert_eq!(failed.unwrap_err(), UNAVAILABLE);
    let accepted = access.read_artifacts().unwrap();
    assert_eq!(accepted.bundle, bundle);
    assert_eq!(accepted.proof.run_id(), run);
    seal(&access, || panic!("must preserve the accepted receipt")).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bundle);
    let revoked = access.read_with_sync(None, |dir| {
        sync_directory(dir)?;
        let path = access.root.join("active.json");
        let mut grant: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        grant["admitted"] = false.into();
        fs::write(path, grant.to_string()).unwrap();
        Ok(())
    });
    assert_eq!(revoked.unwrap_err(), DENIED);
}

#[test]
fn live_reader_and_issuer_reject_conflicting_response_observations() {
    use crate::lang::execution::{self, Command as Execution};

    if fixture_child("live_reader_and_issuer_reject_conflicting_response_observations").is_some() {
        return;
    }
    let run = "run-example";
    let result = b"42";
    let mut effect = receipt::Effect {
        frame: "fk1:example".into(),
        operation: "agent.run".into(),
        request_digest: digest(b"request"),
        response_digest: digest(b"observed"),
    };
    let path = control().join("active.json");
    let mut grant: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    grant["job"]["required_effects"] = serde_json::json!([{
        "frame":effect.frame, "operation":effect.operation, "request_digest":effect.request_digest
    }]);
    fs::write(path, grant.to_string()).unwrap();
    let access = active().unwrap();
    stage(&access, run, result, std::slice::from_ref(&effect));
    seal(&access, clock).unwrap();
    let committed = access.read_artifacts().unwrap();
    assert!(committed.proof.requirements_met());
    assert_eq!(committed.proof.effects(), std::slice::from_ref(&effect));
    // Keep the same run, output digest and required operation. Change only
    // the recorded response while leaving the signed observations intact.
    effect.response_digest = digest(b"other");
    let ready = serde_json::to_vec(&(run, digest(result), [effect])).unwrap();
    fs::write(access.directory().unwrap().join("ready"), ready).unwrap();
    assert_eq!(access.read_artifacts().unwrap_err(), BAD_RECORD);
    assert_eq!(access.verified_result(Some(run)).unwrap_err(), BAD_RECORD);
    assert_eq!(seal(&access, clock), Err(BAD_RECORD));
    let out = access.root.join("export");
    for cmd in [
        Execution::Verify {
            job: access.job.job_id.clone(),
            bundle: None,
            result: None,
            source: None,
            offline: false,
            json: true,
        },
        Execution::Export {
            job: access.job.job_id.clone(),
            out: out.clone(),
            json: true,
        },
    ] {
        assert_eq!(execution::run(&cmd), 1);
    }
    assert!(!out.exists());
    let path = access.issued().unwrap().join(&access.job.job_id);
    assert_eq!(fs::read(path).unwrap(), committed.bundle);
}

#[test]
fn concurrent_seals_verify_the_committed_winner() {
    if let Some(dir) = fixture_child("concurrent_seals_verify_the_committed_winner") {
        assert!(dir.path().join("issued/job-1").is_file());
        return;
    }
    let access = active().unwrap();
    let key = access.issuer_key().unwrap();
    let run = "run-example";
    let result = b"42";
    stage(&access, run, result, &[]);
    // Both requests observe an empty slot. Complete the second request
    // before the first signs, with different timestamps and no timing sleeps.
    let now = clock().unwrap();
    seal(&access, || {
        seal(&access, || Ok(now - 1))?;
        Ok(now)
    })
    .unwrap();
    let path = access.issued().unwrap().join("job-1");
    let bytes = fs::read(&path).unwrap();
    let winner =
        receipt::verify(&access.job, &bytes, result, clock().unwrap(), &access.key).unwrap();
    assert_eq!(winner.issued_at_ms(), now - 1);
    seal(&access, || panic!("already sealed")).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let other = receipt::issue(&access.job, "run-other", vec![], result, now, &key).unwrap();
    fs::write(&path, &other).unwrap();
    assert_eq!(seal(&access, clock), Err(MISMATCH));
    assert_eq!(fs::read(&path).unwrap(), other);
    fs::write(&path, b"invalid").unwrap();
    assert!(seal(&access, clock).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"invalid");
}
