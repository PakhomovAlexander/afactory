//! Synthetic end-to-end execution with the real CLI, reducer and Store.
use super::*;
use crate::lang::managed::{CLAIM_SCHEMA, canonical_digest};
use std::os::unix::fs::PermissionsExt;

mod recovery;

const RUN: &[&str] = &["run", "pipeline.afl", "--inputs", "inputs.json"];
const VERIFY: &[&str] = &["execution", "verify", "--job", "job-1"];
const INPUT: &str = r#"{"count":3}"#;

impl Fixture {
    pub(super) fn protected(&self, args: &[&str]) -> Command {
        let mut cmd = self.command(args);
        // Like the production /private/etc root, avoid the macOS /var symlink.
        cmd.env(
            "AF_TEST_EXECUTION_ROOT",
            self.dir.path().canonicalize().unwrap().join("control"),
        );
        cmd
    }
    pub(super) fn checked(&self, args: &[&str], exit: i32) -> Value {
        Self::json_output(args, exit, self.protected(args).output().unwrap())
    }
    pub(super) fn activate(&self, doc: &Value) {
        self.write("control/active.json", &doc.to_string());
    }
    pub(super) fn assert_unclaimed(&self) {
        let records = self.dir.path().join("control/records");
        assert_eq!(fs::read_dir(&records).unwrap().count(), 1);
        let db = rusqlite::Connection::open_with_flags(
            records.join(".claims.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let spent: i64 = db
            .query_row("SELECT count(*) FROM spent", [], |row| row.get(0))
            .unwrap();
        assert_eq!(spent, 0);
    }
}

fn prepared() -> (Fixture, Value) {
    fixture_for(
        &SIMPLE.replace(
            "  let next",
            "  limits { max_wall: 2m, max_active_wall: 30s }\n  let next",
        ),
        "simple",
        INPUT,
    )
}

fn fixture_for(source: &str, entrypoint: &str, input: &str) -> (Fixture, Value) {
    let mut f = Fixture::new();
    f.utc_ms = Some(1_850_000_000_000);
    f.fixed_clock = true;
    let mut host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    host.push_str("\n[execution.clock]\nmax_slew_ppm = 100\nutc_error_ms = 25\n[execution.run_ceiling]\ncost_microusd = 0\ntokens = 0\n");
    f.write("host.toml", &host);
    if entrypoint == "unavailable" {
        f.write(
            "env.toml",
            r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 100500
[providers.fixture]
backend = "afl-https-inference"
endpoint = "https://fixture.invalid/inference"
model = "fixture-model"
reasoning_effort = "low"
max_attempt_cost_usd = 0.25
budget_enforcement = "hard"
credential_ref = "fixture://afl"
"#,
        );
    }
    let authority = enroll(&f, source, entrypoint, input);
    (f, authority)
}

pub(super) fn enroll(f: &Fixture, source: &str, entrypoint: &str, input: &str) -> Value {
    f.write("inputs.json", input);
    let pin_id = f.pin(source, false);
    let state = State(f.dir.path().join("state/afl"));
    let (pin, _) = LoadedPin::locator(&state, &pin_id).unwrap();
    let loaded = package::load(&pin.source, LockMode::Require).unwrap();
    let outputs = loaded.compile("pipeline.afl", None).unwrap().ir.outputs;
    let policy = json!({"providers":{},"run_ceiling":{"cost_microusd":0,"tokens":0},
        "required_ir_digest":pin.ir_digest,
        "outputs_digest":canonical_digest(&outputs).unwrap()});
    let root = f.dir.path().join("control");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o750)
        .create(root.join("records"))
        .unwrap();
    // Service enrollment precedes the first grant. Never repeat on activation.
    f.write("control/release.lock", "");
    let index = root.join("records/.claims.sqlite");
    fs::File::create_new(&index).unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    rusqlite::Connection::open(&index)
        .unwrap()
        .execute_batch(CLAIM_SCHEMA)
        .unwrap();
    fs::rename(state.0, root.join("afl")).unwrap();
    fs::DirBuilder::new()
        .mode(0o750)
        .create(root.join("issued"))
        .unwrap();
    for name in ["records", "issued"] {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o750)).unwrap();
    }
    // Fixed public test vector in a private temporary fixture.
    let sample = [1u8; 32];
    fs::write(root.join("execution.key"), sample).unwrap();
    fs::set_permissions(
        root.join("execution.key"),
        fs::Permissions::from_mode(0o400),
    )
    .unwrap();
    json!({
        "schema":"afl/execution-authority@1","admitted":true,
        "runner_uid":nix::unistd::geteuid().as_raw(),
        "issuer_uid":nix::unistd::geteuid().as_raw(),
        "verification_key":SigningKey::from_bytes(&sample).verifying_key().to_bytes(),
        "policy":policy,"checkpoint_ms":null,
        "job":{"schema":"afl/execution-job@1","job_id":"job-1","entrypoint":entrypoint,"challenge":digest(b"trigger"),
            "runner":"test","repository":"local/example","pin_digest":pin_id,
            "source_digest":pin.source_digest,"closure_digest":pin.closure_digest,
            "ir_digest":pin.ir_digest,"inputs_digest":digest(input.as_bytes()),
            "policy_digest":canonical_digest(&policy).unwrap(),
            "expires_at_ms":4_070_908_800_000_i64,"required_effects":[]}
    })
}

pub(in crate::lang::lifecycle) fn change_authority_at(point: &str) {
    if std::env::var("AF_TEST_REPLACE_ADMISSION_AT").as_deref() == Ok(point) {
        let root = PathBuf::from(std::env::var_os("AF_TEST_EXECUTION_ROOT").unwrap());
        if root.join("replacement.toml").exists() {
            fs::rename(
                root.join("replacement.toml"),
                std::env::var_os("AF_TEST_AFL_HOST_FILE").unwrap(),
            )
            .unwrap();
        } else {
            fs::rename(root.join("replacement.json"), root.join("active.json")).unwrap();
        }
    }
}

pub(in crate::lang::lifecycle) fn change_provider_after_preflight() {
    if std::env::var_os("AF_TEST_HIDE_BEARER_AFTER_PREFLIGHT").is_some() {
        let control = PathBuf::from(std::env::var_os("AF_TEST_EXECUTION_ROOT").unwrap());
        let root = control.parent().unwrap();
        fs::rename(root.join("bearer"), root.join("saved-bearer")).unwrap();
    }
}

fn require_signed_inputs(f: &Fixture) {
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "host.toml",
        &format!("require_inputs_signature = true\n{host}"),
    );
}

#[test]
fn managed_run_and_start_authenticate_exact_inputs_without_user_signing() {
    for use_start in [false, true] {
        let (f, doc) = prepared();
        require_signed_inputs(&f);
        let pin = doc["job"]["pin_digest"].as_str().unwrap();
        let start = ["start", pin, "--inputs", "inputs.json", "--job", "job-1"];
        let args = if use_start { &start } else { RUN };
        let mut denied = doc.clone();
        denied["admitted"] = json!(false);
        f.activate(&denied);
        assert_eq!(f.checked(args, 3)["code"], "E_OWNER_DENIED");

        f.activate(&doc);
        // A trailing LF is canonical too, but changes the authorized bytes.
        f.write("inputs.json", &format!("{INPUT}\n"));
        assert_eq!(f.checked(args, 1)["code"], "E_SUBJECT_MISMATCH");
        f.write("inputs.json", INPUT);
        if use_start {
            let wrong = sign(&f.starter, b"other inputs");
            let mut signed = start.to_vec();
            signed.extend(["--inputs-signature", &wrong]);
            assert_eq!(f.checked(&signed, 3)["publish"], false);
        }
        let root = f.dir.path().join("control");
        f.assert_unclaimed();
        assert!(!root.join("afl/runs.sqlite").exists());

        let completed = f.checked(args, 0);
        assert_eq!(completed["execution_verified"], true);
        assert_eq!(completed["outputs"], json!({"value":4}));
        assert_eq!(f.checked(VERIFY, 0)["run_id"], completed["run_id"]);
    }
}

#[test]
fn ordinary_start_still_requires_a_signature_when_configured() {
    let f = Fixture::new();
    require_signed_inputs(&f);
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", INPUT);
    let mut start = vec!["start", &pin, "--inputs", "inputs.json"];
    f.json(&start, 3, None);
    let signature = sign(&f.starter, INPUT.as_bytes());
    start.extend(["--inputs-signature", &signature]);
    assert_eq!(f.json(&start, 0, None)["status"], "succeeded");
}

#[test]
fn missing_review_route_stops_before_start() {
    let (f, doc) = fixture_for(
        r#"afl 1
workflow unavailable {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.fixture
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step report = agent.run(agent: reviewer, context: candidate)
  outputs { value: report.blockers }
}"#,
        "unavailable",
        r#"{"excerpt":"Synthetic section 01"}"#,
    );
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
    assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
}

#[test]
fn unavailable_issuer_blocks_before_any_claim_or_input_release() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let root = f.dir.path().join("control");
    fs::set_permissions(
        root.join("execution.key"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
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
}

#[test]
fn no_admission_no_launch_or_output_even_with_local_approval() {
    let (f, mut doc) = prepared();
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_REQUIRED");
    doc["admitted"] = json!(false);
    f.activate(&doc);
    for args in [RUN, VERIFY, &["run", "pipeline.afl", "--approve-once"]] {
        let denied = f.checked(args, 3);
        assert_eq!(denied["code"], "E_OWNER_DENIED");
        assert_eq!(denied["publish"], false);
        assert!(denied.get("outputs").is_none());
    }
    doc["admitted"] = json!(true);
    doc["job"]["expires_at_ms"] = json!(123);
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_EXPIRED");
    f.assert_unclaimed();
}

#[test]
fn withdrawal_after_preparing_a_live_response_withholds_every_result() {
    for command in [
        "run", "status", "wait", "watch", "trace", "resume", "verify", "export",
    ] {
        let (f, mut doc) = prepared();
        f.activate(&doc);
        let mut args = RUN.to_vec();
        let completed;
        if command != "run" {
            completed = f.checked(RUN, 0);
            args = match command {
                "verify" => VERIFY.to_vec(),
                "export" => vec![
                    "execution",
                    "export",
                    "--job",
                    "job-1",
                    "--out",
                    "proof.json",
                ],
                _ => vec![command, completed["run_id"].as_str().unwrap()],
            };
        }
        doc["admitted"] = json!(false);
        f.write("control/replacement.json", &doc.to_string());
        let output = f
            .protected(&args)
            .env("AF_TEST_WITHDRAW_BEFORE_RESULT_RELEASE", "1")
            .output()
            .unwrap();
        let denied = Fixture::json_output(&args, 3, output);
        assert_eq!(denied["code"], "E_OWNER_DENIED", "{command}");
        assert_eq!(denied["publish"], false);
        assert_ne!(denied["execution_verified"], true);
        assert!(denied.get("outputs").is_none());
        assert!(denied["result_sha256"].is_null());
        assert!(denied["bundle_sha256"].is_null());
        assert!(!f.dir.path().join("proof.json").exists());
        assert!(!f.dir.path().join("control/replacement.json").exists());
    }
}

#[test]
fn admitted_native_run_is_verifiable_once_and_can_be_rechecked() {
    let (f, mut doc) = prepared();
    f.activate(&doc);
    let completed = f.checked(RUN, 0);
    assert_eq!(completed["outputs"], json!({"value":4}));
    assert_eq!(completed["execution_verified"], true);
    let id = completed["run_id"].as_str().unwrap();
    assert_eq!(f.checked(&["status", id], 0), completed);
    assert_eq!(f.checked(&["wait", id], 0), completed);
    let reference = digest(b"private");
    for args in [
        &["status", id, "--revise-state"][..],
        &["doctor", "--state-dir", "control/afl"],
        &["artifact", "list", id],
        &["artifact", "export", id, &reference, "--out", "private.bin"],
    ] {
        let response = f.checked(args, 3);
        assert_eq!(response["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
        assert!(response.get("outputs").is_none());
    }
    assert!(!f.dir.path().join("private.bin").exists());
    assert_eq!(f.checked(&["resume", id], 0), completed);
    assert_eq!(execution_files(&f), 1);
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    assert_eq!(execution_files(&f), 1);
    assert_eq!(
        f.checked(
            &[
                "execution",
                "verify",
                "--job",
                "job-1",
                "--source",
                "pipeline.afl"
            ],
            0
        )["run_id"],
        id
    );
    let export = &[
        "execution",
        "export",
        "--job",
        "job-1",
        "--out",
        "proof.json",
    ];
    assert_eq!(f.checked(export, 0)["verdict"], "exported");
    assert_eq!(f.checked(export, 3)["code"], "E_EXPORT_FAILED");
    let mut delivered = VERIFY.to_vec();
    delivered.extend(["--bundle", "proof.json", "--result", "result.json"]);
    f.write("result.json", r#"{"value":4}"#);
    let report = f.checked(&delivered, 0);
    assert_eq!(report["verdict"], "verified");
    assert_eq!(report["publish"], false);
    let mut history = doc.clone();
    history["checkpoint_ms"] = report["issued_at_ms"].clone();
    fs::create_dir(f.dir.path().join("control/history")).unwrap();
    f.write("control/history/job-1.json", &history.to_string());
    f.write("result.json", r#"{"value":5}"#);
    assert_eq!(f.checked(&delivered, 1)["code"], "E_SUBJECT_MISMATCH");
    doc["admitted"] = json!(false);
    f.activate(&doc);
    assert_eq!(f.checked(&delivered, 3)["code"], "E_OWNER_DENIED");
    assert_eq!(f.checked(&["status", id], 3)["code"], "E_OWNER_DENIED");
    delivered.push("--offline");
    assert_eq!(f.checked(&delivered, 1)["execution_verified"], false);
    f.write("result.json", r#"{"value":4}"#);
    assert_eq!(f.checked(&delivered, 4)["verdict"], "historical");
    doc["admitted"] = json!(true);
    doc["job"]["job_id"] = json!("job-2");
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
}

pub(super) fn execution_files(f: &Fixture) -> usize {
    fs::read_dir(f.dir.path().join("control/afl"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with("execution-"))
        .count()
}

#[test]
fn mismatched_subject_or_policy_never_consumes_admission() {
    let (f, doc) = prepared();
    for field in [
        "inputs_digest",
        "ir_digest",
        "closure_digest",
        "source_digest",
    ] {
        let mut wrong = doc.clone();
        wrong["job"][field] = json!(digest(b"changed"));
        f.activate(&wrong);
        assert_eq!(f.checked(RUN, 1)["code"], "E_SUBJECT_MISMATCH");
    }
    let mut wrong = doc.clone();
    wrong["policy"]["outputs_digest"] = json!(digest(b"changed"));
    f.activate(&wrong);
    assert_eq!(f.checked(RUN, 3)["code"], "E_INVALID_ADMISSION");
    wrong["job"]["policy_digest"] = json!(canonical_digest(&wrong["policy"]).unwrap());
    f.activate(&wrong);
    assert_eq!(f.checked(RUN, 1)["code"], "E_SUBJECT_MISMATCH");
    let mut wrapper = doc.clone();
    wrapper["policy"]["required_ir_digest"] = json!(digest(b"approved graph"));
    wrapper["job"]["policy_digest"] = json!(canonical_digest(&wrapper["policy"]).unwrap());
    f.activate(&wrapper);
    assert_eq!(f.checked(RUN, 1)["code"], "E_SUBJECT_MISMATCH");
    f.activate(&doc);
    assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
    f.assert_unclaimed();
    assert_eq!(execution_files(&f), 0);
}

#[test]
fn explicit_job_does_not_fall_back_to_an_unmanaged_host() {
    let f = Fixture::new();
    let reply = f.checked(
        &["run", "absent.afl", "--job", "job-1", "--approve-once"],
        3,
    );
    assert_eq!(reply["code"], "E_ADMISSION_REQUIRED");
    assert!(!f.dir.path().join("state/afl").exists());
}

#[test]
fn a_signature_never_substitutes_for_missing_required_work() {
    let (f, mut doc) = prepared();
    doc["job"]["required_effects"] = json!([{"frame":"fk1:report","operation":"@std/agent@1.run@1","request_digest":digest(b"review this")}]);
    f.activate(&doc);
    // A pure workflow cannot meet this job. Reject it before spending the
    // grant, even if an older issuer could have signed an incomplete run.
    assert_eq!(f.checked(RUN, 1)["code"], "E_SUBJECT_MISMATCH");
    f.assert_unclaimed();
    assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
    let time = 1_700_000_000_000_i64;
    doc["checkpoint_ms"] = json!(time);
    fs::create_dir(f.dir.path().join("control/history")).unwrap();
    f.write("control/history/job-1.json", &doc.to_string());
    let result = r#"{"value":4}"#;
    let bundle = afl_engine::execution_receipt::issue(
        &serde_json::from_value(doc["job"].clone()).unwrap(),
        "run-incomplete",
        vec![],
        result.as_bytes(),
        time,
        &SigningKey::from_bytes(&[1; 32]),
    )
    .unwrap();
    fs::write(f.dir.path().join("proof.json"), bundle).unwrap();
    f.write("result.json", result);
    let mut offline = VERIFY.to_vec();
    offline.extend([
        "--offline",
        "--bundle",
        "proof.json",
        "--result",
        "result.json",
    ]);
    let check = f.checked(&offline, 1);
    assert_eq!(check["code"], "E_REQUIRED_WORK_MISSING");
    assert_eq!(check["execution_verified"], true);
    assert_eq!(check["requirements_met"], false);
    assert_eq!(check["publish"], false);
    assert!(check.get("outputs").is_none());
}

#[test]
fn interrupted_claim_spends_both_identifiers_before_staging_inputs() {
    for point in ["reserved", "created", "synced", "published"] {
        let (f, mut doc) = prepared();
        f.activate(&doc);
        let interrupted = f
            .protected(RUN)
            .env("AF_TEST_AFL_CLAIM_UMASK_077", "1")
            .env("AF_TEST_AFL_INTERRUPT_CLAIM", point)
            .output()
            .unwrap();
        assert_eq!(interrupted.status.code(), Some(86), "{point}");
        let root = f.dir.path().join("control");
        let dir = root.join("records/job-1");
        assert_eq!(dir.exists(), point == "published");
        assert_eq!(dir.join("claim").is_file(), point == "published");
        assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
        assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");

        // A new job cannot reuse the challenge. A new challenge cannot
        // reuse the job either, even before the job directory exists.
        doc["job"]["job_id"] = json!("job-2");
        f.activate(&doc);
        assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
        assert!(!root.join("records/job-2").exists());
        doc["job"]["job_id"] = json!("job-1");
        doc["job"]["challenge"] = json!(digest(b"fresh"));
        f.activate(&doc);
        assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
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

        // Neither rejected combination should consume the fresh pair.
        doc["job"]["job_id"] = json!("job-2");
        f.activate(&doc);
        assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
    }
}

#[test]
fn lost_index_after_reservation_never_reinitializes_spent_identifiers() {
    let (f, mut doc) = prepared();
    f.activate(&doc);
    let interrupted = f
        .protected(RUN)
        .env("AF_TEST_AFL_INTERRUPT_CLAIM", "reserved")
        .output()
        .unwrap();
    assert_eq!(interrupted.status.code(), Some(86));
    let root = f.dir.path().join("control");
    let records = root.join("records");
    let index = records.join(".claims.sqlite");
    fs::rename(&index, root.join("unavailable")).unwrap();
    assert_eq!(fs::read_dir(&records).unwrap().count(), 0);
    let original = doc["job"]["challenge"].clone();
    for (job, challenge) in [
        ("job-2", original),
        ("job-1", json!(digest(b"fresh"))),
        ("job-2", json!(digest(b"fresh"))),
    ] {
        doc["job"]["job_id"] = json!(job);
        doc["job"]["challenge"] = challenge;
        f.activate(&doc);
        assert_eq!(
            f.checked(RUN, 3)["code"],
            "E_EXECUTION_AUTHORITY_UNAVAILABLE"
        );
        assert_eq!(fs::read_dir(&records).unwrap().count(), 0);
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
    }
    // Recovery with the original state preserves the spent pair.
    fs::rename(root.join("unavailable"), &index).unwrap();
    doc["job"]["job_id"] = json!("job-1");
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
}

#[test]
fn missing_or_invalid_replay_schema_blocks_even_the_first_claim() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let root = f.dir.path().join("control");
    let index = root.join("records/.claims.sqlite");
    fs::rename(&index, root.join("original")).unwrap();
    assert_eq!(
        f.checked(RUN, 3)["code"],
        "E_EXECUTION_AUTHORITY_UNAVAILABLE"
    );
    assert!(!index.exists());
    fs::File::create_new(&index).unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    rusqlite::Connection::open(&index)
        .unwrap()
        .execute_batch("CREATE TABLE spent(job TEXT PRIMARY KEY, challenge TEXT) STRICT;")
        .unwrap();
    assert_eq!(
        f.checked(RUN, 3)["code"],
        "E_EXECUTION_AUTHORITY_UNAVAILABLE"
    );
    f.assert_unclaimed();
    fs::rename(root.join("original"), &index).unwrap();
    rusqlite::Connection::open(&index)
        .unwrap()
        .execute_batch("CREATE TRIGGER erase AFTER INSERT ON spent BEGIN DELETE FROM spent; END;")
        .unwrap();
    assert_eq!(
        f.checked(RUN, 3)["code"],
        "E_EXECUTION_AUTHORITY_UNAVAILABLE"
    );
    f.assert_unclaimed();
    assert!(!root.join("afl/runs.sqlite").exists());
}

#[test]
fn a_missing_claim_index_cannot_reset_a_populated_host() {
    let (f, mut doc) = prepared();
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
    let root = f.dir.path().join("control");
    let index = root.join("records/.claims.sqlite");
    fs::rename(&index, root.join("unavailable")).unwrap();
    doc["job"]["job_id"] = json!("job-2");
    f.activate(&doc);
    assert_eq!(
        f.checked(RUN, 3)["code"],
        "E_EXECUTION_AUTHORITY_UNAVAILABLE"
    );
    assert!(!index.exists());
    assert!(!root.join("records/job-2").exists());
    // An empty replacement is not a fresh installation either.
    fs::File::create(&index).unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        f.checked(RUN, 3)["code"],
        "E_EXECUTION_AUTHORITY_UNAVAILABLE"
    );
    assert!(!root.join("records/job-2").exists());
}

#[test]
fn principal_revoked_while_claiming_does_not_consume_the_job() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "control/replacement.toml",
        &host.replace(
            "revoked_principals = []",
            &format!("revoked_principals = [\"{STARTER}\"]"),
        ),
    );
    let output = f
        .protected(RUN)
        .env("AF_TEST_REPLACE_ADMISSION_AT", "claim-writer")
        .output()
        .unwrap();
    assert_eq!(
        Fixture::json_output(RUN, 3, output)["code"],
        "E_OWNER_DENIED"
    );
    f.assert_unclaimed();
    assert_eq!(execution_files(&f), 0);
    f.write("host.toml", &host);
    assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
}

#[test]
fn launch_requires_a_stable_available_controller_lock() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let path = f.dir.path().join("control/release.lock");
    let lock = fs::File::open(&path).unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    assert_eq!(f.checked(RUN, 3)["publish"], false);
    f.assert_unclaimed();
    drop(lock);
    fs::rename(&path, path.with_extension("held")).unwrap();
    assert_eq!(f.checked(RUN, 3)["publish"], false);
    f.assert_unclaimed();
    fs::rename(path.with_extension("held"), path).unwrap();
    assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
}

#[test]
fn principal_revoked_during_final_authority_read_stops_release() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "control/replacement.toml",
        &host.replace(
            "revoked_principals = []",
            &format!("revoked_principals = [\"{STARTER}\"]"),
        ),
    );
    let output = f
        .protected(RUN)
        .env("AF_TEST_REPLACE_ADMISSION_AT", "release-read")
        .output()
        .unwrap();
    assert_eq!(
        Fixture::json_output(RUN, 3, output)["code"],
        "E_OWNER_DENIED"
    );
    let root = f.dir.path().join("control");
    let claim = fs::read(root.join("records/job-1/claim")).unwrap();
    let (_, id, _): (Value, String, Value) = serde_json::from_slice(&claim).unwrap();
    let state = State(root.join("afl"));
    let inputs = format!("inputs-{}", digest_name(&digest(INPUT.as_bytes())).unwrap());
    assert!(!state.0.join(inputs).exists());
    assert!(approval::recorded_run(&state.store_readonly().unwrap(), &id).is_err());
    assert_eq!(execution_files(&f), 0);
    assert!(!root.join("issued/job-1").exists());
}

#[test]
fn changed_admission_stops_input_staging_or_actor_creation() {
    for (point, code) in [
        ("release-read", "E_OWNER_DENIED"),
        ("store", "E_OWNER_DENIED"),
        ("input-sync", "E_ADMISSION_EXPIRED"),
        ("inputs", "E_ADMISSION_EXPIRED"),
        ("actor-writer", "E_OWNER_DENIED"),
    ] {
        let (f, mut doc) = prepared();
        f.activate(&doc);
        if matches!(point, "store" | "actor-writer" | "release-read") {
            doc["admitted"] = json!(false);
        } else {
            doc["job"]["expires_at_ms"] = json!(1);
        }
        f.write("control/replacement.json", &doc.to_string());
        let response = f
            .protected(RUN)
            .env("AF_TEST_REPLACE_ADMISSION_AT", point)
            .output()
            .unwrap();
        assert_eq!(Fixture::json_output(RUN, 3, response)["code"], code);
        let root = f.dir.path().join("control");
        let claim = fs::read(root.join("records/job-1/claim")).unwrap();
        let (_, id, _): (Value, String, Value) = serde_json::from_slice(&claim).unwrap();
        let state = State(root.join("afl"));
        let inputs = format!("inputs-{}", digest_name(&digest(INPUT.as_bytes())).unwrap());
        assert_eq!(
            state.0.join(inputs).exists(),
            matches!(point, "inputs" | "actor-writer")
        );
        assert_eq!(execution_files(&f), 0);
        assert!(approval::recorded_run(&state.store_readonly().unwrap(), &id).is_err());
        let db = rusqlite::Connection::open_with_flags(
            state.store_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM requester_challenges", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(!root.join("issued/job-1").exists());
    }
}

#[test]
fn read_only_filesystem_context_is_not_a_protected_provider_call() {
    let source = r#"afl 1
workflow example {
  inputs { report: ArtifactRef }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reader {
    provider: env.fixture
    timeout: 5s
    read_only: true
    filesystem_access: read_only
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: []
    filesystem: { entries: { "report.md": { source: in.report, access: read_only } } }
    max_tokens: 2048
    on_overflow: fail
  }
  step report = agent.run(agent: reader, context: candidate)
  outputs { value: report.blockers }
}"#;
    for files in [true, false] {
        let program = source
            .lines()
            .filter(|line| files || !line.contains("filesystem"))
            .collect::<Vec<_>>()
            .join("\n");
        let compiled = afl_ir::compile("pipeline.afl", &program).unwrap();
        let call = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "call")
            .unwrap();
        assert_eq!(protected::supports_call(call), !files);
        if !files {
            for field in ["tools", "accepts"] {
                let mut altered = afl_ir::Opcode {
                    path: call.path.clone(),
                    op: call.op.clone(),
                    operands: call.operands.clone(),
                };
                altered.operands.as_object_mut().unwrap().remove(field);
                assert!(!protected::supports_call(&altered), "missing {field}");
                for invalid in [json!(false), json!(["shell"])] {
                    altered.operands[field] = invalid;
                    assert!(!protected::supports_call(&altered), "{field}");
                }
            }
            for (include, expected) in [
                ("[]", Some((2048, false))),
                ("[\"fixture prompt\"]", Some((2048, true))),
                ("[true]", None),
            ] {
                let compiled = afl_ir::compile(
                    "pipeline.afl",
                    &program.replace("include: []", &format!("include: {include}")),
                )
                .unwrap();
                let context = compiled
                    .ir
                    .opcodes
                    .iter()
                    .find(|op| op.op == "context")
                    .unwrap();
                assert_eq!(protected::checked_context(context), expected, "{context:?}");
            }
        }
    }
    let valid = json!({"mounts":{},"include":["hi"],"max_tokens":2048,"on_overflow":"fail"});
    assert!(protected::supports_resolved_context(&valid));
    for (field, invalid) in [
        ("mounts", json!({"report":"bytes"})),
        ("max_tokens", json!(0)),
        ("include", json!([false])),
        (
            "filesystem",
            json!({"entries":{"report.md":{"source":"report","access":"read_only"}}}),
        ),
    ] {
        let mut context = valid.clone();
        context[field] = invalid;
        assert!(!protected::supports_resolved_context(&context), "{field}");
    }
}

#[test]
fn standalone_memory_is_rejected_before_claim() {
    let source = SIMPLE.replace(
        "  let next",
        r#"  limits { max_wall: 2m, max_active_wall: 30s }
  memory kv_run : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  let next"#,
    );
    let (f, doc) = fixture_for(&source, "simple", INPUT);
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
    f.assert_unclaimed();
}

#[test]
fn terminal_failure_is_rejected_even_if_interrupted_before_publication() {
    let source = SIMPLE.replace(
        "  let next",
        r#"  limits { max_wall: 2m, max_active_wall: 30s }
  require in.count == 2 else cancel("private reason")
  let next"#,
    );
    for crash in [false, true] {
        let (f, doc) = fixture_for(&source, "simple", INPUT);
        f.activate(&doc);
        assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
        if crash {
            let launch = f
                .protected(RUN)
                .env("AF_TEST_AFL_INTERRUPT_AT_COMMIT", TERMINAL_FRAME)
                .output()
                .unwrap();
            assert_eq!(launch.status.code(), Some(86));
        } else {
            assert_eq!(f.checked(RUN, 1)["code"], "E_EXECUTION_FAILED");
        }
        let root = f.dir.path().join("control");
        let dir = root.join("records/job-1");
        let (_, id, _): (Value, String, Value) =
            serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
        for args in [VERIFY, &["status", &id], &["resume", &id], VERIFY] {
            let rejection = f.checked(args, 1);
            assert_eq!(rejection["code"], "E_EXECUTION_FAILED");
            assert_eq!(rejection["publish"], false);
            assert!(!rejection.to_string().contains("private reason"));
        }
        let failed = dir.join("failed");
        let original = fs::read_to_string(&failed).unwrap();
        for conflicting in [
            original.replace(
                &digest(&fs::read(dir.join("claim")).unwrap()),
                &digest(b"other claim"),
            ),
            original.replace("E_EXECUTION_FAILED", "E_UNCERTAIN_DISPATCH"),
        ] {
            assert_ne!(conflicting, original);
            fs::write(&failed, &conflicting).unwrap();
            assert_eq!(
                f.checked(&["resume", &id], 1)["code"],
                "E_INVALID_EXECUTION_PROOF"
            );
            assert_eq!(fs::read_to_string(&failed).unwrap(), conflicting);
        }
        fs::write(&failed, original).unwrap();
        assert_eq!(f.checked(&["resume", &id], 1)["code"], "E_EXECUTION_FAILED");
        assert!(!root.join("issued/job-1").exists());
        assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    }
}

#[test]
fn malformed_committed_artifacts_do_not_return_pending() {
    for path in ["issued/job-1", "records/job-1/result"] {
        let (f, doc) = prepared();
        f.activate(&doc);
        f.checked(RUN, 0);
        fs::write(f.dir.path().join("control").join(path), b"malformed").unwrap();
        assert_eq!(f.checked(VERIFY, 1)["code"], "E_INVALID_EXECUTION_PROOF");
    }
}

#[test]
fn crash_after_native_commit_can_only_repair_the_original_receipt() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let pin = doc["job"]["pin_digest"].as_str().unwrap();
    let launch = f
        .protected(&["start", pin, "--inputs", "inputs.json", "--job", "job-1"])
        .env("AF_TEST_AFL_INTERRUPT_AT_COMMIT", TERMINAL_FRAME)
        .output()
        .unwrap();
    assert_eq!(launch.status.code(), Some(86));
    let claim = fs::read(f.dir.path().join("control/records/job-1/claim")).unwrap();
    let (_, id, _): (Value, String, Value) = serde_json::from_slice(&claim).unwrap();
    assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    let resume = &["resume", &id];
    assert_eq!(f.checked(resume, 0)["run_id"], id);
    assert_eq!(f.checked(VERIFY, 0)["run_id"], id);
}

#[test]
fn restoring_withdrawn_authority_cannot_reactivate_a_consumed_claim() {
    let (f, mut doc) = prepared();
    f.activate(&doc);
    let completed = f.checked(RUN, 0);
    let id = completed["run_id"].as_str().unwrap();
    let resume = &["resume", id];
    doc["admitted"] = json!(false);
    f.activate(&doc);
    assert_eq!(f.checked(resume, 3)["code"], "E_OWNER_DENIED");
    doc["admitted"] = json!(true);
    f.write("control/new.json", &doc.to_string());
    fs::rename(
        f.dir.path().join("control/new.json"),
        f.dir.path().join("control/active.json"),
    )
    .unwrap();
    assert_eq!(f.checked(resume, 3)["code"], "E_STALE_ADMISSION");
    assert_eq!(f.checked(VERIFY, 3)["code"], "E_STALE_ADMISSION");
}

#[test]
fn concurrent_duplicate_requests_have_one_native_winner() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let a = f.protected(RUN).spawn().unwrap();
    let b = f.protected(RUN).spawn().unwrap();
    let mut results = [a.wait_with_output().unwrap(), b.wait_with_output().unwrap()];
    results.sort_by_key(|r| r.status.code());
    let [ok, blocked] = results;
    let id = Fixture::json_output(RUN, 0, ok)["run_id"].clone();
    assert_eq!(
        Fixture::json_output(RUN, 3, blocked)["code"],
        "E_ADMISSION_USED"
    );
    assert_eq!(f.checked(VERIFY, 0)["run_id"], id);
}

#[test]
fn verification_and_export_accept_a_receipt_issued_after_authority_resolution() {
    use std::io::{BufRead, BufReader};
    let (f, doc) = prepared();
    f.activate(&doc);
    let pause = |args: &[&str]| {
        let mut child = f
            .protected(args)
            .env("AF_TEST_WAIT_AFTER_EXECUTION_RESOLVE", "1")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stderr.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        (child, line.trim().parse::<i64>().unwrap())
    };
    let export = &[
        "execution",
        "export",
        "--job",
        "job-1",
        "--out",
        "proof.json",
    ];
    let (mut verifier, verify_ms) = pause(VERIFY);
    let (mut exporter, export_ms) = pause(export);
    // Both readers are waiting before the first artifact read. Let the
    // millisecond clock tick before the runner contacts the issuer.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let run = f.checked(RUN, 0);
    verifier.stdin.take().unwrap().write_all(b"1").unwrap();
    exporter.stdin.take().unwrap().write_all(b"1").unwrap();
    let verified = Fixture::json_output(VERIFY, 0, verifier.wait_with_output().unwrap());
    let exported = Fixture::json_output(export, 0, exporter.wait_with_output().unwrap());
    assert!(verified["issued_at_ms"].as_i64().unwrap() > verify_ms.max(export_ms));
    assert_eq!(verified["run_id"], run["run_id"]);
    assert_eq!(exported["run_id"], run["run_id"]);
}

#[test]
fn obligations_are_ineligible_before_admission_even_without_provider_work() {
    for when in ["error", "always"] {
        let source = SIMPLE.replace(
            "  let next",
            &format!("  limits {{ max_wall: 2m, max_active_wall: 30s }}\n  obligation cleanup_issue(on: {when}) {{ let done = true }}\n  let next"),
        );
        let (f, doc) = fixture_for(&source, "simple", INPUT);
        f.activate(&doc);
        assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
        f.assert_unclaimed();
        assert_eq!(execution_files(&f), 0);
    }
}

#[test]
fn invalid_time_and_non_live_proofs_are_rejected_on_every_read_path() {
    use af_contracts::canonical_json::canonicalize;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ed25519_dalek::Signer;

    let (f, doc) = prepared();
    f.activate(&doc);
    let completed = f.checked(RUN, 0);
    let run = completed["run_id"].as_str().unwrap();
    let path = f.dir.path().join("control/issued/job-1");
    let mut bundle: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let payload = STANDARD
        .decode(bundle["payload"].as_str().unwrap())
        .unwrap();
    let original: Value = serde_json::from_slice(&payload).unwrap();
    for (field, value, code) in [
        ("mode", json!("simulation"), "E_NOT_LIVE"),
        (
            "issued_at_ms",
            json!(4_000_000_000_000_i64),
            "E_INVALID_TIME",
        ),
    ] {
        // The fixture identity signs both negative examples so that verification
        // reaches the mode and clock checks after authenticating the statement.
        let mut statement = original.clone();
        statement["predicate"][field] = value;
        let payload = canonicalize(&statement).unwrap();
        let ty = bundle["payloadType"].as_str().unwrap();
        let mut pae = format!("DSSEv1 {} {ty} {} ", ty.len(), payload.len()).into_bytes();
        pae.extend_from_slice(&payload);
        let sig = SigningKey::from_bytes(&[1; 32]).sign(&pae);
        bundle["payload"] = json!(STANDARD.encode(payload));
        bundle["signatures"][0]["sig"] = json!(STANDARD.encode(sig.to_bytes()));
        fs::write(&path, canonicalize(&bundle).unwrap()).unwrap();
        let verified = f.checked(VERIFY, 1);
        assert_eq!(verified["verdict"], "rejected");
        assert_eq!(verified["publish"], false);
        assert_eq!(verified["code"], code);
        for command in ["status", "wait", "watch", "trace", "resume"] {
            let rejected = f.checked(&[command, run], 1);
            assert_eq!(
                rejected,
                json!({"state":"rejected","code":code,"publish":false})
            );
        }
    }
}

#[test]
fn wrong_run_never_inherits_the_active_jobs_success_or_rejection() {
    use afl_engine::execution_receipt::{MAX_BUNDLE_BYTES, MAX_RESULT_BYTES};

    for count in [2, 3] {
        let source = SIMPLE.replace(
            "  let next",
            &format!("  limits {{ max_wall: 2m, max_active_wall: 30s }}\n  require in.count == {count} else cancel(\"private\")\n  let next"),
        );
        let (f, doc) = fixture_for(&source, "simple", INPUT);
        f.activate(&doc);
        let completed = f.checked(RUN, i32::from(count != 3));
        if count == 2 {
            assert_eq!(completed["code"], "E_EXECUTION_FAILED");
        } else {
            assert_eq!(completed["execution_verified"], true);
        }
        let other = format!("run-exec-{}", "e".repeat(64));
        let wrong_run = || {
            for command in ["status", "wait", "watch", "trace", "resume"] {
                let rejected = f.checked(&[command, &other], 1);
                assert_eq!(rejected["code"], "E_SUBJECT_MISMATCH");
                assert!(rejected.get("outputs").is_none());
            }
        };
        wrong_run();
        let root = f.dir.path().join("control");
        let (_, id, _): (Value, String, Value) =
            serde_json::from_slice(&fs::read(root.join("records/job-1/claim")).unwrap()).unwrap();
        for (name, limit) in [
            ("records/job-1/failed", 128),
            ("records/job-1/result", MAX_RESULT_BYTES),
            ("records/job-1/ready", MAX_BUNDLE_BYTES),
            ("issued/job-1", MAX_BUNDLE_BYTES),
        ] {
            let path = root.join(name);
            if !path.exists() {
                continue;
            }
            let saved = fs::read(&path).unwrap();
            fs::write(&path, []).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            assert_eq!(f.checked(VERIFY, 1)["code"], "E_INVALID_EXECUTION_PROOF");
            assert_eq!(
                f.checked(&["resume", &id], 1)["code"],
                "E_INVALID_EXECUTION_PROOF"
            );
            assert_eq!(fs::metadata(&path).unwrap().len(), 0);
            wrong_run();
            fs::File::create(&path)
                .unwrap()
                .set_len(limit as u64 + 1)
                .unwrap();
            assert_eq!(f.checked(VERIFY, 1)["code"], "E_SIZE_LIMIT");
            for command in ["status", "resume"] {
                assert_eq!(
                    f.checked(&[command, &id], 1)["code"],
                    "E_SIZE_LIMIT",
                    "{name}"
                );
            }
            assert_eq!(fs::metadata(&path).unwrap().len(), limit as u64 + 1);
            wrong_run();
            fs::write(&path, saved).unwrap();
        }
    }
}

#[test]
fn oversized_committed_native_output_is_permanently_rejected() {
    let fields = (0..32)
        .map(|index| format!("field{index}: in.message"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "afl 1\nworkflow simple {{\n  inputs {{ message: Text }}\n  limits {{ max_wall: 2m, max_active_wall: 30s }}\n  outputs {{ {fields} }}\n}}\n"
    );
    let input = json!({"message":"x".repeat(512 * 1024)}).to_string();
    let (f, doc) = fixture_for(&source, "simple", &input);
    f.activate(&doc);
    assert_eq!(f.checked(RUN, 1)["code"], "E_SIZE_LIMIT");
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    let marker = fs::read(dir.join("failed")).unwrap();
    assert!(marker.len() <= 128);
    for args in [VERIFY, &["status", &id], &["resume", &id], VERIFY] {
        let rejected = f.checked(args, 1);
        assert_eq!(rejected["code"], "E_SIZE_LIMIT");
        assert_eq!(rejected["publish"], false);
        assert!(rejected.get("outputs").is_none());
    }
    assert_eq!(fs::read(dir.join("failed")).unwrap(), marker);
    assert!(!dir.join("result").exists());
    assert!(!dir.join("ready").exists());
    assert!(!root.join("issued/job-1").exists());
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
}

pub(in crate::lang::lifecycle) fn before_reducer() {
    if std::env::var_os("AF_TEST_PAUSE_BEFORE_REDUCER").is_some() {
        eprintln!("claimed");
        io::stdin().read_exact(&mut [0]).unwrap();
    }
    change_authority_at("reducer");
    if let Some(clock) = std::env::var_os("AF_TEST_AFL_CLOCK_FILE") {
        let later = PathBuf::from(&clock).with_file_name("later-clock.json");
        if later.exists() {
            fs::rename(later, clock).unwrap();
        }
    }
}

#[test]
fn deadline_and_principal_revocation_end_the_claim_with_a_rejection() {
    for deadline in [true, false] {
        let (mut f, doc) = prepared();
        f.activate(&doc);
        if deadline {
            // Advance the calibrated execution clock beyond max_wall only
            // after the real actor, inputs and binding have been committed.
            f.fixed_clock = false;
            for (path, elapsed) in [("test-clock.json", 0), ("later-clock.json", 130_000)] {
                let sample = f.utc_ms.unwrap() + elapsed;
                let evidence = json!({
                    "boot_id": "fixture", "boot_ms": elapsed,
                    "utc_lower_ms": sample - 25, "utc_upper_ms": sample + 25
                });
                f.write(path, &evidence.to_string());
            }
        } else {
            let mut host: Value =
                toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            host["revoked_principals"] = json!([STARTER]);
            f.write("control/replacement.toml", &toml::to_string(&host).unwrap());
        }
        let mut launch = f.protected(RUN);
        if !deadline {
            launch.env("AF_TEST_REPLACE_ADMISSION_AT", "reducer");
        }
        let first = Fixture::json_output(RUN, 1, launch.output().unwrap());
        assert_eq!(first["code"], "E_EXECUTION_FAILED");
        let root = f.dir.path().join("control");
        let dir = root.join("records/job-1");
        let (_, id, _): (Value, String, Value) =
            serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
        assert!(dir.join("failed").is_file());
        assert!(!root.join("issued/job-1").exists());
        for args in [VERIFY, &["status", &id], &["resume", &id]] {
            let rejected = f.checked(args, 1);
            assert_eq!(rejected["code"], "E_EXECUTION_FAILED");
            assert_eq!(rejected["publish"], false);
        }
    }
}

#[test]
fn managed_budget_exhaustion_is_terminal_but_authority_loss_is_not() {
    use afl_engine::storage::Error::{Budget, BudgetExceeded};
    for error in [Budget, BudgetExceeded] {
        assert!(managed_terminal_error(&reducer::Error::Store(error)));
    }
    for code in [
        "E_OWNER_DENIED",
        "E_ADMISSION_EXPIRED",
        "E_STALE_ADMISSION",
        "E_ADMISSION_REQUIRED",
        "E_EXECUTION_AUTHORITY_UNAVAILABLE",
    ] {
        for error in [
            reducer::Error::Invalid(code),
            reducer::Error::Approval(approval::Error::Trust(code)),
        ] {
            assert_eq!(managed_authority_block(&error), Some(code));
            assert!(!managed_terminal_error(&error));
        }
    }
}

#[test]
fn invalid_effect_in_a_staged_manifest_is_rejected_before_issuance() {
    let (f, doc) = prepared();
    f.activate(&doc);
    let completed = f.checked(RUN, 0);
    let run = completed["run_id"].as_str().unwrap();
    let root = f.dir.path().join("control");
    fs::rename(root.join("issued/job-1"), root.join("withheld")).unwrap();
    assert_eq!(f.checked(VERIFY, 3)["code"], "E_PROOF_PENDING");
    let path = root.join("records/job-1/ready");
    let mut ready: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    ready[2] = json!([{
        "frame":"fk1:response", "operation":"@std/agent@1.run@1",
        "request_digest":digest(b"request"), "response_digest":"invalid",
    }]);
    fs::write(&path, ready.to_string()).unwrap();
    for args in [VERIFY, &["status", run], &["resume", run]] {
        assert_eq!(f.checked(args, 1)["code"], "E_INVALID_EXECUTION_PROOF");
    }
    assert!(!root.join("issued/job-1").exists());
}

#[test]
fn published_claim_stays_locked_until_the_native_runner_finishes() {
    use std::io::{BufRead, BufReader};
    let (f, doc) = prepared();
    f.activate(&doc);
    let mut runner = f
        .protected(RUN)
        .env("AF_TEST_PAUSE_BEFORE_REDUCER", "1")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(runner.stderr.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "claimed");
    let path = f.dir.path().join("control/records/job-1/claim");
    let claim = fs::File::open(&path).unwrap();
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        fs2::FileExt::try_lock_shared(&claim).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(f.checked(&["resume", &id], 3)["code"], "E_PROOF_PENDING");
    assert_eq!(f.checked(RUN, 3)["code"], "E_ADMISSION_USED");
    runner.stdin.take().unwrap().write_all(b"1").unwrap();
    let completed = Fixture::json_output(RUN, 0, runner.wait_with_output().unwrap());
    fs2::FileExt::try_lock_shared(&claim).unwrap();
    assert_eq!(completed["run_id"], id);
    assert_eq!(f.checked(&["resume", &id], 0), completed);
}
