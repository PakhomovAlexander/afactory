use std::{
    io::Write,
    process::{Child, Command, Output, Stdio},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};

use super::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod kimi_cli_cases;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod codex_subscription_cases;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod antigravity_cases;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod claude_subscription_cases;

const STARTER: &str = "principal:starter";
const APPROVER: &str = "principal:approver";
const SIMPLE: &str = r#"afl 1
workflow simple {
  inputs { count: Int<1..4> }
  let next = in.count + 1
  outputs { value: next }
}
"#;
const DECISION: &str = r#"afl 1
workflow gated {
  inputs { content: ArtifactRef, checksum: Digest }
  limits { max_wall: 2h, max_active_wall: 1h }
  step allow = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1h, bind: [in.content, in.checksum])
  outputs { complete: true }
}
"#;

#[test]
fn fixture_process() {
    let Some(args) = std::env::var_os("AF_TEST_AFL_ARGS") else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(args.to_str().unwrap()).unwrap();
    crate::cli_main(["af".to_owned()].into_iter().chain(args).map(Into::into));
}

#[test]
fn journal_worker_process() {
    let Some(path) = std::env::var_os("AF_TEST_AFL_JOURNAL_PATH") else {
        return;
    };
    super::journal_worker_main(std::path::Path::new(&path)).unwrap();
    std::process::exit(0);
}

// Stop a fixture process immediately after a real Store transaction commits.
pub(super) fn interrupt_at_commit(store: &mut Store) {
    use afl_engine::storage::{DecisionChange, RunCommit};

    if let Ok(boundary) = std::env::var("AF_TEST_AFL_INTERRUPT_AT_COMMIT") {
        store.observe_commits(move |_, commit| {
            let stop = match commit {
                RunCommit::Decision(_, DecisionChange::Denied) => boundary == "denied",
                RunCommit::Checkpoint(frame) => boundary == frame.as_str(),
                _ => false,
            };
            if stop {
                std::process::exit(86);
            }
        });
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    starter: SigningKey,
    approver: SigningKey,
    root: SigningKey,
    utc_ms: Option<i64>,
    fixed_clock: bool,
    cancelled: bool,
}

// Observe the real protocol result in the installed CLI subprocess while its
// Store lease and worker slot are still held. Only this fixture opts in.
pub(super) struct ObservedConnector<'a>(pub(super) &'a af_connector::Connector);

impl afl_engine::reducer::execution::Adapter for ObservedConnector<'_> {
    fn dispatch(
        &self,
        call: &afl_engine::reducer::execution::Call<'_>,
        effect: &afl_engine::storage::EffectRequest,
    ) -> afl_engine::reducer::Result<Value> {
        use afl_engine::reducer::Error;
        use std::{
            io::Write,
            thread,
            time::{Duration, Instant},
        };

        let result = afl_engine::reducer::execution::Adapter::dispatch(self.0, call, effect);
        let trace = Path::new("subrun-connector-trace");
        if trace.is_dir() {
            let outcome = match &result {
                Err(Error::Connector(af_connector::Error::Remote(message)))
                    if message == "Delegated issue read received without a result" =>
                {
                    "received"
                }
                Err(Error::Connector(af_connector::Error::ConfinementUnavailable)) => "unavailable",
                _ => "unexpected",
            };
            let mut receipts = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(trace.join("receipts"))
                .unwrap();
            writeln!(
                receipts,
                "{outcome} {} {}",
                effect.run_id, effect.key.effect_id
            )
            .unwrap();
            drop(receipts);
            let expires = Instant::now() + Duration::from_secs(30);
            while trace.join("hold").exists() {
                assert!(
                    Instant::now() < expires,
                    "probe did not release the connector"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        result
    }
}

fn public(key: &SigningKey) -> String {
    format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    )
}

fn sign(key: &SigningKey, bytes: &[u8]) -> String {
    format!(
        "ed25519:{}",
        URL_SAFE_NO_PAD.encode(key.sign(bytes).to_bytes())
    )
}

fn validator(name: &str) -> jsonschema::Validator {
    let root = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let read = |name: &str| -> Value {
        serde_json::from_slice(&fs::read(root.join(format!("schemas/afl-{name}.json"))).unwrap())
            .unwrap()
    };
    let registry = ["decision-v3", "decision-preimage-v3"]
        .into_iter()
        .fold(jsonschema::Registry::new(), |registry, name| {
            let value = read(name);
            let id = value["$id"].as_str().unwrap().to_owned();
            registry.add(id, value).unwrap()
        })
        .prepare()
        .unwrap();
    jsonschema::options()
        .with_registry(&registry)
        .build(&read(name))
        .unwrap()
}

fn validate(name: &str, value: &Value) {
    assert!(validator(name).is_valid(value), "{name}: {value}");
}

impl Fixture {
    fn new() -> Self {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let key = || {
            let mut seed = [0; 32];
            getrandom::fill(&mut seed).unwrap();
            SigningKey::from_bytes(&seed)
        };
        let fixture = Self {
            dir: builder.tempdir().unwrap(),
            starter: key(),
            approver: key(),
            root: key(),
            utc_ms: None,
            fixed_clock: false,
            cancelled: false,
        };
        fixture.host(false, &[]);
        fixture.write(
            "env.toml",
            "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100\n",
        );
        fixture.write("policy.toml", "schema = \"afl/policy@9\"\n");
        let heading = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."{STARTER}"]
pubkey = "{}"
[principals."{APPROVER}"]
pubkey = "{}"
[owners]
reviewers = ["{APPROVER}"]
[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]

[packages."@af/git@1"]
allowed_ops = ["tag", "open_pr"]
allowed_effect_classes = ["reconcilable_mutation"]

[packages."@af/github@2"]
allowed_ops = ["fetch_issue"]
allowed_effect_classes = ["read_only"]

[packages."@std/notify@1"]
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]

[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
"#,
            public(&fixture.starter),
            public(&fixture.approver)
        );
        let mut body = heading;
        for workflow in ["simple", "gated", "unavailable", "publish"] {
            use std::fmt::Write as _;
            let operations = match workflow {
                "publish" => r#"["@af/git@1.tag@1"]"#,
                "gated" => r#"["@std/control@1.decide@1", "@af/git@1.open_pr@1"]"#,
                "unavailable" => {
                    r#"["@std/notify@1.send@1", "@std/control@1.decide@1", "@std/agent@1.run@1", "@af/github@2.fetch_issue@2"]"#
                }
                _ => r#"["@std/control@1.decide@1"]"#,
            };
            writeln!(
                body,
                r#"
[workflows.{workflow}]
repositories = ["local/example"]
allowed_ops = {operations}
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
            )
            .unwrap();
        }
        fixture.sign_trust(&body);
        fixture
    }

    fn sign_trust(&self, body: &str) {
        let preimage = VerifiedTrust::signing_bytes(body).unwrap();
        let signature = sign(&self.root, &preimage);
        self.write("trust.toml", &format!(
            "root_signatures = [{{signer = \"root\", signature = \"{signature}\"}}]\npolicy_admin_signatures = [{{signer = \"root\", signature = \"{signature}\"}}]\n{body}"
        ));
    }

    fn host(&self, unsafe_local: bool, revoked: &[&str]) {
        self.write(
            "host.toml",
            &format!(
                r#"
allow_unsafe_local_trust = {unsafe_local}
revoked_principals = {revoked:?}
[actors]
"{}" = "{STARTER}"
[anchor]
minimum_serial = 1
[anchor.roots]
threshold = 1
[anchor.roots.keys]
root = "{}"
[anchor.policy_admins]
threshold = 1
[anchor.policy_admins.keys]
root = "{}"
"#,
                nix::unistd::geteuid().as_raw(),
                public(&self.root),
                public(&self.root)
            ),
        );
    }

    fn write(&self, path: &str, bytes: &str) {
        fs::write(self.dir.path().join(path), bytes).unwrap();
    }

    fn run(&self, args: &[&str], stdin: Option<&Value>) -> Output {
        self.run_until(args, stdin, false)
    }

    fn run_until(&self, args: &[&str], stdin: Option<&Value>, stop_after_decision: bool) -> Output {
        let mut child = self.spawn(args, stdin.is_some(), stop_after_decision);
        if let Some(stdin) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(stdin).unwrap())
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        if std::env::var_os("AF_TEST_AFL_TRACE").is_some() {
            eprintln!(
                "AFL_CLI args={:?} exit={:?}\nstdout:\n{}\nstderr:\n{}",
                Self::argv(args),
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        output
    }

    fn argv<'a>(args: &[&'a str]) -> Vec<&'a str> {
        ["lang"]
            .into_iter()
            .chain(args.iter().copied())
            .chain(
                (!matches!(
                    args.first(),
                    Some(&("run-report" | "worker" | "trust-preimage"))
                ))
                .then_some("--json"),
            )
            .collect()
    }

    fn spawn(&self, args: &[&str], has_stdin: bool, stop_after_decision: bool) -> Child {
        self.command(args)
            .env(
                "AF_TEST_AFL_STOP_AFTER_DECISION",
                if stop_after_decision { "1" } else { "0" },
            )
            .stdin(if has_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn()
            .unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        if let Some(now) = self.utc_ms {
            command.env("AF_TEST_AFL_UTC_MS", now.to_string());
            if self.fixed_clock {
                command.env("AF_TEST_AFL_FIXED_CLOCK", now.to_string());
            }
        }
        if self.cancelled {
            command.env("AF_TEST_AFL_CANCELLED", "1");
        }
        let clock = self.dir.path().join("test-clock.json");
        if clock.is_file() {
            command.env("AF_TEST_AFL_CLOCK_FILE", clock);
        }
        command
            .args([
                "--nocapture",
                "--format",
                "terse",
                "--exact",
                "lang::lifecycle::tests::fixture_process",
            ])
            .env(
                "AF_TEST_AFL_ARGS",
                serde_json::to_string(&Self::argv(args)).unwrap(),
            )
            .env("AF_TEST_AFL_HOST_FILE", self.dir.path().join("host.toml"))
            .env("HOME", self.dir.path())
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .current_dir(self.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn json(&self, args: &[&str], code: i32, stdin: Option<&Value>) -> Value {
        let output = self.run(args, stdin);
        Self::json_output(args, code, output)
    }

    fn json_output(args: &[&str], code: i32, output: std::process::Output) -> Value {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let (_, document) = stdout
            .split_once("\n{")
            .unwrap_or_else(|| panic!("expected JSON from {args:?}: {stdout}"));
        serde_json::from_str(&format!("{{{document}")).unwrap()
    }

    fn pin(&self, source: &str, policy: bool) -> String {
        self.pin_source("pipeline.afl", source, policy)
    }

    fn pin_source(&self, file: &str, source: &str, policy: bool) -> String {
        fs::create_dir_all(self.dir.path().join(file).parent().unwrap()).unwrap();
        self.write(file, source);
        self.json(&["pkg", "lock", file], 0, None);
        let mut args = vec!["pin", file, "--env", "env.toml", "--trust", "trust.toml"];
        if policy {
            args.extend(["--policy", "policy.toml"]);
        }
        let pinned = self.json(&args, 0, None);
        validate("pin-v1", &pinned["pin"]);
        pinned["pin_digest"].as_str().unwrap().into()
    }

    fn requester_challenge(&self, pin: &str) -> Value {
        self.json(
            &[
                "auth-challenge",
                pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            0,
            None,
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn signed_args<'a>(pin: &'a str, challenge: &'a Value, proof: &'a str) -> [&'a str; 10] {
        [
            "start",
            pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
            "--requester-nonce",
            challenge["nonce"].as_str().unwrap(),
            "--requester-signature",
            proof,
        ]
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pinned_subrun_fixture(declare_child_depth: bool) -> (Fixture, String, String, String) {
    let f = Fixture::new();
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["packages"]["@std/control@1"]["allowed_ops"] =
        toml::Value::try_from(json!(["decide", "spawn_subrun"])).unwrap();
    trust["workflows"]["gated"]["allowed_ops"] = toml::Value::try_from(json!([
        "@std/control@1.spawn_subrun@1",
        "@std/control@1.decide@1"
    ]))
    .unwrap();
    trust["workflows"]["unavailable"]["allowed_ops"] =
        toml::Value::try_from(json!(["@std/control@1.spawn_subrun@1"])).unwrap();
    f.sign_trust(&toml::to_string(&trust).unwrap());

    f.write(
        "env.toml",
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100500\n",
    );
    let mut host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    host.push_str(
        "\n[execution.clock]\nmax_slew_ppm = 100500\nutc_error_ms = 25\n\
         [execution.run_ceiling]\ncost_microusd = 0\ntokens = 0\n",
    );
    f.write("host.toml", &host);
    f.write("inputs.json", "{}");
    let leaf_pin = f.pin_source("leaf/leaf.afl", SIMPLE, false);
    let child_depth = if declare_child_depth {
        ", max_subrun_depth: 1"
    } else {
        ""
    };
    let child_pin = f.pin_source(
        "child/child.afl",
        &format!(
            r#"afl 1
import "@std/control@1" as control
workflow unavailable {{
  inputs {{ count: Int<1..4> }}
  limits {{ max_wall: 1m, max_active_wall: 30s{child_depth} }}
  step leaf = call control.spawn_subrun@1(
    target: "simple",
    pin_digest: "{leaf_pin}",
    inputs: {{ count: in.count }},
    child_max_active_wall: 5s,
    child_max_wall: 10s,
    child_admission_wait: 5s,
    parent_slot_reacquire_wait: 5s
  )
  outputs {{ summary: leaf.output_summary }}
}}
"#
        ),
        false,
    );
    let delegated_depth = if declare_child_depth {
        "child_max_subrun_depth: 1,"
    } else {
        ""
    };
    let parent_pin = f.pin(
        &format!(r#"afl 1
import "@std/control@1" as control
workflow gated {{
  limits {{ max_wall: 4m, max_active_wall: 1m, max_subrun_depth: 2 }}
  step child = call control.spawn_subrun@1(
    target: "unavailable",
    pin_digest: "{child_pin}",
    authority_ops: ["@std/control@1.spawn_subrun@1"],
    {delegated_depth}
    inputs: {{ count: 2 }},
    child_max_active_wall: 30s,
    child_max_wall: 1m,
    child_admission_wait: 10s,
    parent_slot_reacquire_wait: 10s
  )
  step confirm = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1m, bind: [child.outputs_digest])
  outputs {{ id: child.child_run_id, summary: child.output_summary, status: child.status }}
}}
"#),
        true,
    );
    (f, leaf_pin, child_pin, parent_pin)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pinned_subrun_executes_and_replays_through_the_cli() {
    use afl_engine::subrun::derive_child_run_id;
    use std::os::unix::fs::OpenOptionsExt;

    let (f, leaf_pin, child_pin, parent_pin) = pinned_subrun_fixture(true);
    let challenge = f.requester_challenge(&parent_pin);
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, preimage.as_bytes());
    let binding: Value = serde_json::from_str(preimage).unwrap();
    let run = binding["run"]["run_id"].as_str().unwrap();
    let path = f.dir.path().join("state/afl/runs.sqlite");
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(f.dir.path().join("state/afl/runs.sqlite-afl-subrun"))
        .unwrap();
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let busy = f.run(&Fixture::signed_args(&parent_pin, &challenge, &proof), None);
    assert!(
        String::from_utf8_lossy(&busy.stdout).contains("subrun capacity")
            || String::from_utf8_lossy(&busy.stderr).contains("subrun capacity"),
        "{busy:?}"
    );
    drop(lease);
    let started = f.json(&["resume", run], 0, None);
    assert_eq!(started["status"], "waiting_decision");
    let run = started["run_id"].as_str().unwrap();
    let child_frame = FrameKey::new("fk1:child").unwrap();
    let child_id = derive_child_run_id(run, &child_frame).unwrap();
    let store = Store::open(&path).unwrap();
    let header = store.run(&child_id).unwrap().unwrap();
    assert_eq!(header.pin_digest, child_pin);
    validate(
        "local-subrun-admission-v1",
        &serde_json::from_slice(&header.bytes).unwrap(),
    );
    let leaf_id = derive_child_run_id(&child_id, &FrameKey::new("fk1:leaf").unwrap()).unwrap();
    let leaf_header = store.run(&leaf_id).unwrap().unwrap();
    assert_eq!(leaf_header.pin_digest, leaf_pin);
    let key = afl_engine::storage::EffectKey {
        authority_instance_id: "afl/local-subrun@1".into(),
        effect_id: child_id.clone(),
    };
    let (handoff, state) = store.effect(&key).unwrap().unwrap();
    let leaf_key = afl_engine::storage::EffectKey {
        authority_instance_id: key.authority_instance_id.clone(),
        effect_id: leaf_id.clone(),
    };
    let leaf_effect = store.effect(&leaf_key).unwrap().unwrap();
    assert_eq!(leaf_effect.0.run_id, child_id);
    assert_eq!(leaf_effect.0.frame.as_str(), "fk1:leaf");
    assert!(matches!(
        &leaf_effect.1,
        afl_engine::storage::EffectState::Completed(_)
    ));
    let wake_frame = FrameKey::new(format!("fk1:~wake/{leaf_id}")).unwrap();
    let wake = store.checkpoint(&child_id, &wake_frame).unwrap().unwrap();
    validate(
        "local-subrun-wake-v1",
        &serde_json::from_slice(&wake).unwrap(),
    );
    validate(
        "local-subrun-v1",
        &serde_json::from_slice(&handoff.consumer.args_jcs).unwrap(),
    );
    assert_eq!(handoff.frame, child_frame);
    let afl_engine::storage::EffectState::Completed(result) = state else {
        panic!("child outcome was not committed");
    };
    let completion: Value = serde_json::from_slice(&result).unwrap();
    validate("local-subrun-completion-v1", &completion);
    let result_value = &completion["outcome"];
    assert_eq!(result_value["child_run_id"], child_id);
    assert_eq!(result_value["status"], "succeeded");
    let summary = &result_value["output_summary"];
    assert_eq!(
        serde_json::from_str::<Value>(summary.as_str().unwrap()).unwrap(),
        json!({"summary": r#"{"value":3}"#})
    );
    drop(store);

    let child_status = f.json(&["status", &child_id], 0, None);
    validate("status-v1", &child_status);
    assert_eq!(child_status["run_id"], child_id);
    assert_eq!(child_status["status"], "succeeded");
    assert_eq!(
        child_status["outputs"],
        json!({"summary": r#"{"value":3}"#})
    );
    // Child run contains a valid non-structural `fk1:~wake/{leaf_id}` checkpoint:
    // `--revise-state` must succeed and validate against `schemas/afl-status-v1.json`.
    let child_revise = f.json(&["status", &child_id, "--revise-state"], 0, None);
    validate("status-v1", &child_revise);
    assert_eq!(child_revise["run_id"], child_id);
    assert_eq!(child_revise["status"], "succeeded");
    assert_eq!(child_revise["revise_states"], json!([]));
    assert_eq!(f.json(&["resume", &child_id], 0, None), child_status);
    assert_eq!(
        f.json(&["resume", &leaf_id], 0, None)["outputs"],
        json!({"value": 3})
    );
    assert_eq!(f.json(&["resume", run], 0, None), started);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.run(&leaf_id).unwrap().unwrap(), leaf_header);
    assert_eq!(store.effect(&leaf_key).unwrap().unwrap(), leaf_effect);
    assert_eq!(
        store.effect(&key).unwrap().unwrap().1,
        afl_engine::storage::EffectState::Completed(result)
    );
    drop(store);

    let db = rusqlite::Connection::open(&path).unwrap();
    let mut altered: Value = serde_json::from_slice(&header.bytes).unwrap();
    altered["inputs_digest"] = json!(digest(b"unrelated inputs"));
    db.execute(
        "UPDATE runs SET header = ?1 WHERE run_id = ?2",
        (serde_json::to_vec(&altered).unwrap(), &child_id),
    )
    .unwrap();
    for verb in ["status", "resume"] {
        f.json(&[verb, &child_id], 3, None);
    }
    db.execute(
        "UPDATE runs SET header = ?1 WHERE run_id = ?2",
        (&header.bytes, &child_id),
    )
    .unwrap();
    drop(db);

    let preimage = fixture_jcs(
        &started["pending_decisions"][0]["choice_preimages"]["yes"]["canonical_jcs_object"],
    );
    let receipt = json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
    });
    let finished = f.json(
        &["decide", run, "--step", "confirm", "--choice", "yes"],
        0,
        Some(&receipt),
    );
    assert_eq!(finished["status"], "succeeded");
    assert_eq!(
        finished["outputs"],
        json!({"id": child_id, "summary": summary, "status": "succeeded"})
    );
    assert_eq!(f.json(&["resume", run], 0, None), finished);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pinned_subrun_cannot_exceed_delegated_depth_through_the_cli() {
    use afl_engine::{
        storage::{EffectKey, EffectState},
        subrun::derive_child_run_id,
    };

    let (f, _, _, parent_pin) = pinned_subrun_fixture(false);
    let challenge = f.requester_challenge(&parent_pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let started = f.json(
        &Fixture::signed_args(&parent_pin, &challenge, &proof),
        0,
        None,
    );
    assert_eq!(started["status"], "waiting_decision");
    let run = started["run_id"].as_str().unwrap();
    let child = derive_child_run_id(run, &FrameKey::new("fk1:child").unwrap()).unwrap();
    let leaf = derive_child_run_id(&child, &FrameKey::new("fk1:leaf").unwrap()).unwrap();
    let store = Store::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let key = |effect_id| EffectKey {
        authority_instance_id: "afl/local-subrun@1".into(),
        effect_id,
    };
    let (_, EffectState::Completed(bytes)) = store.effect(&key(child)).unwrap().unwrap() else {
        panic!("child outcome was not committed");
    };
    let completion: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(completion["outcome"]["status"], "failed");
    assert_eq!(
        completion["outcome"]["output_summary"],
        "invalid subrun depth exceeds admitted max_subrun_depth in AFL execution"
    );
    assert!(store.run(&leaf).unwrap().is_none());
    assert!(store.effect(&key(leaf)).unwrap().is_none());
    drop(store);
    assert_eq!(f.json(&["resume", run], 0, None), started);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pinned_subrun_resume_reaps_revoked_requesters_pending_tree() {
    use afl_engine::{
        storage::{EffectKey, EffectState},
        subrun::{SUBRUN_OP_ID, derive_child_run_id},
    };

    let (mut f, _, _, parent_pin) = pinned_subrun_fixture(true);
    let challenge = f.requester_challenge(&parent_pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let started = f.json(
        &Fixture::signed_args(&parent_pin, &challenge, &proof),
        0,
        None,
    );
    let run = started["run_id"].as_str().unwrap();
    let child = derive_child_run_id(run, &FrameKey::new("fk1:child").unwrap()).unwrap();
    let leaf = derive_child_run_id(&child, &FrameKey::new("fk1:leaf").unwrap()).unwrap();
    let path = f.dir.path().join("state/afl/runs.sqlite");

    // Restore the interruption point just after both admissions. Use the
    // actual reservations and run headers written by the previous process.
    let mut db = rusqlite::Connection::open(&path).unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE effects SET state = 'reserved', result = NULL
             WHERE op_id = ?1 AND effect_id IN (?2, ?3) AND state = 'completed'",
            rusqlite::params![SUBRUN_OP_ID, child, leaf],
        )
        .unwrap(),
        2
    );
    tx.execute(
        "DELETE FROM checkpoints WHERE run_id IN (?1, ?2, ?3)",
        rusqlite::params![run, child, leaf],
    )
    .unwrap();
    tx.execute("DELETE FROM decisions WHERE run_id = ?1", [run])
        .unwrap();
    tx.commit().unwrap();
    drop(db);

    // The signed trust expires in 2099. Advance only the fixture process's
    // clock so ordinary Pin reopening is refused before trying revocation.
    let after_expiry = 4_102_444_800_000; // 2100-01-01 UTC
    f.utc_ms = Some(after_expiry);
    let expired = f.json(&["resume", run], 3, None);
    assert!(expired["error"].as_str().unwrap().contains("expiry"));

    let config = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "host.toml",
        &config.replace(
            "revoked_principals = []",
            "revoked_principals = [\"principal:starter\"]",
        ),
    );
    let read_tree = || {
        let store = Store::open(&path).unwrap();
        [&child, &leaf].map(|id| {
            store
                .effect(&EffectKey {
                    authority_instance_id: "afl/local-subrun@1".into(),
                    effect_id: id.clone(),
                })
                .unwrap()
                .unwrap()
        })
    };
    let pending = read_tree();
    assert!(
        pending
            .iter()
            .all(|(_, state)| *state == EffectState::Reserved)
    );
    let refused = f.json(&["resume", run], 3, None);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("revoked requester")
    );
    let settled = read_tree();
    for ((before, _), (after, result)) in pending.iter().zip(&settled) {
        assert_eq!(before, after);
        let EffectState::Completed(bytes) = result else {
            panic!("orphaned child was left pending");
        };
        let completion: Value = serde_json::from_slice(bytes).unwrap();
        validate("local-subrun-completion-v1", &completion);
        assert_eq!(completion["outcome"]["child_run_id"], after.key.effect_id);
        assert_eq!(completion["outcome"]["status"], "cancelled");
        assert_eq!(completion["settled_at_ms"], after_expiry + 25);
    }
    assert_eq!(f.json(&["resume", run], 3, None), refused);
    assert_eq!(read_tree(), settled);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_clock_allows_signed_configured_host_to_reach_local_dispatch() {
    let f = Fixture::new();
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    let review = "@af/review@1";
    let operation = "@af/review@1.summarize_reviews@1";
    trust["packages"].as_table_mut().unwrap().insert(
        review.into(),
        toml::Value::try_from(json!({
            "allowed_ops": ["summarize_reviews"],
            "allowed_effect_classes": ["read_only"]
        }))
        .unwrap(),
    );
    trust["workflows"]["unavailable"]["allowed_ops"] =
        toml::Value::try_from(json!([operation])).unwrap();
    f.sign_trust(&toml::to_string(&trust).unwrap());

    let mut host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    host.push_str(
        "\n[execution.clock]\nmax_slew_ppm = 100\nutc_error_ms = 25\n\
         [execution.run_ceiling]\ncost_microusd = 0\ntokens = 0\n",
    );
    f.write("host.toml", &host);
    f.write(
        "inputs.json",
        &json!({ "diff_digest": format!("sha256:{}", "b".repeat(64)) }).to_string(),
    );
    let pin = f.pin(
        r#"afl 1
import "@af/review@1" as rev
workflow unavailable {
  inputs { diff_digest: Digest }
  limits { max_wall: 5m, max_active_wall: 4m }
  step panel = call rev.summarize_reviews@1(
    findings: []
    optional_findings: none
    diff_digest: in.diff_digest
    timeout: 1m
  )
  outputs { panel: panel }
}
"#,
        false,
    );
    let challenge = f.requester_challenge(&pin);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let preimage: Value = serde_json::from_str(canonical).unwrap();
    assert!(
        preimage["run"]["run_id"]
            .as_str()
            .unwrap()
            .starts_with("run-exec-")
    );
    let proof = sign(&f.starter, canonical.as_bytes());
    let status = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 1, None);
    assert_eq!(
        status["reason"],
        "invalid at least one required review report in AFL execution"
    );
}

#[test]
fn signed_pin_requires_current_lock_and_reopen_requires_pinned_closure() {
    const PACKAGE: &str = "schema = \"afl-package/1\"\npackage = \"@ext/example@1\"\n";
    for imported in [false, true] {
        let f = Fixture::new();
        let source = if imported {
            f.write("package.toml", PACKAGE);
            format!(
                "afl 1\nimport \"./package.toml\" as sample\n{}",
                SIMPLE.strip_prefix("afl 1\n").unwrap()
            )
        } else {
            SIMPLE.to_owned()
        };
        f.write("pipeline.afl", &source);
        // The challenge command reopens the Pin before reading its inputs.
        f.write("inputs.json", "invalid JSON");
        let pin_args = [
            "pin",
            "pipeline.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
        ];
        let assert_lock_error = |args: &[&str], expected: &str| {
            let reply = f.json(args, 3, None);
            let error = reply["error"].as_str().unwrap();
            assert!(error.contains(expected), "{args:?}: {error}");
        };
        assert_lock_error(&pin_args, "cannot read afl.lock");
        let pin = f.pin(&source, false);
        let challenge = [
            "auth-challenge",
            &pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ];
        let reply = f.json(&challenge, 1, None);
        assert!(reply["error"].as_str().unwrap().contains("expected value"));

        // A byte change can preserve semantics while changing the closure identity.
        if imported {
            f.write("package.toml", &format!("{PACKAGE}# changed bytes\n"));
        } else {
            f.write("pipeline.afl", &format!("{source}\n"));
        }
        let mismatch = "afl.lock does not match the resolved closure";
        assert_lock_error(&pin_args, mismatch);
        assert_lock_error(&challenge, mismatch);
        f.json(&["pkg", "lock", "pipeline.afl"], 0, None);
        let new_pin = f.json(&pin_args, 0, None);
        assert_ne!(new_pin["pin_digest"].as_str().unwrap(), pin);
        assert_lock_error(&challenge, mismatch);

        fs::remove_file(f.dir.path().join("afl.lock")).unwrap();
        assert_lock_error(&challenge, "cannot read afl.lock");
    }
}

#[test]
fn signed_requester_and_structural_result_survive_fresh_processes() {
    let f = Fixture::new();
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", r#"{"count":3}"#);
    let challenge = f.requester_challenge(&pin);
    validate("auth-challenge-v1", &challenge);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let preimage: Value = serde_json::from_str(canonical).unwrap();
    validate("auth-challenge-preimage-v1", &preimage);
    assert!(!validator("auth-challenge-v1").is_valid(&preimage));
    assert!(!validator("auth-challenge-preimage-v1").is_valid(&challenge));
    assert_eq!(challenge["sha256"], digest(canonical.as_bytes()));
    assert_eq!(challenge["nonce"], preimage["nonce"]);
    assert_eq!(challenge["pin_digest"], preimage["run"]["pin_digest"]);
    assert_eq!(challenge["inputs_digest"], preimage["run"]["inputs_digest"]);
    assert_eq!(challenge["on_behalf_of"], preimage["run"]["on_behalf_of"]);
    assert_eq!(
        challenge["expires_at_ms"].to_string(),
        preimage["expires_at_ms"]["$i64"].as_str().unwrap()
    );
    let bytes = challenge["canonical_preimage_jcs"]
        .as_str()
        .unwrap()
        .as_bytes();
    assert_eq!(challenge["sha256"], digest(bytes));
    let nonce = challenge["nonce"].as_str().unwrap();
    let proof = sign(&f.starter, bytes);
    let wrong = sign(&f.approver, bytes);
    let start = |signature| {
        [
            "start",
            &pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
            "--requester-nonce",
            nonce,
            "--requester-signature",
            signature,
        ]
    };
    f.json(&start(&wrong), 3, None);
    f.write("inputs.json", r#"{ "count": 3 }"#);
    f.json(&start(&proof), 3, None);
    f.write("inputs.json", r#"{"count":3}"#);
    f.json(
        &[
            "start",
            &pin,
            "--inputs",
            "inputs.json",
            "--inputs-signature",
            &wrong,
        ],
        3,
        None,
    );
    let started = f.json(&start(&proof), 0, None);
    validate("status-v1", &started);
    assert_eq!(started["schema"], "afl/status@1");
    assert_eq!(started["workflow_id"], "simple");
    assert_eq!(started["active_frames"], json!([]));
    assert_eq!(started["pending_decisions"], json!([]));
    assert_eq!(started["status"], "succeeded");
    assert_eq!(started["outputs"], json!({"value": 4}));
    f.json(&start(&proof), 3, None);
    fs::remove_file(f.dir.path().join("inputs.json")).unwrap();
    let run = started["run_id"].as_str().unwrap();
    for command in ["status", "wait", "resume"] {
        assert_eq!(f.json(&[command, run], 0, None), started);
    }
    f.host(false, &[STARTER]);
    f.json(&["resume", run], 3, None);
    f.host(false, &[]);
    f.write(
        "env.toml",
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 200\n",
    );
    f.json(&["resume", run], 3, None);
}

// The fixture uses only ASCII object keys and the signed encoding has no JSON numbers.
fn fixture_jcs(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(key, _)| key.as_str());
            let entries = fields
                .into_iter()
                .map(|(key, value)| {
                    assert!(key.is_ascii());
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap(),
                        fixture_jcs(value)
                    )
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", entries.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(fixture_jcs).collect::<Vec<_>>().join(",")
        ),
        Value::Number(_) => panic!("signed AFL integers must be tagged"),
        scalar => scalar.to_string(),
    }
}

#[test]
fn published_inspection_example_reconstructs_the_frozen_signing_bytes() {
    let example: Value = serde_json::from_str(include_str!(
        "../../../../../fixtures/afl-approval/decision.json"
    ))
    .unwrap();
    validate("decision-v3", &example);
    let choices = example["choice_preimages"].as_object().unwrap();
    for (name, entry) in choices {
        let preimage = &entry["canonical_jcs_object"];
        assert_eq!(preimage["choice"].as_str(), Some(name.as_str()));
        assert_eq!(entry["sha256"], digest(fixture_jcs(preimage).as_bytes()));
    }
    assert_eq!(
        fixture_jcs(&choices["open_pr"]["canonical_jcs_object"]).as_bytes(),
        include_bytes!("../../../../../fixtures/afl-approval/decision-preimage.jcs"),
    );
    validate(
        "status-v1",
        &json!({
            "schema": "afl/status@1",
            "run_id": example["run_id"],
            "workflow_id": "reference",
            "pin_digest": example["pin_digest"],
            "status": "waiting_decision",
            "active_frames": [example["frame_key"]],
            "pending_decisions": [example],
        }),
    );
}

#[test]
fn waiting_decisions_apply_signed_approval_and_retain_signed_denial() {
    let f = Fixture::new();
    let checksum = digest(b"fixture");
    let content = format!("artifact:{checksum}@text/plain:7");
    f.write(
        "inputs.json",
        &json!({"content": content, "checksum": checksum}).to_string(),
    );
    let pin = f.pin(DECISION, true);
    for (choice, signed_start) in [("yes", false), ("no", false), ("yes", true), ("no", true)] {
        let start = ["start", &pin, "--inputs", "inputs.json"];
        let before_admission = now().map_err(|error| error.message).unwrap();
        let started = if signed_start {
            let challenge = f.requester_challenge(&pin);
            let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
            let signature = sign(&f.starter, preimage.as_bytes());
            let mut args = start.to_vec();
            args.extend([
                "--on-behalf-of",
                STARTER,
                "--requester-nonce",
                challenge["nonce"].as_str().unwrap(),
                "--requester-signature",
                &signature,
            ]);
            f.json(&args, 0, None)
        } else {
            f.json(&start, 0, None)
        };
        validate("status-v1", &started);
        assert_eq!(started["schema"], "afl/status@1");
        assert_eq!(started["workflow_id"], "gated");
        assert_eq!(started["pin_digest"], pin);
        assert_eq!(started["status"], "waiting_decision");
        assert_eq!(started["active_frames"], json!(["fk1:allow"]));
        let run = started["run_id"].as_str().unwrap();
        for command in ["status", "wait", "resume"] {
            assert_eq!(f.json(&[command, run], 0, None), started);
        }
        let inspect = ["decide", run, "--step", "allow", "--inspect"];
        let inspected = f.json(&inspect, 0, None);
        validate("decision-v3", &inspected);
        assert_eq!(started["pending_decisions"], json!([inspected]));
        assert_eq!(inspected["schema"], "afl/decision@3");
        assert_eq!(inspected["run_id"], run);
        assert_eq!(inspected["step_path"], "allow");
        assert_eq!(inspected["frame_key"], "fk1:allow");
        assert_eq!(
            inspected["authority"]["quorum"],
            json!({"group": "reviewers", "k": 1})
        );
        assert_eq!(inspected["authorized_choices"], json!(["yes"]));
        assert_eq!(inspected["consumer_op_id"], "@std/control@1.decide@1");
        assert_eq!(inspected["state"], "pending");
        assert_eq!(inspected["received_principals"], json!([]));
        assert_eq!(inspected["excluded_principals"], json!([STARTER]));
        assert!(inspected.get("signed_preimage_sha256").is_none());
        let mut show_diff = inspect.to_vec();
        show_diff.push("--show-diff");
        f.json(&show_diff, 3, None);

        let args: Value =
            serde_json::from_str(inspected["consumer_args_jcs"].as_str().unwrap()).unwrap();
        let bindings = args["business_args"]["bindings"].as_array().unwrap();
        assert_eq!(bindings.len(), 2);
        assert!(bindings.contains(&json!({"$artifact_ref": content})));
        assert!(bindings.contains(&json!({"$digest": checksum})));
        let choices = inspected["choice_preimages"].as_object().unwrap();
        assert_eq!(choices.len(), 2);
        for offered in ["yes", "no"] {
            let item = &choices[offered];
            let object = &item["canonical_jcs_object"];
            assert_eq!(object["choice"], offered);
            assert_eq!(object["run_id"], run);
            assert_eq!(object["nonce"], inspected["nonce"]);
            assert_eq!(object["pin_digest"], pin);
            assert_eq!(
                object["consumer_binding"]["args_jcs"],
                inspected["consumer_args_jcs"]
            );
            assert_eq!(item["sha256"], digest(fixture_jcs(object).as_bytes()));
        }
        let preimage = fixture_jcs(&choices[choice]["canonical_jcs_object"]);
        let receipt = json!({
            "schema": "afl/signed-decision@3",
            "canonical_preimage_jcs": preimage,
            "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
        });
        let submit = ["decide", run, "--step", "allow", "--choice", choice];
        let mut bad = receipt.clone();
        bad["signatures"][0]["signature"] = json!(sign(&f.starter, preimage.as_bytes()));
        f.json(&submit, 3, Some(&bad));
        f.host(false, &[APPROVER]);
        f.json(&submit, 3, Some(&receipt));
        let revoked = f.json(&inspect, 0, None);
        assert_eq!(revoked["state"], "pending");
        assert_eq!(revoked["excluded_principals"], json!([APPROVER, STARTER]));
        assert_eq!(revoked["received_principals"], json!([]));
        assert_eq!(revoked["choice_preimages"], inspected["choice_preimages"]);
        f.host(false, &[]);

        let result = f.json(&submit, 0, Some(&receipt));
        validate("status-v1", &result);
        assert_eq!(result["active_frames"], json!([]));
        assert_eq!(result["pending_decisions"], json!([]));
        if choice == "yes" {
            assert_eq!(result["status"], "succeeded");
            assert_eq!(result["outputs"], json!({"complete": true}));
        } else {
            assert_eq!(result["status"], "cancelled");
            assert_eq!(result["reason"], "approval declined");
            assert!(result.get("outputs").is_none());
        }
        for command in ["status", "wait", "resume"] {
            assert_eq!(f.json(&[command, run], 0, None), result);
        }
        f.json(&submit, 3, Some(&receipt));

        let store = Store::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        let key = afl_engine::storage::DecisionKey {
            run_id: run.into(),
            frame: FrameKey::new("fk1:allow").unwrap(),
            step_id: "allow".into(),
            nonce: inspected["nonce"].as_str().unwrap().into(),
        };
        let saved = approval::inspect_receipt(&store, &key).unwrap().unwrap();
        assert_eq!(serde_json::to_value(saved).unwrap(), receipt);
        let (settled, disposition) =
            approval::inspect_decision(&store, &key, &Default::default()).unwrap();
        assert_eq!(
            disposition == afl_engine::storage::DecisionStatus::Denied,
            choice == "no"
        );
        validate("decision-v3", &settled);
        assert_eq!(
            settled["state"],
            if choice == "yes" {
                "approved"
            } else {
                "cancelled"
            }
        );
        assert_eq!(settled["received_principals"], json!([APPROVER]));
        assert_eq!(settled["signed_preimage_sha256"], choices[choice]["sha256"]);
        let admission = store.run_admitted_at_ms(run).unwrap().unwrap();
        let after_completion = now().map_err(|error| error.message).unwrap();
        assert!((before_admission..=after_completion).contains(&admission));
        let checkpoint = store.checkpoint(run, &terminal_frame()).unwrap().unwrap();
        validate(
            "cli-terminal-v1",
            &serde_json::from_slice(&checkpoint).unwrap(),
        );
    }
}

#[test]
fn resume_reuses_loop_checkpoints_and_settles_the_same_signed_local_effect() {
    use afl_engine::storage::{DecisionStatus, EffectState};

    let f = Fixture::new();
    f.write("inputs.json", "{}");
    f.write("policy.toml", "schema = \"afl/policy@9\"\nmax_rounds = 2\n");
    let pin = f.pin(
        r#"afl 1
workflow gated {
  policy { max_rounds: Int<1..3> }
  limits { max_wall: 2h, max_active_wall: 1h }
  step result = revise(initial: { number: 0 }, max_iterations: policy.max_rounds, on_exhaust: emit_state) state {
    let next = state.number + 1
    continue { number: next }
  }
  step allow = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1h, bind: [result.number])
  outputs { count: result.number }
}
"#,
        true,
    );
    let started = f.json(&["start", &pin, "--inputs", "inputs.json"], 0, None);
    assert_eq!(started["status"], "waiting_decision");
    let run = started["run_id"].as_str().unwrap();
    let path = f.dir.path().join("state/afl/runs.sqlite");
    let frame = FrameKey::new("fk1:result@1/next").unwrap();
    let store = Store::open(&path).unwrap();
    let checkpoint = store.checkpoint(run, &frame).unwrap().unwrap();
    drop(store);
    assert_eq!(f.json(&["resume", run], 0, None), started);

    let inspected = f.json(&["decide", run, "--step", "allow", "--inspect"], 0, None);
    assert_eq!(inspected, started["pending_decisions"][0]);
    let preimage = fixture_jcs(&inspected["choice_preimages"]["yes"]["canonical_jcs_object"]);
    let receipt = json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
    });
    let submit = ["decide", run, "--step", "allow", "--choice", "yes"];
    let stopped = f.run_until(&submit, Some(&receipt), true);
    assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");

    let duplicate = f.json(&submit, 3, Some(&receipt));
    assert_eq!(
        duplicate,
        json!({
            "schema": "af/error@2",
            "command": "af lang decide",
            "error": format!("{run}: decision is already settled"),
            "exit_code": 3,
        })
    );

    let store = Store::open(&path).unwrap();
    let key = approval::waiting_decision(&store, run).unwrap().unwrap();
    let (_, consumed) = store.decision(&key).unwrap().unwrap();
    let DecisionStatus::Consumed { receipt_id, effect } = &consumed else {
        panic!("decision not committed: {consumed:?}");
    };
    assert_eq!(key.nonce, inspected["nonce"]);
    assert_eq!(receipt_id, &digest(preimage.as_bytes()));
    assert_eq!(effect.effect_id, digest(key.nonce.as_bytes()));
    let (request, state) = store.effect(effect).unwrap().unwrap();
    assert_eq!(state, EffectState::Reserved);
    assert!(store.checkpoint(run, &terminal_frame()).unwrap().is_none());
    drop(store);

    let resumed = f.json(&["resume", run], 0, None);
    assert_eq!(resumed["run_id"], run);
    assert_eq!(resumed["pin_digest"], pin);
    assert_eq!(resumed["status"], "succeeded");
    assert_eq!(resumed["outputs"], json!({"count": 2}));
    assert_eq!(f.json(&["resume", run], 0, None), resumed);
    f.json(&submit, 3, Some(&receipt));
    let store = Store::open(&path).unwrap();
    assert_eq!(store.decision(&key).unwrap().unwrap().1, consumed);
    let saved = approval::inspect_receipt(&store, &key).unwrap().unwrap();
    assert_eq!(serde_json::to_value(saved).unwrap(), receipt);
    assert_eq!(
        store.effect(effect).unwrap().unwrap(),
        (
            request,
            EffectState::Completed(br#"{"choice":"yes"}"#.to_vec())
        ),
    );
    assert_eq!(store.checkpoint(run, &frame).unwrap().unwrap(), checkpoint);
    let db =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let counts: (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM decisions WHERE run_id = ?1),
                    (SELECT count(*) FROM effects WHERE run_id = ?1)",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1));
}

#[test]
fn show_diff_prints_only_the_exact_verified_patch_bytes() {
    use afl_engine::approval::{Admission, Consumer, DecisionSpec, GitSubject, Quorum};

    let f = Fixture::new();
    let pin = f.pin(DECISION, true);
    let state = State(f.dir.path().join("state/afl"));
    let host: host::Host =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let loaded = LoadedPin::reopen(&state, &pin, &host, false).ok().unwrap();
    let checksum = digest(b"fixture");
    let content = format!("artifact:{checksum}@text/plain:7");
    let inputs = Inputs::parse(json!({"content": content, "checksum": checksum}).to_string())
        .ok()
        .unwrap();
    state
        .put("inputs", &inputs.id, inputs.bytes.as_bytes())
        .ok()
        .unwrap();
    let context = loaded.context(&pin, &inputs, &host, None).ok().unwrap();
    let mut store = state.store(true).ok().unwrap();
    let time = now().ok().unwrap();
    approval::admit_local_actor(
        &mut store,
        context.clone(),
        &loaded.trust,
        &host.revoked_principals,
        time,
    )
    .unwrap();
    let patch =
        b"diff --git a/answer b/answer\n--- a/answer\n+++ b/answer\n@@ -1 +1 @@\n-\xff\n+answer\n";
    let patch_id = digest(patch);
    let prepared = approval::prepare(
        &mut store,
        &DecisionSpec {
            run_id: context.run_id.clone(),
            frame: FrameKey::new("fk1:allow").unwrap(),
            step_id: "allow".into(),
            expires_at_ms: time + 60_000,
            choices: ["yes".into()].into(),
            authorized_choices: ["yes".into()].into(),
            quorum: Quorum {
                group: "reviewers".into(),
                k: 1,
            },
            require_groups: Default::default(),
            all_of_groups: Default::default(),
            exclude_principals: Default::default(),
            prompt_digest: digest(b"review the patch"),
            consumer: Consumer {
                frame: FrameKey::new("fk1:publish").unwrap(),
                op_id: "@af/git@1.open_pr@1".into(),
                args: Default::default(),
                git: Some(GitSubject {
                    repository: context.repository,
                    base: "a".repeat(40),
                    head: "b".repeat(40),
                    cumulative_diff_digest: patch_id.clone(),
                    changed_paths: vec!["answer".into()],
                }),
                memory_snapshots: Vec::new(),
            },
        },
        &Admission {
            trust: &loaded.trust,
            revoked: &host.revoked_principals,
            now_ms: time,
        },
    )
    .unwrap();
    drop(store);
    let args = ["decide", &context.run_id, "--step", "allow", "--inspect"];
    let document = f.json(&args, 0, None);
    validate("decision-v3", &document);
    assert_eq!(document["diff_ref"], patch_id);
    assert_eq!(document["changed_paths"], json!(["answer"]));
    assert_eq!(
        fixture_jcs(&document["choice_preimages"]["yes"]["canonical_jcs_object"]).as_bytes(),
        prepared.signing_bytes("yes").unwrap(),
    );
    let mut show = args.to_vec();
    show.push("--show-diff");
    f.json(&show, 3, None);
    state.put("patch", &patch_id, patch).ok().unwrap();
    let shown = f.run(&show, None);
    assert!(shown.status.success());
    assert_eq!(shown.stderr, patch);
    assert_eq!(shown.stdout, f.run(&args, None).stdout);

    fs::write(state.object("patch", &patch_id).ok().unwrap(), b"tampered").unwrap();
    let refused = f.json(&show, 3, None);
    assert!(refused.get("choice_preimages").is_none());
}

#[test]
fn unsafe_local_requires_host_and_command_consent() {
    let f = Fixture::new();
    f.write("pipeline.afl", &SIMPLE.replace("simple", "local_dev"));
    f.write("inputs.json", r#"{"count":1}"#);
    f.json(&["pkg", "lock", "pipeline.afl"], 0, None);
    f.json(
        &["trust-dev-init", "--unsafe-local-dev", "--out", "dev.toml"],
        0,
        None,
    );
    f.json(
        &["trust-dev-init", "--unsafe-local-dev", "--out", "dev.toml"],
        3,
        None,
    );
    let mut args = vec![
        "pin",
        "pipeline.afl",
        "--env",
        "env.toml",
        "--trust",
        "dev.toml",
        "--allow-unsafe-local-trust",
    ];
    f.json(&args, 3, None);
    f.host(true, &[]);
    args.pop();
    f.json(&args, 3, None);
    args.push("--allow-unsafe-local-trust");
    let pinned = f.json(&args, 0, None);
    let pin = pinned["pin_digest"].as_str().unwrap();
    f.json(&["start", pin, "--inputs", "inputs.json"], 3, None);
    let started = f.json(
        &[
            "start",
            pin,
            "--inputs",
            "inputs.json",
            "--allow-unsafe-local-trust",
        ],
        0,
        None,
    );
    let run = started["run_id"].as_str().unwrap();
    f.json(&["resume", run], 3, None);
    f.json(&["resume", run, "--allow-unsafe-local-trust"], 0, None);
    f.host(false, &[]);
    f.json(&["resume", run, "--allow-unsafe-local-trust"], 3, None);
}

#[test]
fn reports_uninstalled_connector_and_refuses_later_features() {
    let f = Fixture::new();
    f.write("inputs.json", "{}");
    let pin = f.pin(
        r#"afl 1
import "@std/notify@1" as notify
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m }
  step send = call notify.send@1(recipient: policy.reviewers, message: "hello", timeout: 1m)
  outputs { complete: true }
}
"#,
        true,
    );
    let failed = f.json(&["start", &pin, "--inputs", "inputs.json"], 1, None);
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["reason"]
            .as_str()
            .unwrap()
            .contains("@std/notify@1.send@1")
    );
    assert_eq!(
        failed,
        f.json(&["status", failed["run_id"].as_str().unwrap()], 0, None)
    );
    let missing = f.json(
        &["restart", "run", "--pin", &pin, "--from", "send"],
        3,
        None,
    );
    assert!(missing["error"].as_str().unwrap().contains("not found"));
    let source_run_id = failed["run_id"].as_str().unwrap();
    let dry = f.json(
        &[
            "restart",
            "--pin",
            &pin,
            "--from",
            source_run_id,
            "--dry-run",
        ],
        0,
        None,
    );
    assert_eq!(dry["schema"], "afl/migration@1");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["compatible"], true);
    assert_eq!(dry["verification"]["from_step"], "send");

    let state = State(f.dir.path().join("state/afl"));
    fs::write(state.0.join("stop-after-cutover-pending"), []).unwrap();
    let incompatible = ["restart", source_run_id, "--pin", &pin, "--from", "missing"];
    assert_eq!(f.run(&incompatible, None).status.code(), Some(99));
    let store = state.store(false).ok().unwrap();
    let pending = store
        .active_migration_for_source(source_run_id)
        .unwrap()
        .unwrap();
    let refused = f.json(&incompatible, 3, None);
    assert!(refused["error"].as_str().unwrap().contains("missing"));
    let aborted = store.migration(&pending.migration_id).unwrap().unwrap();
    assert_eq!(
        aborted.state,
        afl_engine::storage::CutoverState::AbortedUnfenced
    );
    assert_eq!(aborted.fence_epoch, pending.fence_epoch + 1);
    assert!(store.run(&pending.target_run_id).unwrap().is_none());

    let migrated = f.json(
        &["restart", "--pin", &pin, "--from", source_run_id],
        0,
        None,
    );
    assert_eq!(migrated["schema"], "afl/migration@1");
    assert_eq!(migrated["state"], "committed");
    assert_eq!(migrated["source_run_id"], source_run_id);
    let target_run_id = migrated["target_run_id"].as_str().unwrap();
    assert_ne!(target_run_id, source_run_id);
    let target_status = f.json(&["status", target_run_id], 0, None);
    assert_eq!(target_status["run_id"], target_run_id);
    assert_eq!(target_status["pin_digest"], pin);

    assert_eq!(
        f.json(
            &["restart", "--pin", &pin, "--from", source_run_id],
            0,
            None
        ),
        migrated,
    );

    let rejected = f.json(&["compile", "pipeline.afl", "--opt=default"], 1, None);
    assert_eq!(rejected["diagnostics"][0]["code"], "E0901");
}

#[test]
fn unavailable_publisher_is_refused_before_preparing_approval() {
    let f = Fixture::new();
    f.write(
        "inputs.json",
        r#"{"repo":"local/example","target_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
    );
    let pin = f.pin(
        r#"afl 1
import "@af/git@1" as git
workflow publish {
  inputs { repo: git.RepoSlug, target_sha: git.Sha }
  limits { max_wall: 6m, max_active_wall: 3m }
  step approve = decide(choice: ["ok", "no"], authorized_choices: ["ok"], quorum: 1 of policy.reviewers, expires: 2m, bind: [in.repo, in.target_sha])
  require approve is "ok" else cancel("Tag declined")
  step tag = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 1m)
  outputs { commit_sha: tag.commit_sha }
}
"#,
        true,
    );
    let status = f.json(&["start", &pin, "--inputs", "inputs.json"], 1, None);
    validate("status-v1", &status);
    assert_eq!(status["status"], "failed");
    assert!(
        status["reason"]
            .as_str()
            .unwrap()
            .contains("adapter unavailable for @af/git@1.tag@1")
    );
    let state = State(f.dir.path().join("state/afl"));
    let store = state
        .store(false)
        .unwrap_or_else(|err| panic!("{}", err.message));
    let run_id = status["run_id"].as_str().unwrap();
    assert!(
        approval::waiting_decision(&store, run_id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .checkpoint(run_id, &FrameKey::new("fk1:tag").unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn signed_reference_workflows_admit_the_full_environment() {
    const ENVIRONMENT: &str =
        include_str!("../../../../../docs/design/afl-v1/scenarios/afl.env.example.toml");
    let f = Fixture::new();
    let trust = format!(
        r#"schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"
[packages."@af/git@1"]
max_output_trust = "VerifiedOp"
allowed_ops = ["fetch_pr", "checkout_worktree", "apply_patch", "seal_snapshot", "release_worktree", "merge", "open_pr"]
allowed_attestations = ["observation", "independent"]
allowed_effect_classes = ["read_only", "reconcilable_mutation", "cas_mutation"]
protected_paths = [".github/**", "build.rs", ".cargo/**"]

[packages."@af/review@1"]
max_output_trust = "VerifiedOp"
allowed_ops = ["summarize_reviews", "evaluate_gate", "verify_goal"]
allowed_attestations = ["independent"]
allowed_effect_classes = ["read_only"]

[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[principals."{STARTER}"]
pubkey = "{}"
[principals."{APPROVER}"]
pubkey = "{}"
[principals."principal:maintainer"]
pubkey = "{}"
[principals."principal:security"]
pubkey = "{}"
[principals."principal:ci"]
pubkey = "{}"
[owners]
maintainers = ["{APPROVER}", "principal:maintainer"]
sec_lead = ["principal:security"]
ci_owners = ["principal:ci"]

[workflows.develop_af_issue_rc1]
repositories = ["local/example", "local/other"]
allowed_ops = ["@af/github@2.fetch_issue@2", "@af/git@1.checkout_worktree@1", "@af/git@1.release_worktree@1", "@af/git@1.seal_snapshot@1", "@af/git@1.open_pr@1", "@std/agent@1.run@1", "@std/exec@1.run@1", "@std/notify@1.send@1", "@af/review@1.evaluate_gate@1", "@af/review@1.verify_goal@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.diverse_code_review_and_merge]
repositories = ["local/example", "local/other"]
allowed_ops = ["@af/git@1.fetch_pr@1", "@std/agent@1.run@1", "@af/review@1.summarize_reviews@1", "@std/notify@1.send@1", "@af/git@1.merge@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 2
required_groups = []
protected_paths = []
"#,
        public(&f.starter),
        public(&f.approver),
        public(&SigningKey::from_bytes(&[10; 32])),
        public(&SigningKey::from_bytes(&[11; 32])),
        public(&SigningKey::from_bytes(&[12; 32])),
    );
    f.sign_trust(&trust);
    let policy = "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n";
    let issue_policy = format!("trusted_issue_authors = [\"{APPROVER}\"]\nmax_dev_rounds = 3\n");
    let sources = [
        (
            include_str!("../../../../../docs/design/afl-v1/scenarios/af-dev-issue.afl"),
            json!({"repo": "local/example", "issue_number": 1}),
            "[providers.codex_sol]",
            "gpt-6.2-sol",
            issue_policy.as_str(),
        ),
        (
            include_str!("../../../../../docs/design/afl-v1/scenarios/review-pipeline.afl"),
            json!({"repo": "local/example", "pr_number": 1, "head_sha": "a".repeat(40)}),
            "[providers.gemini_carbon]",
            "gemini-4-carbon-high",
            "",
        ),
    ];
    let args = [
        "pin",
        "pipeline.afl",
        "--env",
        "env.toml",
        "--trust",
        "trust.toml",
        "--policy",
        "policy.toml",
    ];
    for (source, mut inputs, table, model, bounds) in sources {
        f.write("policy.toml", &format!("{policy}{bounds}"));
        f.write("env.toml", ENVIRONMENT);
        let pin = f.pin(source, true);
        f.write("inputs.json", &inputs.to_string());
        let challenge = f.requester_challenge(&pin);
        validate("auth-challenge-v1", &challenge);
        assert_eq!(challenge["pin_digest"], pin);
        if bounds.is_empty() {
            f.write("policy.toml", &format!("{policy}max_dev_rounds = 3\n"));
            let refused = f.json(&args, 3, None);
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("max_dev_rounds")
            );
            f.write("policy.toml", policy);
        }

        inputs["repo"] = json!("local/other");
        f.write("inputs.json", &inputs.to_string());
        let invalid_repo = f.run(
            &[
                "auth-challenge",
                &pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            None,
        );
        assert_eq!(invalid_repo.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&invalid_repo.stdout).contains("outside allowlist"));

        f.write(
            "env.toml",
            &ENVIRONMENT.replace(table, "[providers.undeclared_in_source]"),
        );
        f.json(&args, 3, None);
        f.write("env.toml", &ENVIRONMENT.replace(model, "different-model"));
        f.json(&args, 3, None);
    }

    f.write("env.toml", ENVIRONMENT);
    f.write("trust.toml", &trust);
    f.json(&args, 3, None);
    f.sign_trust(&trust.replace("sec_lead = [\"principal:security\"]\n", ""));
    let missing_group = f.run(&args, None);
    assert!(!missing_group.status.success());
    assert!(String::from_utf8_lossy(&missing_group.stdout).contains("sec_lead"));
}

#[test]
fn provider_adapter_authorizes_and_materializes_read_only_memory_bindings() {
    use afl_engine::{
        reducer::execution::{AgentMemoryBinding, Call, Host, capture_memory_snapshots},
        storage::{EventLogAppend, MemoryScopeKey, RunHeader},
    };
    use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicBool, time::Duration};

    let f = Fixture::new();
    let harness = f.dir.path().join("dummy-harness");
    fs::write(&harness, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&harness, fs::Permissions::from_mode(0o755)).unwrap();
    let secret = f.dir.path().join("signer.key");
    let keys = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    fs::write(&secret, keys.sk.to_box(None).unwrap().into_string()).unwrap();
    let public_key = keys.pk.to_box().unwrap().into_string();
    let bearer = f.dir.path().join("bearer");
    fs::write(&bearer, "fixture-bearer").unwrap();
    for file in [&secret, &bearer] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let env = r#"schema = "afl-env/1"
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
"#;
    let workflow = r#"afl 1
workflow unavailable {
  policy {
    org_ns: Text
  }
  limits {
    max_wall: 5m
    max_active_wall: 4m
    max_cost_usd: 1
  }
  memory kv_run : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory log_ent : EventLog<Text> {
    scope: entity("e1")
    min_trust: VerifiedOp
  }
  agent reader {
    provider: env.fixture
    read_only: true
    memory: [kv_run, log_ent]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["check memory"]
    max_tokens: 100
    on_overflow: fail
  }
  step response = agent.run(agent: reader, context: ctx)
  outputs { value: response.blockers }
}
"#;
    f.write("env.toml", env);
    f.write("workflow.afl", workflow);
    f.json(&["pkg", "lock", "workflow.afl"], 0, None);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\norg_ns = \"org:acme\"\n",
    );
    f.write("inputs.json", "{}");

    let args_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["provider", "context", "model"],
        "properties": {
            "provider": {"const": "fixture"},
            "context": {"type": "object"},
            "model": {"const": "fixture-model"}
        }
    });
    let result_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["blockers", "summary"],
        "properties": {
            "blockers": {"type": "integer"},
            "summary": {"type": "string"}
        }
    });
    let schema_id = af_connector::schema_digest(&json!({})).unwrap();
    let uid = nix::unistd::geteuid().as_raw().to_string();
    let root_pub = public(&f.root);
    let host_json = json!({
        "anchor": {
            "minimum_serial": 1,
            "roots": {
                "threshold": 1,
                "keys": { "root": root_pub }
            },
            "policy_admins": {
                "threshold": 1,
                "keys": { "root": root_pub }
            }
        },
        "actors": {
            (uid): STARTER
        },
        "execution": {
            "clock": {"max_slew_ppm": 100500, "utc_error_ms": 20},
            "run_ceiling": {"cost_microusd": 250000, "tokens": 120},
            "providers": {
                "fixture": {
                    "harness": {
                        "executable": harness.canonicalize().unwrap(),
                        "executable_digest": digest(&fs::read(&harness).unwrap()),
                        "authority_instance_id": "local-fixture",
                        "repositories": ["local/example"],
                        "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id).unwrap(),
                        "operation": {
                            "name": "@std/agent@1.run@1",
                            "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                            "args_schema": args_schema,
                            "effect_class": "inference",
                            "max_result_bytes": 512
                        },
                        "result_schema": result_schema,
                        "ceiling": {"cost_microusd": 250000, "tokens": 120}
                    },
                    "environment_digest": digest(env.as_bytes()),
                    "endpoint": {
                        "hostname": "fixture.invalid",
                        "address": "127.0.0.1",
                        "port": 443,
                        "path": "/inference"
                    },
                    "credential_ref": "fixture://afl",
                    "bearer_file": bearer.canonicalize().unwrap(),
                    "minisign_secret_key": secret.canonicalize().unwrap(),
                    "minisign_public_key": public_key,
                    "max_request_bytes": 4096,
                    "max_response_bytes": 512,
                    "max_output_tokens": 16,
                    "hard_cost_cap_microusd": 250000
                }
            }
        }
    });
    let host: host::Host = serde_json::from_value(host_json).unwrap();
    let state_dir = f.dir.path().join("state-mem");
    fs::create_dir(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State(state_dir);

    let pin = LoadedPin::load(
        f.dir.path().join("workflow.afl"),
        f.dir.path().join("env.toml"),
        f.dir.path().join("trust.toml"),
        Some(f.dir.path().join("policy.toml")),
        None,
        |trust| host.verify(trust, false, now()?),
    )
    .unwrap_or_else(|e| panic!("LoadedPin::load failed: {}", e.message));
    let encoded_pin = serde_json::to_vec(&pin.pin).unwrap();
    let pin_id = digest(&encoded_pin);
    state.put("pin", &pin_id, &encoded_pin).ok().unwrap();
    let inputs = Inputs::parse("{}".into()).ok().unwrap();
    let mut run = pin.context(&pin_id, &inputs, &host, None).ok().unwrap();
    execution::BoundExecution::bind(&state, &mut run, &pin, &host)
        .ok()
        .unwrap();

    let mut store = state.store(true).ok().unwrap();
    store
        .record_run(
            &run.run_id,
            &RunHeader {
                pin_digest: run.pin_digest.clone(),
                bytes: Vec::new(),
            },
        )
        .unwrap();
    let run_scope = MemoryScopeKey::for_run(&run.run_id).unwrap();
    let ent_scope = MemoryScopeKey::for_entity("org:acme", br#""e1""#).unwrap();
    store
        .memory_kv_put(&run_scope, "kv_run", br#""k1""#, br#""v1""#)
        .unwrap();
    store
        .memory_event_log_append(&EventLogAppend {
            run_id: &run.run_id,
            scope: &ent_scope,
            memory_name: "log_ent",
            idempotency_key: "ev-1",
            join_barrier_epoch: 0,
            canonical_frame_key: &FrameKey::new("fk1:/step").unwrap(),
            local_seq: 0,
            payload: br#""audit-entry""#,
        })
        .unwrap();

    let bound = execution::BoundExecution::open(&state, &run)
        .ok()
        .unwrap()
        .expect("bound execution");
    let runtime = bound.runtime(&state, &host, &pin, &run, None).ok().unwrap();
    let provider_pin = &bound.policy().providers["fixture"];
    let frame = FrameKey::new("fk1:/response").unwrap();
    let cancel = AtomicBool::new(false);
    let base_args = json!({
        "provider": "fixture",
        "model": "fixture-model",
        "context": {
            "include": ["check memory"],
            "mounts": {},
            "max_tokens": 100
        }
    });
    let bindings = vec![
        AgentMemoryBinding {
            name: "kv_run".into(),
            scope_key: run_scope.as_str().into(),
            kind: "key_value".into(),
            min_trust: "TaskOutput".into(),
            read_only: true,
        },
        AgentMemoryBinding {
            name: "log_ent".into(),
            scope_key: ent_scope.as_str().into(),
            kind: "event_log".into(),
            min_trust: "VerifiedOp".into(),
            read_only: true,
        },
    ];
    let snapshots_v1 = capture_memory_snapshots(&store, &bindings, 4096).unwrap();
    let result_type = json!({"kind": "schema", "value": ["@std/agent@1/ReviewReport"]});
    let call = Call {
        frame: &frame,
        operation: "@std/agent@1.run@1",
        arguments: &base_args,
        provider: Some("fixture"),
        pin: provider_pin,
        timeout: Duration::from_secs(60),
        tools: &[],
        memory_bindings: bindings.clone(),
        memory_snapshots: snapshots_v1.clone(),
        read_only: true,
        result_type: &result_type,
        placement: None,
        pool_target: None,
        local_launch_lock: None,
        workspace_access: None,
        cancellation: &cancel,
    };

    // Installed Runtime / ProviderAdapter authorizes read-only durable memory bindings.
    assert!(runtime.authorize(&run, &call).is_ok());

    // Writable memory binding is rejected fail-closed.
    let mut writable_bindings = bindings.clone();
    writable_bindings[0].read_only = false;
    let writable_call = Call {
        memory_bindings: writable_bindings,
        ..call
    };
    assert!(runtime.authorize(&run, &writable_call).is_err());

    // Materialized read-only snapshot is rendered strictly from already-captured snapshots.
    let adapter = runtime.provider_adapter("fixture").unwrap();
    let mut args_v1 = base_args.clone();
    let call_v1 = Call {
        memory_bindings: bindings.clone(),
        memory_snapshots: snapshots_v1.clone(),
        ..writable_call
    };
    adapter
        .materialize_memory_context(&call_v1, &mut args_v1)
        .unwrap();
    let include_v1 = args_v1["context"]["include"].as_array().unwrap();
    assert_eq!(include_v1.len(), 3);
    assert!(include_v1[1].as_str().unwrap().contains("\"key\":\"k1\""));
    assert!(include_v1[1].as_str().unwrap().contains("\"value\":\"v1\""));
    assert!(
        include_v1[2]
            .as_str()
            .unwrap()
            .contains("\"payload\":\"audit-entry\"")
    );
    let digest_v1 = af_connector::schema_digest(&args_v1).unwrap();

    // Mutating live SQLite does NOT change what ProviderAdapter materializes for call_v1.
    store
        .memory_kv_put(&run_scope, "kv_run", br#""k1""#, br#""v2""#)
        .unwrap();
    let mut args_v1_replay = base_args.clone();
    adapter
        .materialize_memory_context(&call_v1, &mut args_v1_replay)
        .unwrap();
    assert_eq!(
        af_connector::schema_digest(&args_v1_replay).unwrap(),
        digest_v1
    );

    // Missing or tampered snapshots fail closed.
    let missing_snap_call = Call {
        memory_snapshots: Vec::new(),
        ..call_v1
    };
    assert!(
        adapter
            .materialize_memory_context(&missing_snap_call, &mut base_args.clone())
            .is_err()
    );

    // Fresh pre-reservation capture observes the new "v2" state and produces a new digest.
    let snapshots_v2 = capture_memory_snapshots(&store, &bindings, 4096).unwrap();
    let call_v2 = Call {
        memory_snapshots: snapshots_v2,
        ..missing_snap_call
    };
    let mut args_v2 = base_args.clone();
    adapter
        .materialize_memory_context(&call_v2, &mut args_v2)
        .unwrap();
    let digest_v2 = af_connector::schema_digest(&args_v2).unwrap();
    assert_ne!(digest_v1, digest_v2);
}

#[test]
fn ordinary_local_connector_refuses_omitted_result_schema() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("conn");
    fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let canon_exe = exe.canonicalize().unwrap();
    let args_schema = json!({"type": "object", "additionalProperties": false});
    let schema_id = af_connector::schema_digest(&json!({})).unwrap();
    let conn_json = json!({
        "executable": canon_exe,
        "executable_digest": digest(&fs::read(&canon_exe).unwrap()),
        "authority_instance_id": "local-conn",
        "repositories": ["local/example"],
        "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id).unwrap(),
        "operation": {
            "name": "@af/github@2.fetch_issue@2",
            "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
            "args_schema": args_schema,
            "effect_class": "read_only",
            "max_result_bytes": 512
        },
        "ceiling": {"cost_microusd": 0, "tokens": 0}
    });
    let connector: execution::ConnectorConfiguration = serde_json::from_value(conn_json).unwrap();
    assert!(connector.result_schema.is_none());
    // Ordinary non-provider connector fails closed both at connector construction and at
    // host planning (via BoundExecution / connector.connector()).
    assert!(connector.connector().is_err());

    let f = Fixture::new();
    let uid = nix::unistd::geteuid().as_raw().to_string();
    let root_pub = public(&f.root);
    let host_json = json!({
        "anchor": {
            "minimum_serial": 1,
            "roots": {"threshold": 1, "keys": {"root": root_pub}},
            "policy_admins": {"threshold": 1, "keys": {"root": root_pub}}
        },
        "actors": {(uid): STARTER},
        "execution": {
            "clock": {"max_slew_ppm": 100500, "utc_error_ms": 20},
            "run_ceiling": {"cost_microusd": 0, "tokens": 0},
            "connectors": {
                "@af/github@2.fetch_issue@2": {
                    "executable": canon_exe,
                    "executable_digest": digest(&fs::read(&canon_exe).unwrap()),
                    "authority_instance_id": "local-conn",
                    "repositories": ["local/example"],
                    "protocol": af_connector::protocol::Protocol::rc1(
                        af_connector::schema_digest(&json!({})).unwrap(),
                        af_connector::schema_digest(&json!({})).unwrap(),
                    ).unwrap(),
                    "operation": {
                        "name": "@af/github@2.fetch_issue@2",
                        "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                        "args_schema": args_schema,
                        "effect_class": "read_only",
                        "max_result_bytes": 512
                    },
                    "ceiling": {"cost_microusd": 0, "tokens": 0}
                }
            }
        }
    });
    let host: host::Host = serde_json::from_value(host_json).unwrap();
    let workflow = r#"afl 1
import "@af/github@2" as gh
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m }
  step issue = call gh.fetch_issue@2(repo: "local/example", issue_number: 1, timeout: 1m)
  outputs { title: issue.title }
}
"#;
    f.write("workflow.afl", workflow);
    f.write(
        "env.toml",
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100500\n",
    );
    f.json(&["pkg", "lock", "workflow.afl"], 0, None);
    let pin = LoadedPin::load(
        f.dir.path().join("workflow.afl"),
        f.dir.path().join("env.toml"),
        f.dir.path().join("trust.toml"),
        None,
        None,
        |trust| host.verify(trust, false, now()?),
    )
    .unwrap();
    let state_dir = f.dir.path().join("state-conn");
    fs::create_dir(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State(state_dir);
    let encoded_pin = serde_json::to_vec(&pin.pin).unwrap();
    let pin_id = digest(&encoded_pin);
    state.put("pin", &pin_id, &encoded_pin).ok().unwrap();
    let inputs = Inputs::parse("{}".into()).ok().unwrap();
    let mut run = pin.context(&pin_id, &inputs, &host, None).ok().unwrap();
    let err = match execution::BoundExecution::bind(&state, &mut run, &pin, &host) {
        Ok(()) => panic!("ordinary local connector without result_schema must fail declaration"),
        Err(err) => err,
    };
    assert!(
        err.message
            .contains("invalid AFL local connector declaration"),
        "{}",
        err.message
    );
}

#[test]
fn https_provider_and_remote_worker_omit_result_schema_derive_validate_and_normalize() {
    use afl_engine::{
        pool::{RemoteAllowance, RemoteDispatchRequest, WorkerCallHandler},
        reducer::execution::{Adapter, Call},
        storage::{ConsumerBinding, EffectKey, EffectRequest, FrameKey},
    };
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::atomic::AtomicBool,
        time::Duration,
    };

    let f = Fixture::new();
    // Compile a minimal C connector harness that relays req.inference and echoes the returned
    // JSON bytes directly as the result payload, so we exercise the real connector + derived
    // Operation validator + optional normalization on the generic afl-https-inference path.
    let harness_c = f.dir.path().join("echo-harness.c");
    let harness_bin = f.dir.path().join("echo-harness");
    fs::write(
        &harness_c,
        r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHECK(cond) do { if (!(cond)) _exit(__LINE__); } while (0)

static void xfer(void *buf, size_t n, int wr) {
    char *p = buf;
    while (n) {
        ssize_t k = wr ? write(0, p, n) : read(0, p, n);
        CHECK(k > 0);
        p += k;
        n -= (size_t)k;
    }
}
static void recv_frame(char *buf, size_t cap) {
    uint8_t hdr[4];
    xfer(hdr, 4, 0);
    size_t len = ((uint32_t)hdr[0] << 24) | ((uint32_t)hdr[1] << 16)
               | ((uint32_t)hdr[2] << 8) | hdr[3];
    CHECK(len > 0 && len < cap);
    xfer(buf, len, 0);
    buf[len] = '\0';
}
static void send_frame(const char *s) {
    size_t len = strlen(s);
    uint8_t hdr[4] = {len >> 24, len >> 16, len >> 8, len};
    xfer(hdr, 4, 1);
    xfer((void *)s, len, 1);
}
int main(int argc, char **argv) {
    CHECK(argc == 3 && strcmp(argv[1], "--rpc-fd") == 0 && strcmp(argv[2], "0") == 0);
    char frame[8192];
    recv_frame(frame, sizeof frame);
    CHECK(strstr(frame, "\"method\":\"hello\""));
    send_frame(frame);
    recv_frame(frame, sizeof frame);
    char *permit = strstr(frame, "\"permits\":[\"");
    CHECK(permit);
    permit += strlen("\"permits\":[\"");
    char req[512];
    int n = snprintf(req, sizeof req,
        "{\"method\":\"req.inference\",\"params\":{\"permit\":\"%.64s\","
        "\"request\":{\"model\":\"fixture-model\",\"effort\":\"low\","
        "\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],"
        "\"max_output_tokens\":12}}}", permit);
    CHECK(n > 0 && (size_t)n < sizeof req);
    send_frame(req);
    recv_frame(frame, sizeof frame);
    char *bytes = strstr(frame, "\"bytes\":[");
    CHECK(bytes);
    bytes += strlen("\"bytes\":[");
    char payload[4096];
    size_t plen = 0;
    while (*bytes && *bytes != ']') {
        char *end = NULL;
        long v = strtol(bytes, &end, 10);
        CHECK(end != bytes && plen + 1 < sizeof payload);
        payload[plen++] = (char)v;
        bytes = end;
        if (*bytes == ',') bytes++;
    }
    payload[plen] = '\0';
    char out[4608];
    int on = snprintf(out, sizeof out, "{\"method\":\"result\",\"params\":%s}", payload);
    CHECK(on > 0 && (size_t)on < sizeof out);
    send_frame(out);
    return 0;
}
"#,
    )
    .unwrap();
    assert!(
        Command::new("cc")
            .arg(&harness_c)
            .arg("-o")
            .arg(&harness_bin)
            .status()
            .unwrap()
            .success()
    );
    fs::set_permissions(&harness_bin, fs::Permissions::from_mode(0o700)).unwrap();

    let secret = f.dir.path().join("signer.key");
    let keys = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    fs::write(&secret, keys.sk.to_box(None).unwrap().into_string()).unwrap();
    let public_key = keys.pk.to_box().unwrap().into_string();
    let bearer = f.dir.path().join("bearer");
    fs::write(&bearer, "fixture-bearer").unwrap();
    for file in [&secret, &bearer] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let env = r#"schema = "afl-env/1"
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
"#;
    let workflow = r#"afl 1
schema Wrapper {
  some: Text
}
schema CustomTriage {
  blockers: Int
  confidence: Optional<Int>
  notes: Optional<Text>
  wrapper: Optional<Wrapper>
}
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m, max_cost_usd: 1 }
  agent reader {
    provider: env.fixture
    read_only: true
    timeout: 1m
    result_schema: CustomTriage
  }
  context ctx { include: ["check"], max_tokens: 100, on_overflow: fail }
  step response = agent.run(agent: reader, context: ctx)
  outputs { triage: response }
}
"#;
    f.write("env.toml", env);
    f.write("workflow.afl", workflow);
    f.json(&["pkg", "lock", "workflow.afl"], 0, None);
    let socket_path = f.dir.path().join("https-fixture.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let args_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["provider", "context", "model"],
        "properties": {
            "provider": {"const": "fixture"},
            "context": {"type": "object"},
            "model": {"const": "fixture-model"}
        }
    });
    let schema_id = af_connector::schema_digest(&json!({})).unwrap();
    let uid = nix::unistd::geteuid().as_raw().to_string();
    let root_pub = public(&f.root);
    // Deliberately OMIT `result_schema` from `providers.fixture.harness`!
    let host_json = json!({
        "anchor": {
            "minimum_serial": 1,
            "roots": {"threshold": 1, "keys": {"root": root_pub}},
            "policy_admins": {"threshold": 1, "keys": {"root": root_pub}}
        },
        "actors": {(uid): STARTER},
        "execution": {
            "clock": {"max_slew_ppm": 100500, "utc_error_ms": 20},
            "run_ceiling": {"cost_microusd": 250000, "tokens": 120},
            "providers": {
                "fixture": {
                    "harness": {
                        "executable": harness_bin.canonicalize().unwrap(),
                        "executable_digest": digest(&fs::read(&harness_bin).unwrap()),
                        "authority_instance_id": "local-fixture",
                        "repositories": ["local/example"],
                        "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id).unwrap(),
                        "operation": {
                            "name": "@std/agent@1.run@1",
                            "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                            "args_schema": args_schema,
                            "effect_class": "inference",
                            "max_result_bytes": 512
                        },
                        "ceiling": {"cost_microusd": 250000, "tokens": 120}
                    },
                    "environment_digest": digest(env.as_bytes()),
                    "endpoint": {
                        "hostname": "fixture.invalid",
                        "address": "127.0.0.1",
                        "port": 443,
                        "path": "/inference"
                    },
                    "credential_ref": "fixture://afl",
                    "bearer_file": bearer.canonicalize().unwrap(),
                    "minisign_secret_key": secret.canonicalize().unwrap(),
                    "minisign_public_key": public_key,
                    "max_request_bytes": 4096,
                    "max_response_bytes": 512,
                    "max_output_tokens": 12,
                    "hard_cost_cap_microusd": 250000,
                    "fixture_socket": socket_path
                }
            }
        }
    });
    let host: host::Host = serde_json::from_value(host_json).unwrap();
    let state_dir = f.dir.path().join("state-https");
    fs::create_dir(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State(state_dir);

    let pin = LoadedPin::load(
        f.dir.path().join("workflow.afl"),
        f.dir.path().join("env.toml"),
        f.dir.path().join("trust.toml"),
        None,
        None,
        |trust| host.verify(trust, false, now()?),
    )
    .unwrap();
    let encoded_pin = serde_json::to_vec(&pin.pin).unwrap();
    let pin_id = digest(&encoded_pin);
    state.put("pin", &pin_id, &encoded_pin).ok().unwrap();
    let inputs = Inputs::parse("{}".into()).ok().unwrap();
    let mut run = pin.context(&pin_id, &inputs, &host, None).ok().unwrap();
    // 1. Planning & runtime construction MUST succeed when provider harness omits result_schema.
    execution::BoundExecution::bind(&state, &mut run, &pin, &host)
        .ok()
        .unwrap();
    let bound = execution::BoundExecution::open(&state, &run)
        .ok()
        .unwrap()
        .unwrap();
    let runtime = bound.runtime(&state, &host, &pin, &run, None).ok().unwrap();
    let adapter = runtime.provider_adapter("fixture").unwrap();

    let step_op = pin
        .program
        .ir()
        .opcodes
        .iter()
        .find(|op| op.path == "response")
        .unwrap();
    let result_type = &step_op.operands["result_type"];
    let provider_pin = &bound.policy().providers["fixture"];
    let frame = FrameKey::new("fk1:response").unwrap();
    let cancel = AtomicBool::new(false);
    let call_args = json!({
        "provider": "fixture",
        "model": "fixture-model",
        "context": {"include": ["check"], "mounts": {}, "max_tokens": 100}
    });
    let call = Call {
        frame: &frame,
        operation: "@std/agent@1.run@1",
        arguments: &call_args,
        provider: Some("fixture"),
        pin: provider_pin,
        timeout: Duration::from_secs(15),
        tools: &[],
        memory_bindings: vec![],
        memory_snapshots: vec![],
        read_only: true,
        result_type,
        placement: None,
        pool_target: None,
        local_launch_lock: None,
        workspace_access: None,
        cancellation: &cancel,
    };
    let effect = EffectRequest {
        key: EffectKey {
            authority_instance_id: "local-fixture".into(),
            effect_id: "e1".into(),
        },
        run_id: run.run_id.clone(),
        frame: frame.clone(),
        idempotency_key: "idem-1".into(),
        consumer: ConsumerBinding {
            op_id: "@std/agent@1.run@1".into(),
            args_jcs: b"{}".to_vec(),
        },
    };

    let valid_wire = r#"{"blockers":7,"confidence":42,"notes":null,"wrapper":{"some":"value"}}"#;
    let invalid_wire = r#"{"blockers":"wrong","confidence":42,"notes":null,"wrapper":null}"#;

    // Spawn responder serving 4 requests:
    // (1) local valid, (2) local invalid, (3) remote execute, (4) remote reconcile.
    let listener_clone = listener.try_clone().unwrap();
    let server = std::thread::spawn(move || {
        for idx in 0..4 {
            let (mut sock, _) = listener_clone.accept().unwrap();
            let mut req_bytes = Vec::new();
            sock.read_to_end(&mut req_bytes).unwrap();
            let resp = match idx {
                0 | 2 => valid_wire.to_owned(),
                1 => invalid_wire.to_owned(),
                3 => {
                    let req: Value = serde_json::from_slice(&req_bytes).unwrap();
                    assert_eq!(req["method"], "GET");
                    json!({
                        "schema": "afl/inference-completed@1",
                        "identity": req["identity"],
                        "response": valid_wire,
                    })
                    .to_string()
                }
                _ => unreachable!(),
            };
            sock.write_all(resp.as_bytes()).unwrap();
        }
    });

    // 2. Local generic HTTPS dispatch derives schema, validates wire JSON, and normalizes Optional<T>.
    let (value, _) = adapter.dispatch_with_usage(&call, &effect).unwrap();
    assert_eq!(
        value,
        json!({
            "blockers": 7,
            "confidence": {"some": 42},
            "notes": null,
            "wrapper": {"some": {"some": "value"}}
        })
    );

    // 3. Invalid wire payload is rejected by the derived connector validator.
    let invalid_err = adapter
        .dispatch_with_usage(&call, &effect)
        .expect_err("invalid wire reply must be rejected by derived validator");
    assert!(
        matches!(
            invalid_err,
            afl_engine::reducer::Error::Connector(af_connector::Error::InvalidResult)
        ),
        "unexpected error: {invalid_err:?}"
    );

    // 4. Remote ProviderWorkerHandler dispatch & reconciliation resolve call.result_type from the
    //    authenticated pinned IR when harness.result_schema is omitted.
    let provider_cfg = host
        .execution
        .as_ref()
        .unwrap()
        .provider_config("fixture")
        .unwrap();
    let (decl, handler) = provider_cfg.worker_handler("fixture", &pin).ok().unwrap();
    let remote_req = RemoteDispatchRequest {
        schema: "afl/worker-dispatch@1".into(),
        pool_id: "bench_pool".into(),
        worker_fingerprint: "fp1".into(),
        lease_id: "lease-1".into(),
        adapter_digest: decl.adapter_digest.clone(),
        run_id: run.run_id.clone(),
        frame: "fk1:response".into(),
        idempotency_key: "idem-remote-1".into(),
        operation: "@std/agent@1.run@1".into(),
        provider: Some("fixture".into()),
        arguments: call_args.clone(),
        tools: vec![],
        read_only: true,
        ceiling: Some(RemoteAllowance::from(decl.ceiling)),
        timeout_ms: 15_000,
    };
    let expected_normalized = json!({
        "blockers": 7,
        "confidence": {"some": 42},
        "notes": null,
        "wrapper": {"some": {"some": "value"}}
    });
    let (remote_exec, _) = handler.execute(&remote_req, &cancel).unwrap();
    assert_eq!(remote_exec, expected_normalized);

    let (remote_reconcile, _) = handler.reconcile(&remote_req, &cancel).unwrap().unwrap();
    assert_eq!(remote_reconcile, expected_normalized);

    // 5. Forged/unrecognized frame is refused fail-closed without calling the provider.
    let forged = RemoteDispatchRequest {
        frame: "fk1:forged_step".into(),
        ..remote_req.clone()
    };
    let forged_err = handler
        .execute(&forged, &cancel)
        .expect_err("forged remote frame must be rejected fail-closed");
    assert!(
        forged_err
            .to_string()
            .contains("does not match an admitted pinned call"),
        "{forged_err}"
    );

    // 6. A second workflow Pin sharing the exact same environment, provider config (omitted
    //    result_schema), and call frame (`fk1:response`) but with a different result schema gets
    //    a distinct adapter_digest and is refused before execution or reconciliation against the
    //    first Pin's worker handler.
    let workflow_b = r#"afl 1
schema AlternateReply {
  summary: Text
  approved: Bool
}
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m, max_cost_usd: 1 }
  agent reader {
    provider: env.fixture
    read_only: true
    timeout: 1m
    result_schema: AlternateReply
  }
  context ctx { include: ["check"], max_tokens: 100, on_overflow: fail }
  step response = agent.run(agent: reader, context: ctx)
  outputs { triage: response }
}
"#;
    f.write("workflow_b.afl", workflow_b);
    f.json(&["pkg", "lock", "workflow_b.afl"], 0, None);
    let pin_b = LoadedPin::load(
        f.dir.path().join("workflow_b.afl"),
        f.dir.path().join("env.toml"),
        f.dir.path().join("trust.toml"),
        None,
        None,
        |trust| host.verify(trust, false, now()?),
    )
    .unwrap();
    let decl_b = provider_cfg
        .declaration("fixture", &pin_b, None)
        .unwrap_or_else(|err| panic!("second pin declaration failed: {}", err.message));
    assert_ne!(
        decl.adapter_digest, decl_b.adapter_digest,
        "omitted result_schema adapter_digest must bind workflow Pin IR identity"
    );
    let cross_pin_req = RemoteDispatchRequest {
        adapter_digest: decl_b.adapter_digest.clone(),
        ..remote_req
    };
    let cross_exec_err = handler
        .execute(&cross_pin_req, &cancel)
        .expect_err("cross-Pin execute must be rejected before provider invocation");
    assert!(
        cross_exec_err
            .to_string()
            .contains("request outside host provider scope"),
        "{cross_exec_err}"
    );
    let cross_reconcile_err = handler
        .reconcile(&cross_pin_req, &cancel)
        .expect_err("cross-Pin reconcile must be rejected before provider reconciliation");
    assert!(
        cross_reconcile_err
            .to_string()
            .contains("request outside host provider scope"),
        "{cross_reconcile_err}"
    );

    server.join().unwrap();
}

#[cfg(target_os = "linux")]
mod effects {
    use super::*;
    use std::{
        collections::BTreeMap,
        io::Read,
        os::unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixListener,
        },
        time::{Duration, Instant},
    };
    #[cfg(target_os = "linux")]
    mod installed_suspend_wait;
    mod local_git_cases;
    mod subrun_cases;

    const LOCAL: &str = "@std/notify@1.send@1";
    const READ: &str = "@af/github@2.fetch_issue@2";
    const READ_WORKFLOW: &str = r#"afl 1
import "@af/github@2" as github
import "@af/git@1" as git
workflow unavailable {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_wall: 5m, max_active_wall: 4m }
  step issue = call github.fetch_issue@2(repo: in.repo, issue_number: 1, timeout: 1m)
  outputs { title: issue.title }
}
"#;
    const PROVIDER: &str = "@std/agent@1.run@1";
    const LOCAL_WORKFLOW: &str = r#"afl 1
import "@std/notify@1" as notify
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m }
  step send = call notify.send@1(recipient: policy.reviewers, message: "fixture", timeout: 1m)
  outputs { complete: true }
}
"#;

    #[test]
    fn lifecycle_watch_follows_effect_bound_denial_through_resume() {
        let f = Fixture::new();
        write_fixture_host(&f, "afl-https-inference", None);
        f.write("inputs.json", r#"{"repo":"local/example"}"#);
        f.write(
            "policy.toml",
            "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
        );
        let pin = f.pin(
            r#"afl 1
import "@af/github@2" as github
import "@af/git@1" as git
workflow unavailable {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_wall: 5m, max_active_wall: 4m }
  step allow = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1m, bind: [in.repo, 1])
  require allow is "yes" else escalate("issue read declined")
  step issue = call github.fetch_issue@2(repo: in.repo, issue_number: 1, endorse_with: allow, timeout: 1m)
  outputs { title: issue.title }
}
"#,
            true,
        );
        let challenge = f.requester_challenge(&pin);
        let proof = sign(
            &f.starter,
            challenge["canonical_preimage_jcs"]
                .as_str()
                .unwrap()
                .as_bytes(),
        );
        let paused = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 0, None);
        assert_eq!(paused["status"], "waiting_decision");
        let run = paused["run_id"].as_str().unwrap();
        assert_eq!(f.json(&["status", run], 0, None), paused);
        assert_eq!(
            f.json(&["watch", run], 0, None)["status"],
            "waiting_decision"
        );
        let receipt = denial_receipt(&f, &paused);
        let mut decide = stage_7d_command(
            &f,
            &Fixture::argv(&["decide", run, "--step", "allow", "--choice", "no"]),
        )
        .env("AF_TEST_AFL_INTERRUPT_AT_COMMIT", "denied")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
        decide
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&receipt).unwrap())
            .unwrap();
        assert_eq!(decide.wait_with_output().unwrap().status.code(), Some(86));
        assert_watch_denial(&f, run, READ, false, "running");

        let log = f.dir.path().join("watch.log");
        let mut watch = stage_7d_command(&f, &["lang", "watch", run, "--interval-ms", "50"])
            .stdout(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let observe_live = |watch: &mut Child, text: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while watch.try_wait().unwrap().is_none() && Instant::now() < deadline {
                if fs::read_to_string(&log).unwrap().contains(text) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };
        let live_before_checkpoint = observe_live(&mut watch, "\nStatus: running\n");

        let checkpointed = interrupt_after_decision_checkpoint(&f, run);
        assert_eq!(checkpointed.status.code(), Some(86), "{checkpointed:?}");
        assert_watch_denial(&f, run, READ, true, "running");
        let live_after_checkpoint = observe_live(&mut watch, "\n  checkpoint  fk1:allow  ");
        let resumed = f.run(&["resume", run], None);
        let output = wait_for_watch(watch);
        assert!(live_before_checkpoint);
        assert!(live_after_checkpoint);
        assert!(output.status.success());
        let result = stage_7d_result(&resumed.stdout);
        assert_eq!(result["status"], "escalated");
        assert_eq!(result["reason"], "issue read declined");
        assert!(resumed.status.success());
        assert_eq!(f.json(&["status", run], 0, None), result);
        assert_eq!(f.json(&["watch", run], 0, None)["status"], "escalated");
        let human = fs::read_to_string(&log).unwrap();
        assert!(human.contains("\nRun reached terminal state `escalated`.\n"));
    }

    const PROVIDER_WORKFLOW: &str = r#"afl 1
workflow unavailable {
  limits { max_wall: 65m, max_active_wall: 4m, max_cost_usd: 1 }
  agent worker {
    provider: env.fixture
    timeout: 1m
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["fixture prompt"], max_tokens: 100, on_overflow: fail }
  step response = agent.run(agent: worker, context: ctx)
  step allow = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1h, bind: [])
  outputs { value: response.blockers }
}
"#;

    struct RunningWorker(Child);

    impl Drop for RunningWorker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn worker_request(
        socket: &Path,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> std::os::unix::net::UnixStream {
        use std::os::unix::net::UnixStream;

        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(75)))
            .unwrap();
        let body = body.map(Value::to_string).unwrap_or_default();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        stream
    }

    fn worker_http(socket: &Path, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let mut stream = worker_request(socket, method, path, body);
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        (
            headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
            serde_json::from_str(body).unwrap(),
        )
    }

    fn spawn_installed_worker(
        f: &Fixture,
        work: &Path,
        socket: &Path,
        pin: Option<&str>,
    ) -> RunningWorker {
        let endpoint = format!("unix://{}", socket.display());
        let key = work.join("worker-signing-key");
        let mut args = vec![
            "worker",
            "--work-dir",
            work.to_str().unwrap(),
            "--signing-key",
            key.to_str().unwrap(),
            "--init-key",
            "--repository",
            "local/example",
            "--listen",
            &endpoint,
        ];
        if let Some(pin) = pin {
            args.extend(["--pin", pin]);
        }
        RunningWorker(f.spawn(&args, false, false))
    }

    fn start_installed_worker(
        f: &Fixture,
        work: &Path,
        socket: &Path,
        pin: Option<&str>,
    ) -> RunningWorker {
        let mut worker = spawn_installed_worker(f, work, socket, pin);
        let deadline = Instant::now() + Duration::from_secs(15);
        while std::os::unix::net::UnixStream::connect(socket).is_err() {
            if let Some(status) = worker.0.try_wait().unwrap() {
                let mut error = String::new();
                worker
                    .0
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut error)
                    .unwrap();
                panic!("worker exited with {status}: {error}");
            }
            assert!(Instant::now() < deadline, "worker socket never appeared");
            std::thread::sleep(Duration::from_millis(10));
        }
        worker
    }

    #[test]
    fn worker_cli_recovers_only_its_abandoned_listener() {
        use std::os::unix::{
            fs::{FileTypeExt, MetadataExt, symlink},
            net::UnixListener,
        };

        let f = Fixture::new();
        let other = Fixture::new();
        write_fixture_host(&f, "afl-https-inference", None);
        let work = f.dir.path().canonicalize().unwrap();
        let mut host: Value =
            toml::from_str(&fs::read_to_string(work.join("host.toml")).unwrap()).unwrap();
        host["execution"]["local_worker"] = json!({"work_dir": work});
        let host = toml::to_string(&host).unwrap();
        f.write("host.toml", &host);
        other.write("host.toml", &host);

        let socket = work.join(".af-listener-worker.sock");
        let record = crate::lang::worker::listener_record_name(socket.file_name().unwrap());
        // Bind through a short alias so the witness filename works even under a long work path.
        use std::os::fd::AsRawFd;
        let directory = fs::File::open(&work).unwrap();
        let unrelated_address = format!("/proc/self/fd/{}/{record}.socket", directory.as_raw_fd());
        let unrelated_listener = UnixListener::bind(&unrelated_address).unwrap();
        // Simulate interruption after ownership has been pinned, before publication.
        let (staging, staged) = crate::lang::worker::stage_socket(&work).unwrap();
        let staged_path = staging.path().join("socket");
        let inode = fs::symlink_metadata(&staged_path).unwrap().ino();
        let abandoned_witness = work.join(format!("{record}-{inode:x}.socket"));
        fs::hard_link(staged_path, &abandoned_witness).unwrap();
        staging.close().unwrap();
        drop(staged);
        assert!(!socket.exists());

        let mut worker = start_installed_worker(&f, &work, &socket, None);
        let connection = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        let bound = connection.peer_addr().unwrap();
        assert_eq!(bound.as_pathname().unwrap().file_name().unwrap(), "socket");
        drop(connection);
        assert!(abandoned_witness.exists());
        let connection = std::os::unix::net::UnixStream::connect(&unrelated_address).unwrap();
        drop(unrelated_listener.accept().unwrap());
        drop(connection);

        let status = || worker_http(&socket, "GET", "/v1/worker/status", None);
        let (200, identity) = status() else {
            panic!("worker did not report its identity");
        };
        let metadata = fs::symlink_metadata(&socket).unwrap();
        let key = work.join("worker-signing-key");
        let original_key = fs::read(&key).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        let refuse = |path: &Path, expected: &str| {
            let mut contender = spawn_installed_worker(&other, &work, path, None);
            let deadline = Instant::now() + Duration::from_secs(15);
            let code = loop {
                if let Some(status) = contender.0.try_wait().unwrap() {
                    break status.code();
                }
                assert!(
                    Instant::now() < deadline,
                    "contender did not refuse {path:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            let refusal = output_of(&mut contender.0);
            assert_eq!(code, Some(1), "{refusal}");
            assert!(refusal.contains(expected), "{refusal}");
        };
        refuse(&socket, "cannot acquire worker listener");
        assert_eq!(fs::symlink_metadata(&socket).unwrap().ino(), metadata.ino());
        let (code, still_serving) = status();
        assert_eq!(code, 200);
        assert_eq!(
            still_serving["worker_fingerprint"],
            identity["worker_fingerprint"]
        );

        let unrelated = work.join("unrelated");
        fs::write(&unrelated, "keep this file").unwrap();
        let symlink_path = work.join("link");
        symlink(&socket, &symlink_path).unwrap();
        let foreign = work.join("foreign");
        let foreign_listener = UnixListener::bind(&foreign).unwrap();
        let unowned = "existing path is not the owned worker socket";
        refuse(&unrelated, unowned);
        refuse(&symlink_path, unowned);
        refuse(&foreign, unowned);
        drop(foreign_listener);
        refuse(&foreign, unowned);

        worker.0.kill().unwrap();
        assert!(!worker.0.wait().unwrap().success());
        assert_eq!(fs::symlink_metadata(&socket).unwrap().ino(), metadata.ino());
        let _restarted = start_installed_worker(&other, &work, &socket, None);
        let (200, recovered) = status() else {
            panic!("restarted worker did not report its identity");
        };
        assert_eq!(
            recovered["worker_fingerprint"],
            identity["worker_fingerprint"]
        );
        assert_eq!(fs::read(key).unwrap(), original_key);
        assert_eq!(fs::symlink_metadata(&socket).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep this file");
        assert_eq!(fs::read_link(symlink_path).unwrap(), socket);
        assert!(
            fs::symlink_metadata(foreign)
                .unwrap()
                .file_type()
                .is_socket()
        );
    }

    #[test]
    fn local_placed_connector_fences_a_pre_hello_descendant_across_client_exit() {
        local_placement_fences_pre_hello(false, false);
    }

    #[test]
    fn local_placed_provider_fences_a_pre_hello_descendant_across_client_exit() {
        local_placement_fences_pre_hello(true, false);
    }

    #[test]
    fn local_placed_connector_recovers_after_pre_hello_timeout() {
        local_placement_fences_pre_hello(false, true);
    }

    #[test]
    fn local_placed_provider_recovers_after_pre_hello_timeout() {
        local_placement_fences_pre_hello(true, true);
    }

    fn local_placement_fences_pre_hello(provider: bool, timeout: bool) {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;

        let f = Fixture::new();
        let replacement = Fixture::new();
        let worker = tempfile::tempdir().unwrap();
        let work = worker.path().canonicalize().unwrap();
        write_fixture_host(&f, "afl-https-inference", None);
        let executable = work.join("pre-hello");
        assert!(
            Command::new("cc")
                .arg("-DFIXTURE_PRE_HELLO")
                .arg(f.dir.path().join("connector.c"))
                .arg("-o")
                .arg(&executable)
                .status()
                .unwrap()
                .success()
        );
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        host["execution"]["local_worker"] = json!({"work_dir": work});
        let fingerprint = afl_engine::pool::local_host_fingerprint("bench_pool").unwrap();
        let env = fs::read_to_string(f.dir.path().join("env.toml")).unwrap()
            + &format!(
                r#"
[pools.bench_pool]
os_targets = ["linux"]
worker_fingerprint = {fingerprint:?}
max_lanes = 1
max_shm_bytes = 0
placement_labels = []
dispatch_mode = "local"
"#
            );
        host["execution"]["providers"]["fixture"]["environment_digest"] =
            json!(digest(env.as_bytes()));
        let declaration = if provider {
            &mut host["execution"]["providers"]["fixture"]["harness"]
        } else {
            &mut host["execution"]["connectors"][READ]
        };
        declaration["executable"] = json!(executable);
        declaration["executable_digest"] = json!(digest(&fs::read(&executable).unwrap()));
        let source = if provider {
            PROVIDER_WORKFLOW.replace(
                "read_only: true",
                "read_only: true\n    placement: env.bench_pool",
            )
        } else {
            READ_WORKFLOW.replace("timeout: 1m", "timeout: 1m, placement: env.bench_pool")
        };
        let client = |fixture: &Fixture, times_out: bool| {
            fixture.write("env.toml", &env);
            // Each client authenticates against its own fixture trust root.
            let mut settings = host.clone();
            let trust: Value =
                toml::from_str(&fs::read_to_string(fixture.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            settings["anchor"] = trust["anchor"].clone();
            fixture.write("host.toml", &toml::to_string(&settings).unwrap());
            if provider {
                fixture.write("inputs.json", "{}");
            } else {
                fixture.write(
                    "policy.toml",
                    "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
                );
                fixture.write("inputs.json", r#"{"repo":"local/example"}"#);
            }
            let source = if times_out {
                source.replace("timeout: 1m", "timeout: 15s")
            } else {
                source.clone()
            };
            fixture.pin(&source, true)
        };
        let first_pin = client(&f, timeout);
        let replacement_pin = client(&replacement, false);
        // Exercise both pins even on hosts that cannot dispatch a confined worker.
        if !can_confine() {
            assert!(
                std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                "local placement test requires nested confinement"
            );
            eprintln!("local placement test requires nested confinement");
            return;
        }
        let listener = fixture_listener(&f);
        let start = |fixture: &Fixture, pin: &str| {
            let challenge = fixture.requester_challenge(pin);
            let proof = sign(
                &fixture.starter,
                challenge["canonical_preimage_jcs"]
                    .as_str()
                    .unwrap()
                    .as_bytes(),
            );
            RunningWorker(fixture.spawn(
                &Fixture::signed_args(pin, &challenge, &proof),
                false,
                false,
            ))
        };

        let marker = work.join("launch.active");
        let observe = |previous: Option<u64>| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Ok(bytes) = fs::read(&marker)
                    && let Ok(proof) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(init) = proof["pid"].as_u64()
                    && Some(init) != previous
                    && let Some(connector) = proc_children(init).into_iter().find(|pid| {
                        fs::read_to_string(format!("/proc/{pid}/comm"))
                            .is_ok_and(|comm| comm.trim_end() == "af-pre-hello")
                    })
                    && let Some(descendant) = proc_children(connector).first().copied()
                {
                    return (init, connector, descendant, bytes);
                }
                assert!(
                    Instant::now() < deadline,
                    "placed process never reached pre-hello"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        let mut first = start(&f, &first_pin);
        let (init, _, descendant, bytes) = observe(None);
        let evidence = f.dir.path().join("first-namespace.json");
        fs::write(&evidence, bytes).unwrap();
        assert!(!af_connector::worker_namespace_terminated(&evidence));
        assert!(Path::new(&format!("/proc/{descendant}")).exists());
        let mut blocked = start(&replacement, &replacement_pin);
        let refusal = output_of(&mut blocked.0);
        assert_eq!(blocked.0.wait().unwrap().code(), Some(1), "{refusal}");
        assert!(refusal.contains("is already held"), "{refusal}");
        assert!(Path::new(&format!("/proc/{descendant}")).exists());

        if timeout {
            assert_eq!(first.0.wait().unwrap().code(), Some(3));
            let failure = output_of(&mut first.0);
            assert!(
                failure.contains("TimedOut") || failure.contains("exit is unconfirmed"),
                "{failure}"
            );
        } else {
            first.0.kill().unwrap();
            assert!(!first.0.wait().unwrap().success());
        }
        // Recovery is checked from the independent state root. Depending on scheduling,
        // namespace teardown can finish before its first admission reaches the volume.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut next = loop {
            let mut next = start(&replacement, &replacement_pin);
            let probe = Instant::now() + Duration::from_secs(2);
            while Instant::now() < probe && next.0.try_wait().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
            if next.0.try_wait().unwrap().is_none() {
                break next;
            }
            let refusal = output_of(&mut next.0);
            assert!(refusal.contains("exit is unconfirmed"), "{refusal}");
            assert!(Instant::now() < deadline);
        };
        let (_, connector, _, _) = observe(Some(init));
        assert!(af_connector::worker_namespace_terminated(&evidence));
        assert!(!Path::new(&format!("/proc/{descendant}")).exists());
        kill(
            Pid::from_raw(i32::try_from(connector).unwrap()),
            Signal::SIGUSR1,
        )
        .unwrap();
        if provider {
            assert!(fixture_reply(listener, |_| Some("7".into())).is_some());
        }
        let status = next.0.wait().unwrap();
        let output = output_of(&mut next.0);
        assert!(
            status.success(),
            "replacement did not complete: {status}: {output}"
        );
        assert!(
            output.contains(if provider {
                "waiting"
            } else {
                "Read-only connector answered"
            }),
            "{output}"
        );
        assert!(!marker.exists());
    }

    fn output_of(child: &mut Child) -> String {
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        child.wait().unwrap();
        output
    }

    fn proc_children(pid: u64) -> Vec<u64> {
        fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
            .unwrap_or_default()
            .split_whitespace()
            .map(|id| id.parse().unwrap())
            .collect()
    }

    #[test]
    fn worker_cli_fences_the_actual_connector_namespace_after_crash() {
        use afl_engine::pool::{
            REMOTE_DISPATCH_REQUEST_SCHEMA, REMOTE_LEASE_RELEASE_SCHEMA,
            REMOTE_LEASE_REQUEST_SCHEMA,
        };
        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            eprintln!("installed connector namespace test requires nested confinement");
            return;
        }
        let f = Fixture::new();
        let replacement = Fixture::new();
        write_fixture_host(&f, "afl-https-inference", None);
        let work = f.dir.path().canonicalize().unwrap();
        let executable = work.join("worker");
        assert!(
            Command::new("cc")
                .arg("-DFIXTURE_POOL_FENCE")
                .arg(work.join("connector.c"))
                .arg("-o")
                .arg(&executable)
                .status()
                .unwrap()
                .success()
        );
        let mut host: Value =
            toml::from_str(&fs::read_to_string(work.join("host.toml")).unwrap()).unwrap();
        let connector = &mut host["execution"]["connectors"][READ];
        connector["executable_digest"] = json!(digest(&fs::read(executable).unwrap()));
        let ceiling = json!({"tokens":12,"cost_microusd":17});
        connector["ceiling"] = ceiling.clone();
        let connector: execution::ConnectorConfiguration =
            serde_json::from_value(connector.clone()).unwrap();
        let adapter_digest = digest(&serde_json::to_vec(&connector).unwrap());
        host["execution"]["local_worker"] = json!({"work_dir": work});
        let host = toml::to_string(&host).unwrap();
        f.write("host.toml", &host);
        replacement.write("host.toml", &host);
        let first_socket = work.join("first");
        let second_socket = work.join("second");
        let mut first = start_installed_worker(&f, &work, &first_socket, None);
        let _second = start_installed_worker(&replacement, &work, &second_socket, None);
        let (status, identity) = worker_http(&first_socket, "GET", "/v1/worker/status", None);
        assert_eq!(status, 200);
        let lease = json!({
            "schema": REMOTE_LEASE_REQUEST_SCHEMA,
            "pool_id": "fixture",
            "worker_fingerprint": identity["worker_fingerprint"],
            "required_lanes": 1, "required_shm_bytes": 0,
            "min_free_disk_bytes": 0, "ttl_ms": 60000
        });
        let (status, grant) = worker_http(&first_socket, "POST", "/v1/worker/lease", Some(&lease));
        assert_eq!(status, 200);
        let mut request = json!({
            "schema": REMOTE_DISPATCH_REQUEST_SCHEMA,
            "pool_id": "fixture",
            "worker_fingerprint": identity["worker_fingerprint"],
            "lease_id": grant["lease_id"],
            "adapter_digest": adapter_digest,
            "run_id":"fixture-run", "frame":"fk1:connector", "idempotency_key":"crash-fence",
            "operation": READ, "arguments": {"repo":"local/example", "issue_number":1},
            "read_only":true, "timeout_ms": 60000, "ceiling":ceiling
        });
        let mut dispatch =
            worker_request(&first_socket, "POST", "/v1/worker/dispatch", Some(&request));

        let deadline = Instant::now() + Duration::from_secs(15);
        let marker = work.join("launch.active");
        let namespace_init = || {
            fs::read(&marker)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|proof| proof["pid"].as_u64())
        };
        let connector_named = |init, name| {
            proc_children(init).into_iter().find(|pid| {
                fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|comm| comm.trim_end() == name)
            })
        };
        let (init, child) = loop {
            if let Some(init) = namespace_init()
                && let Some(connector) = connector_named(init, "af-fixture-done")
                && let Some(child) = proc_children(connector).first().copied()
            {
                break (init, child);
            }
            assert!(
                Instant::now() < deadline,
                "worker did not start the connector child"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        // The fixture authority observes the connector's completed operation and journals
        // the outcome outside the worker volume before the worker is terminated.
        let origin = tempfile::tempdir().unwrap();
        let journal = origin.path().join("connector-completion.json");
        let durable_request: afl_engine::pool::RemoteDispatchRequest =
            serde_json::from_value(request.clone()).unwrap();
        let receipt = json!({
            "identity": durable_request.invocation_identity().unwrap(),
            "result":{"author":"principal:approver","editors":["principal:approver"],
                "title":"original completion","requirements_ref":"fixture"},
            "usage":{"tokens":12,"cost_microusd":17}
        });
        let mut file = fs::File::create(&journal).unwrap();
        serde_json::to_writer(&mut file, &receipt).unwrap();
        file.sync_all().unwrap();
        assert!(
            fs::read_to_string(format!("/proc/{init}/status"))
                .unwrap()
                .lines()
                .any(|line| line.starts_with("NSpid:")
                    && line.split_whitespace().last() == Some("1"))
        );
        assert_eq!(
            worker_http(&second_socket, "POST", "/v1/worker/lease", Some(&lease)).0,
            409
        );
        assert!(matches!(
            afl_engine::pool::LaunchLock::try_acquire(&work, "local"),
            Err(afl_engine::pool::PoolError::LaunchLockBusy { .. })
        ));
        first.0.kill().unwrap();
        assert!(!first.0.wait().unwrap().success());
        let mut late_response = Vec::new();
        dispatch.read_to_end(&mut late_response).unwrap();
        assert!(late_response.is_empty());

        let _restarted = start_installed_worker(&replacement, &work, &first_socket, None);
        let (status, recovered) = worker_http(&first_socket, "GET", "/v1/worker/status", None);
        assert_eq!(status, 200);
        assert_eq!(
            recovered["worker_fingerprint"],
            identity["worker_fingerprint"]
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let grant = loop {
            let (status, grant) =
                worker_http(&second_socket, "POST", "/v1/worker/lease", Some(&lease));
            if status == 200 {
                break grant;
            }
            assert_eq!(status, 409);
            assert!(
                Instant::now() < deadline,
                "production recovery did not release the fence"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!marker.exists());
        assert!(!Path::new(&format!("/proc/{child}")).exists());
        request["lease_id"] = grant["lease_id"].clone();
        request["idempotency_key"] = json!("replacement");
        let (status, result) = worker_http(
            &second_socket,
            "POST",
            "/v1/worker/dispatch",
            Some(&request),
        );
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["result"]["title"], "replacement");
        use nix::sys::signal::{Signal, kill};
        const LOOKUP: &str = "/v1/worker/reconcile/crash-fence";
        for (signal, expected) in [
            (Signal::SIGHUP, 202),
            (Signal::SIGUSR2, 202),
            (Signal::SIGUSR1, 200),
        ] {
            let socket = first_socket.clone();
            let lookup = std::thread::spawn(move || worker_http(&socket, "GET", LOOKUP, None));
            let deadline = Instant::now() + Duration::from_secs(15);
            let connector = loop {
                if let Some(init) = namespace_init()
                    && let Some(connector) = connector_named(init, "af-fixture-get")
                {
                    break connector;
                }
                assert!(
                    Instant::now() < deadline,
                    "pinned connector lookup never started"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            let original: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            assert_eq!(original["identity"]["idempotency_key"], "crash-fence");
            kill(
                nix::unistd::Pid::from_raw(i32::try_from(connector).unwrap()),
                signal,
            )
            .unwrap();
            let (status, settled) = lookup.join().unwrap();
            assert_eq!(status, expected, "{settled}");
            if status == 200 {
                assert_eq!(settled["result"], original["result"]);
                assert_eq!(settled["usage"], original["usage"]);
                assert_eq!(
                    worker_http(&first_socket, "GET", LOOKUP, None),
                    (200, settled)
                );
                assert!(!marker.exists());
            }
        }

        let (status, grant) = worker_http(&second_socket, "POST", "/v1/worker/lease", Some(&lease));
        assert_eq!(status, 200, "{grant}");
        request["lease_id"] = grant["lease_id"].clone();
        request["idempotency_key"] = json!("cancel-fence");
        let socket = second_socket.clone();
        let dispatch = std::thread::spawn(move || {
            worker_http(&socket, "POST", "/v1/worker/dispatch", Some(&request))
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(init) = namespace_init()
                && connector_named(init, "af-fixture-done").is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline, "cancelled fixture never spawned");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Simulate lost termination evidence after observing the confined connector.
        fs::write(&marker, []).unwrap();
        let (status, release) = worker_http(
            &second_socket,
            "POST",
            "/v1/worker/lease/release",
            Some(&json!({"schema": REMOTE_LEASE_RELEASE_SCHEMA, "lease_id": grant["lease_id"]})),
        );
        assert_eq!(status, 202, "{release}");
        let (status, result) = dispatch.join().unwrap();
        assert_eq!(status, 500, "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("exit is unconfirmed")
        );
        assert_eq!(fs::read(&marker).unwrap(), b"");
        let (status, refusal) =
            worker_http(&first_socket, "POST", "/v1/worker/lease", Some(&lease));
        assert_eq!(status, 409, "{refusal}");
        assert!(
            refusal["error"]
                .as_str()
                .unwrap()
                .contains("exit is unconfirmed")
        );
    }

    #[test]
    fn worker_cli_recovers_the_original_provider_completion_once() {
        use afl_engine::pool::{
            REMOTE_DISPATCH_REQUEST_SCHEMA, REMOTE_LEASE_RELEASE_SCHEMA,
            REMOTE_LEASE_REQUEST_SCHEMA,
        };
        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            eprintln!("installed provider recovery test requires nested confinement");
            return;
        }

        let f = Fixture::new();
        let replacement = Fixture::new();
        let origin = tempfile::tempdir().unwrap();
        let work = f.dir.path().canonicalize().unwrap();
        let listener = configure(&f, "codex-personal");
        let mut host: Value =
            toml::from_str(&fs::read_to_string(work.join("host.toml")).unwrap()).unwrap();
        host["execution"]["local_worker"] = json!({"work_dir": work});
        let host_text = toml::to_string(&host).unwrap();
        f.write("host.toml", &host_text);
        replacement.write("host.toml", &host_text);
        let config: provider::Configuration =
            serde_json::from_value(host["execution"]["providers"]["fixture"].clone()).unwrap();
        let adapter_digest = digest(&serde_json::to_vec(&config).unwrap());
        let pin = f.pin(&model_workflow(PROVIDER_WORKFLOW), true);
        let replacement_state = replacement.dir.path().join("state/afl");
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&replacement_state)
            .unwrap();
        for object in fs::read_dir(work.join("state/afl")).unwrap() {
            let object = object.unwrap();
            fs::copy(object.path(), replacement_state.join(object.file_name())).unwrap();
        }
        let first_socket = work.join("first");
        let second_socket = work.join("second");
        let mut first = start_installed_worker(&f, &work, &first_socket, Some(&pin));
        let _second = start_installed_worker(&replacement, &work, &second_socket, Some(&pin));
        let (_, identity) = worker_http(&first_socket, "GET", "/v1/worker/status", None);
        let lease = json!({
            "schema": REMOTE_LEASE_REQUEST_SCHEMA, "pool_id":"fixture",
            "worker_fingerprint": identity["worker_fingerprint"], "required_lanes":1,
            "required_shm_bytes":0, "min_free_disk_bytes":0, "ttl_ms":60000
        });
        let (status, grant) = worker_http(&first_socket, "POST", "/v1/worker/lease", Some(&lease));
        assert_eq!(status, 200);
        let request = json!({
            "schema": REMOTE_DISPATCH_REQUEST_SCHEMA,
            "pool_id":"fixture", "worker_fingerprint":identity["worker_fingerprint"],
            "lease_id":grant["lease_id"], "adapter_digest":adapter_digest, "run_id":"fixture-run",
            "frame":"fk1:response", "idempotency_key":"provider-recovery", "operation":PROVIDER,
            "provider":"fixture", "read_only":true, "timeout_ms":30000,
            "ceiling":{"cost_microusd":250000,"tokens":MODEL_ATTEMPT_TOKENS},
            "arguments":{"provider":"fixture","model":"fixture-model","effort":"low",
                "max_output_tokens":20,"context":{"include":["fixture prompt"],"mounts":{},"max_tokens":MODEL_CONTEXT_TOKENS}}
        });
        let mut dispatch =
            worker_request(&first_socket, "POST", "/v1/worker/dispatch", Some(&request));
        let journal = origin.path().join("completion.json");
        let marker = work.join("launch.active");
        let saved_proof = origin.path().join("namespace.json");
        let sent = fixture_receive(&listener, |_socket, request| {
            assert_eq!(request["method"], "POST");
            assert_eq!(request["identity"]["idempotency_key"], "provider-recovery");
            let receipt = json!({
                "schema":"afl/inference-completed@1", "identity":request["identity"],
                "response":codex_completion()
            });
            let mut file = fs::File::create(&journal).unwrap();
            serde_json::to_writer(&mut file, &receipt).unwrap();
            file.sync_all().unwrap();
            fs::copy(&marker, &saved_proof).unwrap();
            let proof: Value = serde_json::from_slice(&fs::read(&saved_proof).unwrap()).unwrap();
            assert_eq!(proof["schema"], "afl/connector-namespace@1");
            assert!(proof["pid"].as_u64().is_some_and(|pid| pid > 1));
            assert!(!af_connector::worker_namespace_terminated(&marker));
            assert_eq!(
                worker_http(&second_socket, "POST", "/v1/worker/lease", Some(&lease)).0,
                409
            );
            // Terminate only the fixture worker while the origin is still withholding its reply.
            first.0.kill().unwrap();
            assert!(!first.0.wait().unwrap().success());
        })
        .expect("provider never reached the origin");
        let mut response = Vec::new();
        dispatch.read_to_end(&mut response).unwrap();
        assert!(response.is_empty());

        assert!(first_socket.exists());
        let _restarted = start_installed_worker(&replacement, &work, &first_socket, Some(&pin));
        let (status, recovered) = worker_http(&first_socket, "GET", "/v1/worker/status", None);
        assert_eq!(status, 200);
        assert_eq!(
            recovered["worker_fingerprint"],
            identity["worker_fingerprint"]
        );
        let record = work
            .join("idempotency")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let pending = fs::read(&record).unwrap();
        assert!(serde_json::from_slice::<Value>(&pending).unwrap()["response"].is_null());
        let deadline = Instant::now() + Duration::from_secs(15);
        let grant = loop {
            let (status, grant) =
                worker_http(&first_socket, "POST", "/v1/worker/lease", Some(&lease));
            if status == 200 {
                assert!(af_connector::worker_namespace_terminated(&saved_proof));
                break grant;
            }
            assert_eq!(status, 409, "{grant}");
            assert!(
                Instant::now() < deadline,
                "provider namespace did not terminate"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!marker.exists());
        assert_eq!(
            worker_http(
                &first_socket,
                "POST",
                "/v1/worker/lease/release",
                Some(
                    &json!({"schema": REMOTE_LEASE_RELEASE_SCHEMA, "lease_id": grant["lease_id"]})
                ),
            )
            .0,
            200
        );
        const LOOKUP: &str = "/v1/worker/reconcile/provider-recovery";
        let receipt: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        let mut mismatch = receipt.clone();
        mismatch["identity"]["idempotency_key"] = json!("other-invocation");
        for (reply, expected) in [
            (None, 202),
            (Some(json!({"status":"unknown"})), 202),
            (Some(mismatch), 202),
            (Some(receipt), 200),
        ] {
            let socket = first_socket.clone();
            let lookup = std::thread::spawn(move || worker_http(&socket, "GET", LOOKUP, None));
            fixture_receive(&listener, |socket, request| {
                assert_eq!(
                    request,
                    &json!({"method":"GET", "identity":sent["identity"]})
                );
                if let Some(reply) = reply {
                    socket.write_all(reply.to_string().as_bytes()).unwrap();
                }
            })
            .expect("worker never looked up the original invocation");
            let (status, outcome) = lookup.join().unwrap();
            assert_eq!(status, expected, "{outcome}");
            if status == 202 {
                assert_eq!(fs::read(&record).unwrap(), pending);
            } else {
                assert_eq!(
                    outcome["result"],
                    json!({"blockers":7,"summary":"Codex fixture"})
                );
                assert_eq!(outcome["usage"], json!({"cost_microusd":148,"tokens":52}));
                assert_eq!(outcome["idempotency_key"], "provider-recovery");
                assert_eq!(outcome["adapter_digest"], adapter_digest);
                let stored = fs::read(&record).unwrap();
                assert_eq!(
                    worker_http(&first_socket, "GET", LOOKUP, None),
                    (200, outcome)
                );
                assert_eq!(fs::read(&record).unwrap(), stored);
                assert!(!marker.exists());
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
            }
        }
    }

    #[test]
    fn worker_cli_dispatches_a_placed_provider_through_the_host_registry() {
        let f = Fixture::new();
        let provider_socket = configure(&f, "afl-https-inference");
        let work = f.dir.path().canonicalize().unwrap();
        let socket = work.join("w");
        let endpoint = format!("unix://{}", socket.display());
        let key = work.join("worker-signing-key");
        let work_arg = work.to_str().unwrap();
        let key_arg = key.to_str().unwrap();
        let identity = f.json(
            &[
                "worker",
                "--work-dir",
                work_arg,
                "--signing-key",
                key_arg,
                "--init-key",
                "--print-identity",
            ],
            0,
            None,
        );
        let mut environment = fs::read_to_string(work.join("env.toml")).unwrap();
        use std::fmt::Write as _;
        write!(
            environment,
            r#"
[pools.bench_pool]
os_targets = ["linux"]
worker_fingerprint = {}
max_lanes = 2
max_shm_bytes = 0
placement_labels = []
endpoint = {endpoint:?}
worker_verifying_key = {}
"#,
            identity["worker_fingerprint"], identity["verifying_key"],
        )
        .unwrap();
        f.write("env.toml", &environment);
        let mut host: toml::Value =
            toml::from_str(&fs::read_to_string(work.join("host.toml")).unwrap()).unwrap();
        host["execution"]["providers"]["fixture"]["environment_digest"] =
            toml::Value::String(digest(environment.as_bytes()));
        host["execution"].as_table_mut().unwrap().insert(
            "local_worker".into(),
            toml::Value::try_from(json!({"work_dir": work})).unwrap(),
        );
        f.write("host.toml", &toml::to_string(&host).unwrap());
        f.write("inputs.json", "{}");
        let source = PROVIDER_WORKFLOW.replace(
            "read_only: true",
            "read_only: true\n    placement: env.bench_pool",
        );
        let pin = f.pin(&source, true);
        let mut worker = RunningWorker(f.spawn(
            &[
                "worker",
                "--work-dir",
                work_arg,
                "--signing-key",
                key_arg,
                "--repository",
                "local/example",
                "--listen",
                &endpoint,
                "--pin",
                &pin,
            ],
            false,
            false,
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket.exists() {
            if let Some(status) = worker.0.try_wait().unwrap() {
                let mut error = String::new();
                worker
                    .0
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut error)
                    .unwrap();
                panic!("worker exited with {status}: {error}");
            }
            assert!(Instant::now() < deadline, "worker socket never appeared");
            std::thread::sleep(Duration::from_millis(10));
        }

        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);
        let (status, expected_completion) = if can_confine() {
            let service =
                std::thread::spawn(move || fixture_reply(provider_socket, |_| Some("7".into())));
            let status = f.json(&start, 0, None);
            assert!(service.join().unwrap().is_some());
            (status, true)
        } else {
            assert!(
                std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                "required nested confinement is unavailable"
            );
            let failed = f.json(&start, 3, None);
            assert!(
                failed["error"]
                    .as_str()
                    .unwrap()
                    .contains("no confirmed outcome")
            );
            assert!(
                matches!(provider_socket.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
            (failed, false)
        };

        let records: Vec<_> = fs::read_dir(work.join("idempotency"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(records.len(), 1, "{status}");
        let record: Value = serde_json::from_slice(&fs::read(&records[0]).unwrap()).unwrap();
        assert_eq!(record["request"]["run_id"], run);
        assert_eq!(record["request"]["provider"], "fixture");
        assert_eq!(record["response"].is_object(), expected_completion);
    }

    fn descriptor(
        f: &Fixture,
        operation: &str,
        effect_class: &str,
        args_schema: &Value,
        result_schema: Value,
        ceiling: Value,
    ) -> Value {
        let executable = f.dir.path().join("worker");
        let schema_id = af_connector::schema_digest(&json!({})).unwrap();
        json!({
            "executable": executable.canonicalize().unwrap(),
            "executable_digest": digest(&fs::read(executable).unwrap()),
            "authority_instance_id": "local-fixture",
            "repositories": ["local/example"],
            "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id).unwrap(),
            "operation": {
                "name": operation,
                "args_schema_digest": af_connector::schema_digest(args_schema).unwrap(),
                "args_schema": args_schema,
                "effect_class": effect_class,
                "max_result_bytes": 512,
            },
            "result_schema": result_schema,
            "ceiling": ceiling,
        })
    }

    const MODEL_CONTEXT_TOKENS: u64 = 1024;
    const MODEL_ATTEMPT_TOKENS: u64 = MODEL_CONTEXT_TOKENS + 20;

    fn model_workflow(source: &str) -> String {
        source.replace(
            "max_tokens: 100",
            &format!("max_tokens: {MODEL_CONTEXT_TOKENS}"),
        )
    }

    fn configure(f: &Fixture, backend: &str) -> UnixListener {
        write_fixture_host(f, backend, None);
        fixture_listener(f)
    }

    fn fixture_listener(f: &Fixture) -> UnixListener {
        let service = UnixListener::bind(f.dir.path().join("provider.sock")).unwrap();
        service.set_nonblocking(true).unwrap();
        service
    }

    fn built_af() -> PathBuf {
        std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("af")
    }

    fn write_fixture_host(f: &Fixture, backend: &str, requirements: Option<&str>) {
        let source = f.dir.path().join("connector.c");
        let fixture = include_str!("../../../tests/fixtures/afl-connector.c");
        let body = match requirements {
            Some(reference) => fixture.replace(
                "artifact:sha256:9f4673dd2a46453eaa1b52b53c2ac2b52c9e6b654488a99f2af33b124d1367d4@text/markdown:4200",
                reference,
            ),
            None => fixture.into(),
        };
        fs::write(&source, body).unwrap();
        assert!(
            Command::new("cc")
                .arg(&source)
                .arg("-o")
                .arg(f.dir.path().join("worker"))
                .status()
                .unwrap()
                .success()
        );
        let secret = f.dir.path().join("signer.key");
        let keys = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        fs::write(&secret, keys.sk.to_box(None).unwrap().into_string()).unwrap();
        let public = keys.pk.to_box().unwrap().into_string();
        let bearer = f.dir.path().join("bearer");
        fs::write(&bearer, "fixture-bearer").unwrap();
        for file in [&secret, &bearer] {
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let env = r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 100500
[providers.fixture]
backend = "FIXTURE_BACKEND"
endpoint = "https://fixture.invalid/inference"
model = "fixture-model"
reasoning_effort = "low"
max_attempt_cost_usd = 0.25
budget_enforcement = "hard"
credential_ref = "fixture://afl"
"#;
        let codex = backend == "codex-personal";
        let pi = backend == "pi-personal";
        let model = if pi {
            af_runner_pi::kimi::MODEL
        } else {
            "fixture-model"
        };
        let alias = if pi { "pi_kimi" } else { "fixture" };
        let token_ceiling = if codex || pi {
            MODEL_ATTEMPT_TOKENS
        } else {
            120
        };
        let mut env = env.replace("FIXTURE_BACKEND", backend);
        if codex || pi {
            env = env
                .replace("inference", "v1")
                .replace("hard", "soft_per_attempt")
                .replace("fixture-model", model)
                .replace("[providers.fixture]", &format!("[providers.{alias}]"));
        }
        f.write("env.toml", &env);
        let socket = f.dir.path().join("provider.sock");
        let mut configuration = json!({
            "execution": {
                "clock": {"max_slew_ppm": 100500, "utc_error_ms": 20},
                "run_ceiling": {"cost_microusd": 250000, "tokens": token_ceiling},
                "connectors": {
                    READ: descriptor(f, READ, "read_only", &json!({
                        "type":"object", "additionalProperties":false,
                        "required":["repo","issue_number"],
                        "properties":{"repo":{"const":"local/example"},"issue_number":{"const":1}}
                    }), json!({
                        "type":"object", "additionalProperties":false,
                        "required":["author","editors","title","requirements_ref"],
                        "properties":{
                            "author":{"const":APPROVER}, "editors":{"const":[APPROVER]},
                            "title":{"type":"string"}, "requirements_ref":{"type":"string"}
                        }
                    }), json!({"cost_microusd":0, "tokens":0})),
                    LOCAL: descriptor(f, LOCAL, "pure", &json!({
                        "type": "object", "additionalProperties": false,
                        "required": ["recipient", "message"],
                        "properties": {
                            "recipient": {"const": [APPROVER]}, "message": {"const": "fixture"}
                        }
                    }), json!({"type":"object", "additionalProperties":false}),
                    json!({"cost_microusd":0, "tokens":0})),
                },
                "providers": {
                    (alias): {
                        "harness": descriptor(f, PROVIDER, "inference",
                            &json!({
                                "type":"object", "additionalProperties":false,
                                "required":["provider","context","model"],
                                "properties": {
                                    "provider":{"const":alias}, "context":{"type":"object"},
                                    "model":{"const":model}
                                }
                            }),
                            json!({
                                "type":"object", "additionalProperties":false,
                                "required":["blockers","summary"],
                                "properties":{"blockers":{"type":"integer"},"summary":{"type":"string"}}
                            }),
                            json!({"cost_microusd":250000, "tokens":token_ceiling})),
                        "environment_digest": digest(env.as_bytes()),
                        "endpoint": {"hostname":"fixture.invalid","address":"127.0.0.1","port":443,"path":"/inference"},
                        "credential_ref":"fixture://afl",
                        "bearer_file": bearer.canonicalize().unwrap(),
                        "minisign_secret_key": secret.canonicalize().unwrap(),
                        "minisign_public_key": public,
                        "max_request_bytes":512, "max_response_bytes":128, "max_output_tokens":12,
                        "hard_cost_cap_microusd":250000,
                        "fixture_socket":socket,
                    }
                }
            }
        });
        if codex || pi {
            let af = f.dir.path().join("af");
            fs::copy(built_af(), &af).unwrap();
            fs::set_permissions(&af, fs::Permissions::from_mode(0o755)).unwrap();
            let entry = &mut configuration["execution"]["providers"][alias];
            let harness = &mut entry["harness"];
            harness["executable"] = json!(af.canonicalize().unwrap());
            harness["executable_digest"] = json!(digest(&fs::read(&af).unwrap()));
            harness["protocol"] = json!(if pi {
                provider::pi_protocol().unwrap()
            } else {
                provider::codex_protocol().unwrap()
            });
            let args = &mut harness["operation"]["args_schema"];
            args["required"]
                .as_array_mut()
                .unwrap()
                .extend([json!("effort"), json!("max_output_tokens")]);
            args["properties"]["effort"] = json!({"const":"low"});
            args["properties"]["max_output_tokens"] = json!({"const":20});
            harness["operation"]["args_schema_digest"] =
                json!(af_connector::schema_digest(args).unwrap());
            let route = json!({
                "backend": if pi { af_runner_pi::kimi::BACKEND } else { backend },
                "model": model, "effort": "low",
                "pricing": {"input": 2_000_000, "cached_input": 1_000_000, "output": 5_000_000}
            });
            if pi {
                let artifacts = f.dir.path().join("artifacts");
                fs::create_dir(&artifacts).unwrap();
                harness["operation"]["args_schema"]["properties"]["role"] =
                    json!({"type":"string"});
                harness["operation"]["args_schema"]["properties"]["input"] =
                    json!({"type":"object"});
                harness["operation"]["args_schema_digest"] = json!(
                    af_connector::schema_digest(&harness["operation"]["args_schema"]).unwrap()
                );
                entry["pi"] = json!({
                    "binding": route,
                    "artifact_directory": artifacts.canonicalize().unwrap(),
                });
            } else {
                entry["codex"] = route;
            }
            entry["endpoint"]["path"] = json!(if pi {
                "/v1/chat/completions"
            } else {
                "/v1/responses"
            });
            entry["max_request_bytes"] = json!(4096);
            entry["max_response_bytes"] = json!(4096);
            entry["max_output_tokens"] = json!(20);
            entry
                .as_object_mut()
                .unwrap()
                .remove("hard_cost_cap_microusd");
        }
        let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
        f.write(
            "host.toml",
            &(host + "\n" + &toml::to_string(&configuration).unwrap()),
        );
    }

    #[test]
    fn installed_harness_refuses_group_writable_executable() {
        let f = Fixture::new();
        let directory = fs::symlink_metadata(f.dir.path()).unwrap();
        assert!(directory.is_dir());
        assert_eq!(directory.uid(), nix::unistd::geteuid().as_raw());
        assert_eq!(directory.mode() & 0o077, 0);
        write_fixture_host(&f, "codex-personal", None);
        let host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        let harness: execution::ConnectorConfiguration =
            serde_json::from_value(host["execution"]["providers"]["fixture"]["harness"].clone())
                .unwrap();
        let installed = f.dir.path().join("af");
        let metadata = fs::symlink_metadata(&installed).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o755);
        assert_eq!(
            harness.executable_digest,
            digest(&fs::read(built_af()).unwrap())
        );
        assert!(harness.connector().is_ok());

        fs::set_permissions(&installed, fs::Permissions::from_mode(0o775)).unwrap();
        let Err(error) = harness.connector() else {
            panic!("AFL accepted a group-writable harness");
        };
        assert!(
            error
                .message
                .contains("AFL connector requires a host-controlled executable"),
            "unexpected error: {}",
            error.message
        );
        assert!(
            error.message.contains("0775"),
            "expected mode in error: {}",
            error.message
        );
    }

    fn fixture_reply(
        listener: UnixListener,
        reply: impl FnOnce(&mut std::os::unix::net::UnixStream) -> Option<String>,
    ) -> Option<Value> {
        fixture_receive(&listener, |socket, _| {
            if let Some(reply) = reply(socket) {
                socket.write_all(reply.as_bytes()).unwrap();
            }
            assert!(matches!(listener.accept(), Err(error)
                if error.kind() == io::ErrorKind::WouldBlock));
        })
    }

    fn fixture_exchange(
        listener: &UnixListener,
        reply: impl FnOnce(&Value) -> String,
    ) -> Option<Value> {
        fixture_receive(listener, |socket, request| {
            socket.write_all(reply(request).as_bytes()).unwrap();
        })
    }

    fn fixture_receive(
        listener: &UnixListener,
        reply: impl FnOnce(&mut std::os::unix::net::UnixStream, &Value),
    ) -> Option<Value> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let mut request = Vec::new();
                    (&socket).take(4097).read_to_end(&mut request).unwrap();
                    let request = serde_json::from_slice(&request).unwrap();
                    reply(&mut socket, &request);
                    return Some(request);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= until {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("provider fixture: {error}"),
            }
        }
    }

    #[test]
    fn frozen_pr_sol_uses_the_same_diff_bytes_as_pi() {
        let source =
            include_str!("../../../../../docs/design/afl-v1/scenarios/review-pipeline.afl");
        let template = &source[source.find("agent template reviewer").unwrap()
            ..source
                .find("workflow diverse_code_review_and_merge")
                .unwrap()];
        let context = &source
            [source.find("  context review_ctx").unwrap()..source.find("  step panel").unwrap()];
        let context = context
            .replace("snap.title", "in.title")
            .replace("snap.changed_files_summary", "in.summary")
            .replace("snap.diff_ref", "in.diff");
        let confined = can_confine();
        let mut observed = Vec::new();
        for (backend, alias, next, model, effort, focus, role) in [
            (
                "pi-personal",
                "ergo",
                "  // VerifiedOp",
                af_runner_pi::kimi::MODEL,
                "low",
                "ergonomics",
                "Developer ergonomics and edge-case reviewer",
            ),
            (
                "codex-personal",
                "sol",
                "  agent astra",
                "gpt-6.2-sol",
                "high",
                "durability",
                "Concurrency and durability reviewer",
            ),
        ] {
            let f = Fixture::new();
            write_fixture_host(&f, backend, None);
            let listener = confined.then(|| fixture_listener(&f));
            let repo = local_git_cases::Repository::new(&f);
            let diff = repo.inputs()["first"].clone();
            let reference = afl_ir::value::ArtifactRef::parse(diff.as_str().unwrap()).unwrap();
            let patch =
                fs::read(f.dir.path().join("patches").join(&reference.digest[7..])).unwrap();
            let env =
                include_str!("../../../../../docs/design/afl-v1/scenarios/afl.env.example.toml")
                    .replace("https://api.openai.com/v1", "https://fixture.invalid/v1")
                    .replace("https://api.moonshot.ai/v1", "https://fixture.invalid/v1");
            f.write("env.toml", &env);
            let provider = if alias == "sol" {
                "codex_sol"
            } else {
                "pi_kimi"
            };
            let mut host: Value =
                toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            let execution = &mut host["execution"];
            execution["run_ceiling"] = json!({"cost_microusd": 2_500_000, "tokens": 65_000});
            let mut route = execution["providers"]
                .as_object_mut()
                .unwrap()
                .remove(if alias == "sol" { "fixture" } else { "pi_kimi" })
                .unwrap();
            bind_frozen_route(
                &mut route,
                provider,
                model,
                effort,
                &env,
                if alias == "sol" { 2_500_000 } else { 1_000_000 },
            );
            if alias == "ergo" {
                route["pi"]["artifact_directory"] = json!(f.dir.path().join("patches"));
            }
            execution["providers"][provider] = route;
            f.write("host.toml", &toml::to_string(&host).unwrap());
            f.write(
                "inputs.json",
                &json!({
                    "title":"Historical PR", "summary":"answer changed", "diff":diff
                })
                .to_string(),
            );

            let agent = &source[source.find(&format!("  agent {alias} from")).unwrap()
                ..source.find(next).unwrap()];
            let workflow = format!(
                r#"afl 1
{template}
workflow unavailable {{
  inputs {{ title: Text, summary: Text, diff: ArtifactRef }}
  limits {{ max_wall: 16m, max_active_wall: 15m, max_cost_usd: 3 }}
{agent}
{context}
  step report = agent.run(agent: {alias}, context: review_ctx, input: {{ focus: "{focus}" }})
  outputs {{ report: report }}
}}
"#,
            );
            let pin = f.pin(&workflow, true);
            if alias == "sol" {
                // A file at the expected name grants no access without operator registration.
                assert_mount_refused(&f, &pin);
                host["execution"]["providers"][provider]["codex_artifact_directory"] =
                    json!(f.dir.path().join("patches"));
                f.write("host.toml", &toml::to_string(&host).unwrap());
                let path = f.dir.path().join("patches").join(&reference.digest[7..]);
                fs::remove_file(&path).unwrap();
                assert_mount_refused(&f, &pin);
                let mut changed = patch.clone();
                changed[0] ^= 1;
                fs::write(&path, changed).unwrap();
                assert_mount_refused(&f, &pin);
                fs::write(path, &patch).unwrap();
            }
            let Some(listener) = listener else {
                assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
                eprintln!("AFL_FROZEN_PR positive_turn=unavailable reason=confinement");
                continue;
            };
            let socket = listener.try_clone().unwrap();
            let reply = json!({"blockers":0,"summary":"Historical diff verified"});
            let request = std::thread::spawn(move || {
                fixture_exchange(&socket, |_| {
                    if alias == "sol" {
                        codex_completion_with(model, reply)
                    } else {
                        pi_completion_with(&reply)
                    }
                })
                .unwrap()
            });
            let (run, status) = local_git_cases::signed_start(&f, &pin, 0);
            let request = request.join().unwrap();
            assert_eq!(request["model"], model);
            if alias == "sol" {
                assert_eq!(request["reasoning"]["effort"], effort);
                assert_eq!(request["tools"], json!([]));
            }
            let messages = request[if alias == "sol" { "input" } else { "messages" }]
                .as_array()
                .unwrap();
            let messages = if alias == "sol" {
                messages.as_slice()
            } else {
                &messages[1..]
            };
            let mount = messages[4]["content"]
                .as_str()
                .unwrap()
                .strip_prefix("Context artifact diff_patch:\n")
                .unwrap();
            assert_eq!(mount.as_bytes(), patch);
            assert_eq!(messages[0]["content"], format!("Reviewer role: {role}"));
            assert_eq!(
                messages[1]["content"],
                format!("Review input: {{\"focus\":\"{focus}\"}}")
            );
            assert_eq!(messages[2]["content"], "Historical PR");
            assert_eq!(messages[3]["content"], "answer changed");
            assert_eq!(messages.len(), 5);
            observed.push(mount.as_bytes().to_vec());
            let status = status.unwrap();
            assert_eq!(status["outputs"]["report"]["blockers"], 0);
            assert_eq!(f.json(&["status", &run], 0, None), status);
            assert_eq!(f.json(&["resume", &run], 0, None), status);
            assert_eq!(attempt(&f, &run).0, 1);
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
        if confined {
            assert_eq!(observed.len(), 2);
            assert_eq!(observed[0], observed[1]);
        }
    }

    fn assert_mount_refused(f: &Fixture, pin: &str) {
        let (run, started) = local_git_cases::signed_start(f, pin, 3);
        let started = started.unwrap();
        assert!(
            started["error"]
                .as_str()
                .unwrap()
                .contains(&af_connector::Error::MountUnavailable.to_string()),
            "{started}"
        );
        let status = f.json(&["status", &run], 0, None);
        let _ = f.json(&["resume", &run], 3, None);
        assert_eq!(f.json(&["status", &run], 0, None), status);
    }

    fn bind_frozen_route(
        route: &mut Value,
        provider: &str,
        model: &str,
        effort: &str,
        env: &str,
        cost: u64,
    ) {
        route["environment_digest"] = json!(digest(env.as_bytes()));
        route["harness"]["authority_instance_id"] = json!(provider);
        route["harness"]["ceiling"] = json!({"cost_microusd": cost, "tokens": 65_000});
        let binding = if provider == "pi_kimi" {
            route["credential_ref"] = json!("keychain://af/pi-personal");
            &mut route["pi"]["binding"]
        } else {
            route["credential_ref"] = json!("keychain://af/codex-personal");
            &mut route["codex"]
        };
        binding["model"] = json!(model);
        binding["effort"] = json!(effort);
        let operation = &mut route["harness"]["operation"];
        let schema = &mut operation["args_schema"];
        schema["properties"] = json!({
            "provider":{"const":provider}, "context":{"type":"object"},
            "model":{"const":model}, "effort":{"const":effort},
            "max_output_tokens":{"const":20}, "role":{"type":"string"}, "input":{"type":"object"}
        });
        operation["args_schema_digest"] = json!(af_connector::schema_digest(schema).unwrap());
    }

    fn attempt(f: &Fixture, run: &str) -> (i64, i64, i64, String, Option<Vec<u8>>) {
        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        db.query_row(
            "SELECT count(*), sum(cost_microusd), sum(tokens), min(effect_id), min(result)
             FROM operation_attempts JOIN effects USING (run_id, authority_id, effect_id)
             WHERE run_id = ?1",
            [run],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap()
    }

    #[test]
    fn provider_backend_without_signed_broker_route_is_refused() {
        let f = Fixture::new();
        let listener = configure(&f, "unsupported-backend");
        f.write("inputs.json", "{}");
        let pin = f.pin(PROVIDER_WORKFLOW, true);
        let refused = f.run(
            &[
                "auth-challenge",
                &pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            None,
        );
        assert_eq!(refused.status.code(), Some(3));
        assert!(
            String::from_utf8_lossy(&refused.stdout)
                .contains("the pinned backend has no signed inference broker route")
        );
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn execution_reader_refuses_a_schema_invalid_content_addressed_declaration() {
        let f = Fixture::new();
        let _listener = configure(&f, "afl-https-inference");
        f.write("inputs.json", "{}");
        let pin = f.pin(PROVIDER_WORKFLOW, true);
        let challenge = f.requester_challenge(&pin);
        let preimage: Value =
            serde_json::from_str(challenge["canonical_preimage_jcs"].as_str().unwrap()).unwrap();
        let mut run: RunContext = serde_json::from_value(preimage["run"].clone()).unwrap();
        let state = State(f.dir.path().join("state/afl"));
        assert!(
            execution::BoundExecution::open(&state, &run)
                .ok()
                .flatten()
                .is_some()
        );
        let commitment = run.run_id.strip_prefix("run-exec-").unwrap();
        let saved = state
            .get("execution", &format!("sha256:{commitment}"))
            .ok()
            .unwrap();
        let current: Value = serde_json::from_str(&saved).unwrap();
        let validator = validator("cli-execution-v3");
        assert!(validator.is_valid(&current));

        let mut invalid = current.clone();
        invalid["policy"]["providers"]["fixture"]["kind"] = json!("local");
        let mut retired = current;
        retired["schema"] = json!("afl/cli-execution@2");
        for declaration in [invalid, retired] {
            assert!(!validator.is_valid(&declaration));
            let bytes = serde_json::to_vec(&declaration).unwrap();
            let id = digest(&bytes);
            state.put("execution", &id, &bytes).ok().unwrap();
            run.run_id = format!("run-exec-{}", id.strip_prefix("sha256:").unwrap());
            let Err(error) = execution::BoundExecution::open(&state, &run) else {
                panic!("reader accepted an invalid execution declaration: {declaration}");
            };
            assert_eq!(error.message, "invalid afl/cli-execution@3 declaration");
        }
    }

    fn can_confine() -> bool {
        Command::new("/usr/bin/bwrap")
            .args([
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/usr/bin/true",
            ])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn sign_review_trust(f: &Fixture, protected: bool) {
        let trust = fs::read_to_string(f.dir.path().join("trust.toml")).unwrap();
        let mut trust: toml::Table = toml::from_str(&trust).unwrap();
        trust.remove("root_signatures");
        trust.remove("policy_admin_signatures");
        let frozen: toml::Table = toml::from_str(include_str!(
            "../../../../../docs/design/afl-v1/scenarios/afl-trust.example.toml"
        ))
        .unwrap();
        let packages = trust["packages"].as_table_mut().unwrap();
        for package in ["@af/git@1", "@af/review@1"] {
            packages.insert(package.into(), frozen["packages"][package].clone());
        }
        let review_trust = r#"
[workflows.review_fixture]
repositories = ["local/example"]
allowed_ops = ["@af/git@1.checkout_worktree@1", "@af/git@1.seal_snapshot@1", "@std/exec@1.run@1", "@std/agent@1.run@1", "@af/review@1.summarize_reviews@1", "@af/review@1.evaluate_gate@1", "@af/review@1.verify_goal@1"]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_group = "reviewers"
protected_paths = PROTECTED

[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
"#;
        let paths = if protected { r#"["answer"]"# } else { "[]" };
        f.sign_trust(
            &(toml::to_string(&trust).unwrap() + &review_trust.replace("PROTECTED", paths)),
        );
    }

    #[test]
    fn signed_cli_refuses_missing_five_reports_under_original_review_ceiling() {
        let f = Fixture::new();
        sign_review_trust(&f, false);
        f.write(
            "inputs.json",
            r#"{"diff_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#,
        );
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        host["execution"] = json!({
            "clock":{"max_slew_ppm":100,"utc_error_ms":20},
            "run_ceiling":{"cost_microusd":0,"tokens":0},
        });
        f.write("host.toml", &toml::to_string(&host).unwrap());
        let pin = f.pin(
            r#"afl 1
import "@af/review@1" as rev
workflow review_fixture {
  inputs { diff_digest: Digest }
  limits { max_wall: 5m, max_active_wall: 4m }
  step panel = call rev.summarize_reviews@1(
    findings: []
    optional_findings: none
    diff_digest: in.diff_digest
    timeout: 1m
  )
  outputs { panel: panel }
}
"#,
            false,
        );
        let (run, status) = local_git_cases::signed_start(&f, &pin, 1);
        let status = status.unwrap();
        assert_eq!(
            status["reason"],
            "invalid at least one required review report in AFL execution"
        );
        let saved = attempt(&f, &run);
        assert_eq!((saved.0, saved.1, saved.2), (1, 0, 0));
        assert_eq!(f.json(&["resume", &run], 1, None), status);
        assert_eq!(attempt(&f, &run), saved);
        eprintln!(
            "AFL_REVIEW missing-panel start_exit=1 resume_exit=1 attempts=1 tokens=0 {status}"
        );
        let trust = fs::read_to_string(f.dir.path().join("trust.toml")).unwrap();
        let mut trust: toml::Table = toml::from_str(&trust).unwrap();
        trust.remove("root_signatures");
        trust.remove("policy_admin_signatures");
        trust["packages"]["@af/review@1"]["allowed_effect_classes"] =
            toml::Value::Array(vec![toml::Value::String("pure".into())]);
        f.sign_trust(&toml::to_string(&trust).unwrap());
        let refused = f.json(
            &[
                "pin",
                "pipeline.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
            ],
            3,
            None,
        );
        assert!(refused["error"].as_str().unwrap().contains(
            "@af/review@1.summarize_reviews@1: AFL trust refused: effect class outside signed package ceiling"
        ));
    }

    #[test]
    fn signed_cli_starts_and_resumes_bundled_review_operations() {
        let mut workflow =
            include_str!("../../../../afl-engine/tests/approval/review.afl").to_owned();
        // Check each source declaration even on hosts that cannot run the confined workflow.
        for declaration in [
            "  context review_ctx { mounts: { diff_patch: snap.diff_ref }, max_tokens: 1,",
            "  context eval_ctx {\n    mounts: { candidate_tree: snap.tree_ref, candidate_diff: snap.diff_ref }\n    max_tokens: 1\n",
        ] {
            assert_eq!(
                workflow.matches(declaration).count(),
                1,
                "expected exactly one signed review fixture declaration matching {declaration:?}"
            );
            workflow = workflow.replace(
                declaration,
                &declaration.replace("max_tokens: 1", "max_tokens: 2048"),
            );
        }
        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            eprintln!("AFL_REVIEW coverage=unavailable reason=confinement");
            return;
        }
        for mode in [
            "ordinary",
            "protected",
            "blocking",
            "rejected",
            "missing-mount",
        ] {
            signed_review_case(mode, &workflow);
        }
    }

    fn signed_review_case(mode: &'static str, workflow: &str) {
        use afl_engine::publication::GateEvidence;
        use local_git_cases::{Repository, signed_start};

        let f = Fixture::new();
        let repo = Repository::new(&f);
        let listener = configure(&f, "pi-personal");
        sign_review_trust(&f, mode == "protected");
        f.write(
            "policy.toml",
            "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
        );

        let env = fs::read_to_string(f.dir.path().join("env.toml"))
            .unwrap()
            .replace("0.25", "0.125");
        let (_, settings) = env.split_once("[providers.pi_kimi]").unwrap();
        let env = format!("{env}\n[providers.evaluator]{settings}");
        f.write("env.toml", &env);

        let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
        let mut host: Value = toml::from_str(&host).unwrap();
        let execution = &mut host["execution"];
        execution["run_ceiling"] = json!({"cost_microusd": 1_000_000, "tokens": 15_000});
        let route = &mut execution["providers"]["pi_kimi"];
        route["environment_digest"] = json!(digest(env.as_bytes()));
        route["harness"]["ceiling"] = json!({"cost_microusd": 125000, "tokens": 2068});
        route["pi"]
            .as_object_mut()
            .unwrap()
            .remove("artifact_directory");
        let mut evaluator = route.clone();
        evaluator["harness"]["authority_instance_id"] = json!("independent-evaluator-fixture");
        evaluator["harness"]["result_schema"] = json!({
            "type":"object", "additionalProperties":false,
            "required":["accepted","reason"],
            "properties":{"accepted":{"type":"boolean"}, "reason":{"type":"string"}},
        });
        let operation = &mut evaluator["harness"]["operation"];
        let schema = &mut operation["args_schema"];
        schema["properties"]["provider"] = json!({"const":"evaluator"});
        operation["args_schema_digest"] = json!(af_connector::schema_digest(schema).unwrap());
        execution["providers"]["evaluator"] = evaluator;
        f.write("host.toml", &toml::to_string(&host).unwrap());
        local_git_cases::add_repository_mapping(&f, &repo);

        let workflow = workflow
            .replace("    base_sha: git.Sha\n    base_tree: ArtifactRef", "    repo: git.RepoSlug within policy.allowed_repos")
            .replace("env.fixture", "env.pi_kimi")
            .replace("fixture-model", af_runner_pi::kimi::MODEL)
            .replace("    verification_checks: Digest\n", "")
            .replace("checks_digest: in.verification_checks", "checks_digest: checks.checks_digest")
            .replace(
                "  step snap =",
                "  step checkout = call git.checkout_worktree@1(repo: in.repo, branch: \"main\", issue_number: in.issue_number)\n  step snap =",
            )
            .replace("base_tree_ref: in.base_tree", "base_tree_ref: checkout.tree_ref")
            .replace("base_sha: in.base_sha", "base_sha: checkout.base_sha");
        let workflow = if mode == "missing-mount" {
            workflow.replace(
                "    mounts: { candidate_tree: snap.tree_ref, candidate_diff: snap.diff_ref }\n",
                "",
            )
        } else {
            workflow
        };
        f.write(
            "inputs.json",
            &json!({"issue_number":41, "repo":"local/example", "patch":repo.inputs()["first"]})
                .to_string(),
        );

        let workflow = workflow.replace(
            "outputs { gate:",
            "outputs { snapshot: snap, check: checks, gate:",
        );
        let pin = f.pin(&workflow, true);
        let socket = listener.try_clone().unwrap();
        let service = std::thread::spawn(move || {
            let mut mounts = BTreeMap::new();
            for role in [
                "bugs",
                "correctness",
                "perf",
                "infra",
                "security",
                "optional",
                "evaluator",
            ] {
                let request = fixture_exchange(&socket, |request| {
                    let messages = request["messages"].as_array().unwrap();
                    assert!(!request.to_string().contains("fixture-bearer"));
                    let mut require_mount = |name: &str| {
                        let prefix = format!("Context artifact {name}:\n");
                        let mounted = messages
                            .iter()
                            .filter_map(|message| message["content"].as_str())
                            .find_map(|content| content.strip_prefix(&prefix))
                            .unwrap_or_else(|| panic!("missing mount {name} for {role}"));
                        if let Some(previous) = mounts.insert(name.to_owned(), mounted.to_owned()) {
                            assert_eq!(previous, mounted);
                        }
                    };
                    let value = if role == "evaluator" {
                        if mode == "missing-mount" {
                            assert!(messages.iter().all(|message| {
                                !message["content"]
                                    .as_str()
                                    .is_some_and(|text| text.starts_with("Context artifact "))
                            }));
                        } else {
                            require_mount("candidate_tree");
                            require_mount("candidate_diff");
                        }
                        json!({"accepted": mode != "rejected", "reason":"independent fixture evaluation"})
                    } else {
                        require_mount("diff_patch");
                        assert!(messages.iter().any(|message| {
                            message["content"] == format!("Review input: {{\"focus\":\"{role}\"}}")
                        }));
                        let blockers = match role {
                            "bugs" if mode == "blocking" => 2,
                            "optional" => 3,
                            _ => 0,
                        };
                        json!({"blockers": blockers, "summary": role})
                    };
                    pi_completion_with(&value)
                });
                let request = request.unwrap_or_else(|| panic!("no fixture request for {role}"));
                eprintln!("AFL_REVIEW fixture role={role} cost_microusd=148 tokens=52");
                if std::env::var_os("AF_TEST_AFL_TRACE").is_some() {
                    eprintln!("AFL_REVIEW fixture role={role} request={request}");
                }
            }
            mounts
        });
        let (run, started) = signed_start(&f, &pin, 0);
        let mounts = service.join().unwrap();
        let started = started.unwrap();
        let outputs = &started["outputs"];
        assert_eq!(outputs["check"]["passed"], true);
        for (name, output) in [
            ("diff_patch", "diff_ref"),
            ("candidate_diff", "diff_ref"),
            ("candidate_tree", "tree_ref"),
        ] {
            if name != "diff_patch" && mode == "missing-mount" {
                assert!(!mounts.contains_key(name));
                continue;
            }
            let bytes = mounts[name].as_bytes();
            let reference =
                afl_ir::value::ArtifactRef::parse(outputs["snapshot"][output].as_str().unwrap())
                    .unwrap();
            assert_eq!(reference.digest, digest(bytes));
            assert_eq!(reference.size, bytes.len() as u64);
        }
        assert_eq!(started["status"], "succeeded");
        let blockers = if mode == "blocking" { 2 } else { 0 };
        assert_eq!(outputs["gate"]["passed"], blockers == 0);
        assert_eq!(
            outputs["gate"]["feedback"],
            format!(
                "Checks passed: {}\nBugs ({blockers} blockers): bugs\nCorrectness (0 blockers): correctness",
                outputs["check"]["summary"].as_str().unwrap()
            )
        );
        assert_eq!(outputs["summary"]["blocker_count"], blockers);
        assert_eq!(outputs["optional_summary"]["blocker_count"], blockers + 3);
        let goal = &outputs["goal"];
        let accepted = matches!(mode, "ordinary" | "protected");
        assert_eq!(goal["accepted"], accepted, "{outputs}");
        assert_eq!(goal["touches_protected_paths"], mode == "protected");
        let state = State(f.dir.path().join("state/afl"));
        let frame = GateEvidence::review_frame(&FrameKey::new("fk1:goal").unwrap()).unwrap();
        let journal = state.store(false).ok().unwrap();
        let checkpoint = journal.checkpoint(&run, &frame).unwrap();
        if accepted {
            let bytes = checkpoint.unwrap();
            let evidence: GateEvidence = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(evidence.commit_sha, outputs["snapshot"]["commit_sha"]);
            assert_eq!(evidence.diff_digest, outputs["snapshot"]["diff_digest"]);
            assert!(af_contracts::is_digest(&evidence.review_digest));
            assert!(af_contracts::is_digest(&evidence.evaluation_digest));
            assert_ne!(evidence.review_digest, evidence.evaluation_digest);
            assert_eq!(
                evidence.checks["task"].receipt_digest,
                outputs["check"]["checks_digest"]
            );
            assert_eq!(goal["evidence_digest"], digest(&bytes));
            let checks = serde_json::to_vec(&evidence.checks).unwrap();
            assert_eq!(
                goal["pr_body"],
                format!(
                    "Implements issue #41.\n\nCommit: `{}`\n\nDiff: `{}`\n\nChecks: `{}`\n\nEvidence: `{}`\n",
                    evidence.commit_sha,
                    evidence.diff_digest,
                    digest(&checks),
                    digest(&bytes)
                )
            );
        } else {
            assert!(checkpoint.is_none());
            assert_eq!(
                goal["reason"],
                if mode == "rejected" {
                    "independent fixture evaluation"
                } else {
                    "Missing or inconsistent gate evidence"
                }
            );
            assert_eq!(goal["pr_body"], "");
            assert_eq!(goal["evidence_digest"], digest(&[]));
        }
        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        let (effect_id, state, result): (String, String, Vec<u8>) = db.query_row(
            "SELECT effect_id, state, result FROM effects WHERE run_id = ?1 AND op_id = '@af/review@1.verify_goal@1'",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(state, "completed");
        assert_eq!(serde_json::from_slice::<Value>(&result).unwrap(), *goal);
        let saved = attempt(&f, &run);
        assert_eq!((saved.0, saved.1, saved.2), (14, 7 * 148, 7 * 52));
        let mut bindings = db
            .prepare("SELECT effect_id, args_jcs FROM effects WHERE run_id = ?1 ORDER BY effect_id")
            .unwrap();
        let mut read_bindings = || {
            bindings
                .query_map([&run], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let before_resume = read_bindings();
        assert_eq!(before_resume.len(), 14);
        assert_eq!(f.json(&["resume", &run], 0, None), started);
        assert_eq!(attempt(&f, &run), saved);
        assert_eq!(read_bindings(), before_resume);
        repo.assert_intact(&f);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        eprintln!(
            "AFL_REVIEW mode={mode} start_exit=0 resume_exit=0 attempts={} cost_microusd={} tokens={} fixture_requests=7 replay=identical verify_effect={effect_id} {started}",
            saved.0, saved.1, saved.2
        );
    }

    #[test]
    fn signed_cli_persists_one_canonical_read_only_result() {
        let f = Fixture::new();
        let _listener = configure(&f, "afl-https-inference");
        f.write(
            "policy.toml",
            "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
        );
        f.write("inputs.json", r#"{"repo":"local/example"}"#);
        let pin = f.pin(READ_WORKFLOW, true);
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);
        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            let failure = f.json(&start, 3, None);
            assert!(
                failure["error"]
                    .as_str()
                    .unwrap()
                    .contains("no confirmed outcome")
            );
            return;
        }

        let started = f.json(&start, 0, None);
        assert_eq!(started["run_id"], run);
        assert_eq!(
            started["outputs"],
            json!({"title":"Read-only connector answered"})
        );
        let saved = attempt(&f, run);
        assert_eq!((saved.0, saved.1, saved.2), (1, 0, 0));
        let result: Value = serde_json::from_slice(saved.4.as_deref().unwrap()).unwrap();
        assert_eq!(
            result["requirements_ref"],
            "artifact:sha256:9f4673dd2a46453eaa1b52b53c2ac2b52c9e6b654488a99f2af33b124d1367d4@text/markdown:4200"
        );
        assert_eq!(f.json(&["resume", run], 0, None), started);
        assert_eq!(attempt(&f, run), saved);
    }

    struct InstalledWatchFixture {
        fixture: Fixture,
        pin: String,
        log: PathBuf,
    }

    impl InstalledWatchFixture {
        fn new(effect_class: &str, failure_usage: Option<(i64, i64)>) -> Self {
            let fixture = Fixture::new();
            write_fixture_host(&fixture, "afl-https-inference", None);
            let worker = fixture.dir.path().join("monitor-worker");
            let mut cc = Command::new("cc");
            if let Some((cost, tokens)) = failure_usage {
                cc.arg("-DFIXTURE_MONITOR_ERROR")
                    .arg(format!("-DFIXTURE_MONITOR_ERROR_COST=\"{cost}\""))
                    .arg(format!("-DFIXTURE_MONITOR_ERROR_TOKENS=\"{tokens}\""));
            } else {
                cc.arg("-DFIXTURE_MONITOR_RECEIPT");
            }
            assert!(
                cc.arg("-DFIXTURE_MONITOR_CLOCK")
                    .arg(fixture.dir.path().join("connector.c"))
                    .arg("-o")
                    .arg(&worker)
                    .status()
                    .unwrap()
                    .success()
            );

            fixture.write("settled", "true\n");
            let host_path = fixture.dir.path().join("host.toml");
            let mut host: Value = toml::from_str(&fs::read_to_string(&host_path).unwrap()).unwrap();
            for operation in [READ, LOCAL] {
                let configured = &mut host["execution"]["connectors"][operation];
                configured["executable"] = json!(worker.canonicalize().unwrap());
                configured["executable_digest"] = json!(digest(&fs::read(&worker).unwrap()));
            }
            let watch = &mut host["execution"]["connectors"][READ];
            watch["operation"]["effect_class"] = json!(effect_class);
            watch["ceiling"] = json!({"cost_microusd":7,"tokens":3});
            let notify = &mut host["execution"]["connectors"][LOCAL]["operation"];
            notify["args_schema"]["properties"]["message"] = json!({"type":"string"});
            notify["args_schema_digest"] =
                json!(af_connector::schema_digest(&notify["args_schema"]).unwrap());
            host["execution"]["settlement_sources"] =
                json!({"local/example": {"recovered": fixture.dir.path().join("settled")}});
            fs::write(host_path, toml::to_string(&host).unwrap()).unwrap();
            fixture.write(
                "policy.toml",
                "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
            );
            fixture.write("inputs.json", r#"{"repo":"local/example"}"#);
            let workflow = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify
workflow unavailable {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 20s, max_wall: 60s, max_cost_usd: 1 }
  monitor issue {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: 1, timeout: 2s)
    mode: on_tick
    every: 100ms
    max_polls: 1
    max_events: 1
    until: settled("recovered")
    on_event(ev) {
      step deliver = call notify.send@1(recipient: policy.reviewers, message: ev.title, timeout: 2s)
    }
  }
  outputs { complete: true }
}
"#;
            let workflow = if failure_usage.is_some() {
                workflow.replace(
                    "issue_number: 1, timeout: 2s",
                    "issue_number: 1, timeout: 2s, retries: 1, retry_backoff: 3s",
                )
            } else {
                workflow.to_owned()
            };
            let pin = fixture.pin(&workflow, true);
            let log = fixture.dir.path().join("invocations");
            Self { fixture, pin, log }
        }

        fn run(&self, args: &[&str], stop: &str, exit: i32) -> Value {
            let output = self
                .fixture
                .command(args)
                .env("AF_TEST_AFL_MONITOR_INVOCATIONS", &self.log)
                .env("AF_TEST_AFL_STOP_MONITOR_WATCH", stop)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(exit),
                "{args:?} {stop}: {output:?}"
            );
            if exit == 75 {
                return Value::Null;
            }
            let stdout = String::from_utf8(output.stdout).unwrap();
            let (_, document) = stdout.split_once("\n{").unwrap();
            serde_json::from_str(&format!("{{{document}")).unwrap()
        }

        fn start(&self, stop: &str, exit: i32) -> String {
            let challenge = self.fixture.requester_challenge(&self.pin);
            let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
            let preimage: Value = serde_json::from_str(canonical).unwrap();
            let proof = sign(&self.fixture.starter, canonical.as_bytes());
            self.run(
                &Fixture::signed_args(&self.pin, &challenge, &proof),
                stop,
                exit,
            );
            preimage["run"]["run_id"].as_str().unwrap().into()
        }

        fn path(&self) -> PathBuf {
            self.fixture.dir.path().join("state/afl/runs.sqlite")
        }

        fn epoch(&self, run: &str) -> afl_engine::storage::MonitorEpochState {
            afl_engine::storage::Store::open(self.path())
                .unwrap()
                .monitor_epoch(
                    run,
                    &afl_engine::storage::FrameKey::new("fk1:issue").unwrap(),
                )
                .unwrap()
                .unwrap()
        }

        fn receipt(&self, effect_id: &str) -> PathBuf {
            self.path().with_file_name(format!(
                "connector-watch-{}",
                effect_id.strip_prefix("sha256:").unwrap()
            ))
        }

        fn invocations(&self) -> Vec<String> {
            match fs::read_to_string(&self.log) {
                Ok(log) => log.lines().map(str::to_owned).collect(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(error) => panic!("cannot read invocation log: {error}"),
            }
        }
    }

    #[test]
    fn signed_cli_monitor_recovers_original_installed_watch_receipt() {
        use afl_engine::storage::MonitorPhase;

        if std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none() && !can_confine() {
            return;
        }
        for effect_class in ["pure", "read_only"] {
            let mut observed_titles = std::collections::BTreeSet::new();
            for stop in ["before-dispatch", "after-result", "after-unrecorded-result"] {
                let f = InstalledWatchFixture::new(effect_class, None);
                let run = f.start(stop, 75);
                let resume = ["resume", &run];
                let db = rusqlite::Connection::open(f.path()).unwrap();
                let launch = |db: &rusqlite::Connection| {
                    db.query_row(
                        "SELECT effect_id, watch_dispatched, watch_started_utc_ms, watch_result, state,
                                watch_cost_microusd, watch_tokens
                         FROM operation_attempts JOIN effects USING (run_id, authority_id, effect_id)
                         WHERE run_id = ?1 AND frame_key = 'fk1:issue#poll@0'",
                        [&run],
                        |row| Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<Vec<u8>>>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                            row.get::<_, Option<i64>>(6)?,
                        )),
                    )
                    .unwrap()
                };
                let initial = launch(&db);
                assert_eq!(initial.1, i64::from(stop != "before-dispatch"));
                assert_eq!(initial.3.is_some(), stop == "after-result");
                assert_eq!(initial.4, "reserved");
                assert_eq!(
                    initial.5.zip(initial.6),
                    (stop == "after-result").then_some((2, 1))
                );
                assert_eq!(f.invocations().len(), usize::from(initial.1 != 0));
                let idle = f.epoch(&run);
                assert_eq!(idle.phase, MonitorPhase::Phase1Idle);
                assert_eq!(
                    (idle.poll_count, idle.diff_epoch, &idle.last_poll_digest),
                    (0, 0, &None)
                );
                let saved = attempt(&f.fixture, &run);
                assert_eq!(
                    (saved.0, saved.1, saved.2, &saved.3, &saved.4),
                    (1, 7, 3, &initial.0, &None)
                );
                let receipt = f.receipt(&initial.0);
                assert_eq!(receipt.exists(), stop == "after-unrecorded-result");
                let expected = if stop == "after-unrecorded-result" {
                    let proof: Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
                    assert_eq!(
                        proof["receipt"]["reply"]["usage"],
                        json!({"cost_microusd":2,"tokens":1})
                    );
                    fixture_jcs(&proof["receipt"]["reply"]["outcome"]["value"]).into_bytes()
                } else {
                    if stop == "before-dispatch" {
                        f.run(&resume, "after-result", 75);
                        assert_eq!(f.epoch(&run), idle);
                        assert_eq!(attempt(&f.fixture, &run), saved);
                    }
                    let captured = launch(&db);
                    assert_eq!(
                        (&captured.0, captured.1, captured.2, captured.5, captured.6),
                        (&initial.0, 1, initial.2, Some(2), Some(1))
                    );
                    captured.3.unwrap()
                };
                let event: Value = serde_json::from_slice(&expected).unwrap();
                assert!(
                    event["title"]
                        .as_str()
                        .unwrap()
                        .starts_with("monitor snapshot ")
                );
                assert!(observed_titles.insert(event["title"].as_str().unwrap().to_owned()));
                let expected_digest = digest(&expected);
                assert_eq!(f.invocations(), ["fk1:issue#poll@0"]);

                for _ in 0..2 {
                    f.run(&resume, "before-phase2-closeout", 75);
                    let phase = f.epoch(&run);
                    assert_eq!(phase.phase, MonitorPhase::Phase2Running);
                    assert_eq!(
                        (phase.poll_count, phase.diff_epoch, phase.cursor_utc_ms),
                        (1, 0, Some(initial.2))
                    );
                    assert_eq!(phase.last_poll_digest.as_ref(), Some(&expected_digest));
                    assert_eq!(phase.ev_payload_ref, phase.last_poll_digest);
                    assert_eq!(phase.ev_payload.as_deref(), Some(expected.as_slice()));
                    assert_eq!(
                        f.invocations(),
                        ["fk1:issue#poll@0", "fk1:issue@0/on_event/deliver"]
                    );
                    let (result, args, state, cost, tokens): (Vec<u8>, Vec<u8>, String, i64, i64) = db
                        .query_row(
                            "SELECT watch.result, delivery.args_jcs, delivery.state, a.cost_microusd, a.tokens
                             FROM effects watch JOIN operation_attempts a USING (run_id, authority_id, effect_id)
                             JOIN effects delivery USING (run_id)
                             WHERE watch.effect_id = ?1 AND delivery.frame_key = 'fk1:issue@0/on_event/deliver'",
                            [&initial.0],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                        )
                        .unwrap();
                    assert_eq!(result, expected);
                    assert_eq!(
                        serde_json::from_slice::<Value>(&args).unwrap()["business_args"]["message"],
                        event["title"]
                    );
                    assert_eq!((state.as_str(), cost, tokens), ("completed", 2, 1));
                }
                let done = f.run(&resume, "", 0);
                assert_eq!(done["outputs"], json!({"complete": true}));
                let phase = f.epoch(&run);
                assert_eq!(phase.phase, MonitorPhase::Completed);
                assert_eq!((phase.poll_count, phase.diff_epoch), (1, 1));
                let completed = attempt(&f.fixture, &run);
                assert_eq!((completed.0, completed.1, completed.2), (2, 2, 1));
                assert_eq!(f.run(&resume, "", 0), done);
                assert_eq!(attempt(&f.fixture, &run), completed);
                assert_eq!(f.epoch(&run), phase);
                assert_eq!(f.invocations().len(), 2);
                eprintln!(
                    "installed watch {effect_class} {stop} stop_exit=75 phase2_resume_exits=75,75 terminal_exits=0,0 invocation={} watch_invocations=1 phase2_deliveries=1 poll_count=1 cursor={} digest={expected_digest} usage=2/1",
                    initial.0, initial.2
                );
            }
        }
    }

    #[test]
    fn signed_cli_monitor_leaves_missing_or_invalid_installed_watch_receipts_unresolved() {
        if std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none() && !can_confine() {
            return;
        }
        let stale = InstalledWatchFixture::new("pure", None);
        let stale_run = stale.start("after-unrecorded-result", 75);
        let stale_id = attempt(&stale.fixture, &stale_run).3;
        let stale_proof = fs::read(stale.receipt(&stale_id)).unwrap();

        let f = InstalledWatchFixture::new("pure", None);
        let run = f.start("after-unrecorded-result", 75);
        let initial = attempt(&f.fixture, &run);
        let idle = f.epoch(&run);
        let receipt = f.receipt(&initial.3);
        let original = fs::read(&receipt).unwrap();
        let mut mismatched: Value = serde_json::from_slice(&original).unwrap();
        mismatched["receipt"]["reply"]["usage"]["tokens"] = json!(0);
        for (kind, proof) in [
            ("stale", stale_proof),
            ("malformed", b"{".to_vec()),
            ("checksum", serde_json::to_vec(&mismatched).unwrap()),
            ("missing", Vec::new()),
        ] {
            if proof.is_empty() {
                fs::remove_file(&receipt).unwrap();
            } else {
                fs::write(&receipt, proof).unwrap();
            }
            for _ in 0..2 {
                let failure = f.run(&["resume", &run], "", 3);
                assert!(
                    failure["error"]
                        .as_str()
                        .unwrap()
                        .contains(if kind == "missing" {
                            "outcome is unresolved"
                        } else {
                            "installed watch receipt"
                        })
                );
                assert_eq!(attempt(&f.fixture, &run), initial);
                assert_eq!(f.epoch(&run), idle);
                assert_eq!(f.invocations(), ["fk1:issue#poll@0"]);
            }
            eprintln!(
                "installed watch {kind} start_exit=75 resume_exits=3,3 invocation={} watch_invocations=1 poll_count=0 phase2_deliveries=0",
                initial.3
            );
        }
    }

    #[test]
    fn signed_cli_monitor_recovers_installed_watch_failures_with_the_original_retry_cap() {
        use afl_engine::storage::MonitorPhase;

        if std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none() && !can_confine() {
            return;
        }
        for (stop, start_exit, (cost, tokens)) in [
            ("", 0, (4, 2)),
            ("after-result", 75, (4, 2)),
            ("after-unrecorded-error", 75, (4, 2)),
            ("after-unrecorded-error", 75, (0, 0)),
        ] {
            let f = InstalledWatchFixture::new("pure", Some((cost, tokens)));
            let run = f.start(stop, start_exit);
            let resume = ["resume", &run];
            let initial = f.epoch(&run);
            assert_eq!(initial.phase, MonitorPhase::Phase1Idle);
            assert_eq!(
                (
                    initial.poll_count,
                    initial.diff_epoch,
                    &initial.last_poll_digest
                ),
                (0, 0, &None)
            );
            let db = rusqlite::Connection::open(f.path()).unwrap();
            let backoff = || {
                db.query_row(
                "SELECT watch_retry_at FROM operation_attempts JOIN effects USING (run_id, authority_id, effect_id)
                 WHERE run_id = ?1 AND frame_key = 'fk1:issue#poll@0'",
                [&run],
                |row| row.get::<_, Vec<u8>>(0),
            ).unwrap()
            };
            let invocation = attempt(&f.fixture, &run).3;
            let completion = if stop == "after-unrecorded-error" {
                let proof: Value =
                    serde_json::from_slice(&fs::read(f.receipt(&invocation)).unwrap()).unwrap();
                assert_eq!(
                    proof["receipt"]["reply"]["outcome"]["status"],
                    "read_failed"
                );
                assert_eq!(
                    proof["receipt"]["reply"]["usage"],
                    json!({"cost_microusd": cost, "tokens": tokens})
                );
                let held = attempt(&f.fixture, &run);
                assert_eq!((held.0, held.1, held.2), (1, 7, 3));
                let missing_retry: Option<Vec<u8>> = db
                    .query_row(
                        "SELECT watch_retry_at FROM operation_attempts WHERE effect_id = ?1",
                        [&invocation],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(missing_retry.is_none());
                Some(proof["receipt"]["completed_at"].clone())
            } else {
                None
            };
            assert_eq!(f.run(&resume, "", 0)["status"], "waiting_monitor");
            let original = backoff();
            let charged = attempt(&f.fixture, &run);
            assert_eq!(
                (
                    charged.0,
                    charged.1,
                    charged.2,
                    charged.3.as_str(),
                    &charged.4
                ),
                (1, cost, tokens, invocation.as_str(), &None)
            );
            assert_eq!(f.invocations(), ["fk1:issue#poll@0"]);
            let retry: afl_engine::storage::MonitorPollSchedule =
                serde_json::from_slice(&original).unwrap();
            if let Some(completion) = completion {
                assert_eq!(retry.boot_id, completion["boot_id"].as_str().unwrap());
                assert_eq!(
                    retry.next_poll_boot_ns,
                    (completion["boot_ms"].as_u64().unwrap() + 3000) * 1_000_000
                );
            }
            assert_eq!(f.run(&resume, "", 0)["status"], "waiting_monitor");
            assert_eq!(attempt(&f.fixture, &run), charged);
            assert_eq!(f.invocations(), ["fk1:issue#poll@0"]);
            assert_eq!(backoff(), original);
            assert_eq!(f.epoch(&run), initial);
            let current = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
            let now = current.tv_sec as u64 * 1_000_000_000 + current.tv_nsec as u64;
            std::thread::sleep(Duration::from_nanos(
                retry.next_poll_boot_ns.saturating_sub(now) + 1_000_000,
            ));
            let terminal = f.run(&resume, "", 1);
            assert_eq!(terminal["status"], "failed");
            assert!(
                terminal["reason"]
                    .as_str()
                    .unwrap()
                    .contains("monitor watch failed")
            );
            assert_eq!(
                f.invocations(),
                ["fk1:issue#poll@0", "fk1:issue#poll@0#attempt@1"]
            );
            let saved = attempt(&f.fixture, &run);
            assert_eq!(
                (saved.0, saved.1, saved.2, &saved.4),
                (2, cost * 2, tokens * 2, &None)
            );
            assert_eq!(f.run(&resume, "", 1), terminal);
            assert_eq!(attempt(&f.fixture, &run), saved);
            assert_eq!(f.invocations().len(), 2);
            assert_eq!(f.epoch(&run), initial);
            assert_eq!(backoff(), original);
            eprintln!(
                "installed watch error {stop:?} start_exit={start_exit} resume_exits=0,0,1,1 invocation={invocation} watch_invocations=1,1,2,2 phase2_deliveries=0 poll_count=0 usage_per_attempt={cost}/{tokens}"
            );
        }
    }

    #[test]
    fn signed_cli_installed_watch_operation_is_an_ordinary_call_outside_monitor() {
        if std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none() && !can_confine() {
            return;
        }
        let mut f = InstalledWatchFixture::new("pure", None);
        f.pin = f.fixture.pin(READ_WORKFLOW, true);
        let first = f.start("before-dispatch", 0);
        let second = f.start("before-dispatch", 0);
        let title = |run| {
            let saved = attempt(&f.fixture, run);
            assert_eq!((saved.0, saved.1, saved.2), (1, 7, 3));
            let value: Value = serde_json::from_slice(&saved.4.unwrap()).unwrap();
            value["title"].clone()
        };
        assert_ne!(title(&first), title(&second));
        for run in [&first, &second] {
            let done = f.run(&["resume", run], "after-result", 0);
            assert_eq!(done["outputs"]["title"], title(run));
        }
        assert_eq!(f.invocations(), ["fk1:issue", "fk1:issue"]);
        eprintln!(
            "ordinary installed calls start_exits=0,0 resume_exits=0,0 invocations=2 changing_result=true"
        );
    }

    #[test]
    fn signed_cli_quiet_monitor_uses_the_admitted_settlement_source() {
        let f = Fixture::new();
        write_fixture_host(&f, "afl-https-inference", None);
        let settlement = f.dir.path().join("issue-settled");
        f.write("issue-settled", "false\n");
        let host_path = f.dir.path().join("host.toml");
        let mut host: toml::Table =
            toml::from_str(&fs::read_to_string(&host_path).unwrap()).unwrap();
        host["execution"].as_table_mut().unwrap().insert(
            "settlement_sources".into(),
            toml::Value::try_from(json!({"local/example": {"issue_settled": settlement}})).unwrap(),
        );
        fs::write(&host_path, toml::to_string(&host).unwrap()).unwrap();
        f.write(
            "policy.toml",
            "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
        );
        f.write("inputs.json", r#"{"repo":"local/example"}"#);
        let pin = f.pin(
            r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
workflow unavailable {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 20s, max_wall: 60s }
  monitor issue {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: 1, timeout: 2s)
    mode: on_diff
    every: 100ms
    max_polls: 2
    max_events: 1
    until: settled("issue_settled")
  }
  outputs { complete: true }
}
"#,
            true,
        );
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let state = State(f.dir.path().join("state/afl"));
        let commitment = run.strip_prefix("run-exec-").unwrap();
        let saved = state
            .get("execution", &format!("sha256:{commitment}"))
            .ok()
            .unwrap();
        let declaration: Value = serde_json::from_str(&saved).unwrap();
        validate("cli-execution-v3", &declaration);
        assert_eq!(
            declaration["policy"]["operations"][READ]["kind"],
            "read_only_observation"
        );
        assert_eq!(
            declaration["settlement_sources"]["issue_settled"],
            json!(settlement)
        );
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);
        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            let failure = f.json(&start, 3, None);
            assert!(
                failure["error"]
                    .as_str()
                    .unwrap()
                    .contains("no confirmed outcome")
            );
            return;
        }

        let waiting = f.json(&start, 0, None);
        assert_eq!(waiting["status"], "waiting_monitor");
        assert_eq!(attempt(&f, run).0, 1);

        f.write("settlement-next", "true\n");
        fs::rename(f.dir.path().join("settlement-next"), &settlement).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let done = f.json(&["resume", run], 0, None);
        assert_eq!(done["status"], "succeeded");
        assert_eq!(done["outputs"], json!({"complete": true}));
        assert_eq!(attempt(&f, run).0, 2);
        assert_eq!(f.json(&["resume", run], 0, None), done);
        assert_eq!(attempt(&f, run).0, 2);
    }

    #[test]
    fn signed_cli_grant_expires_after_reservation_without_a_first_send() {
        let f = Fixture::new();
        write_fixture_host(&f, "afl-https-inference", None);
        // Keep the signed connector declaration but leave its gateway offline for the first run.
        // Preparing the wait then fails after reservation and before any launch claim.
        let mut host: toml::Table =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        host["execution"]["connectors"][READ]
            .as_table_mut()
            .unwrap()
            .insert(
                "gateway".into(),
                toml::Value::try_from(json!({
                    "database": f.dir.path().join("gateway.sqlite"),
                    "max_total_stored_bytes": 256 * 1024 * 1024,
                    "max_clock_width_ms": 5000,
                }))
                .unwrap(),
            );
        f.write("host.toml", &toml::to_string(&host).unwrap());
        f.write(
            "policy.toml",
            "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
        );
        f.write("inputs.json", r#"{"repo":"local/example"}"#);
        let trust = fs::read_to_string(f.dir.path().join("trust.toml")).unwrap();
        let mut trust: toml::Table = toml::from_str(&trust).unwrap();
        trust.remove("root_signatures");
        trust.remove("policy_admin_signatures");
        trust["packages"]["@std/control@1"]["allowed_ops"]
            .as_array_mut()
            .unwrap()
            .push("issue_grant".into());
        trust["workflows"]["unavailable"]["allowed_ops"]
            .as_array_mut()
            .unwrap()
            .push(afl_ir::ISSUE_GRANT_OP.into());
        f.sign_trust(&toml::to_string(&trust).unwrap());
        let source = READ_WORKFLOW
            .replace(
                "  step issue",
                r#"  obligation cleanup_issue(on: always) { let done = true }
  step permission = grant(authority: all of policy.reviewers) {
    scope: { repo: in.repo }
    targets: [github.fetch_issue@2]
    max_sends: 1
    expires: 5s
  }
  step issue"#,
            )
            .replace(
                "issue_number: 1, timeout",
                "issue_number: 1, grant: permission, execution_mode: \"suspend_wait\", suspend_timeout: 5s, timeout",
            );
        let pin = f.pin(&source, true);
        let challenge = f.requester_challenge(&pin);
        let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let doc: Value = serde_json::from_str(preimage).unwrap();
        let run = doc["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, preimage.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);
        let started = f.json(&start, 0, None);
        assert_eq!(started["status"], "waiting_decision");
        let decision = &started["pending_decisions"][0];
        assert_eq!(decision["consumer_op_id"], afl_ir::ISSUE_GRANT_OP);
        assert_eq!(decision["authority"]["all_of_groups"], json!(["reviewers"]));
        let preimage =
            fixture_jcs(&decision["choice_preimages"]["approve"]["canonical_jcs_object"]);
        let receipt = json!({
            "schema": "afl/signed-decision@3",
            "canonical_preimage_jcs": preimage,
            "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
        });

        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        let submit = ["decide", run, "--step", "permission", "--choice", "approve"];
        let interrupted = f.json(&submit, 3, Some(&receipt));
        assert!(
            interrupted["error"]
                .as_str()
                .unwrap()
                .contains("no confirmed outcome")
        );
        let expiry: i64 = db
            .query_row(
                "SELECT expires_at_ms FROM grants WHERE run_id = ?1",
                [run],
                |row| row.get(0),
            )
            .unwrap();
        let launch_recorded = || {
            db.query_row(
                "SELECT launched FROM operation_attempts WHERE run_id = ?1",
                [run],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(!launch_recorded());

        let current = now().unwrap_or_else(|error| panic!("{}", error.message));
        std::thread::sleep(Duration::from_millis(
            u64::try_from(expiry.saturating_sub(current)).unwrap_or(0) + 10,
        ));
        let done = f.json(&["resume", run], 0, None);
        assert_eq!(done["reason"], "grant_expired");
        assert_eq!(f.json(&["resume", run], 0, None), done);
        f.json(&submit, 3, Some(&receipt));
        assert!(!launch_recorded());
        let counts: (i64, i64, bool) = db.query_row(
            "SELECT (SELECT count(*) FROM decision_uses WHERE run_id = ?1),
                    (SELECT count(*) FROM grant_ledger WHERE run_id = ?1),
                    (SELECT settled FROM obligations WHERE run_id = ?1 AND obligation_name = 'cleanup_issue')",
            [run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM suspend_waits WHERE run_id = ?1",
                [run],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(phase, "timed_out");
        assert_eq!(counts, (1, 1, true));
    }

    #[test]
    fn signed_cli_suspend_wait_reopens_gateway_and_run_records() {
        use af_contracts::afl_callback;
        use afl_engine::storage::ClockEvidence;

        let f = Fixture::new();
        let utc = 1_700_000_000_000;
        write_fixture_host(&f, "afl-https-inference", None);
        f.write(
            "policy.toml",
            "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
        );
        let db_path = f.dir.path().join("gateway.sqlite");
        let mut callback_db = rusqlite::Connection::open(&db_path).unwrap();
        afl_callback::initialize(&mut callback_db).unwrap();
        let mut host: toml::Table =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        let utc_error_ms = host["execution"]["clock"]["utc_error_ms"]
            .as_integer()
            .unwrap();
        let set_clock = |boot_id: &str, boot_ms: u64, utc_upper_ms: i64| {
            let sample = ClockEvidence {
                boot_id: boot_id.into(),
                boot_ms,
                utc_upper_ms,
                utc_lower_ms: utc_upper_ms - 2 * utc_error_ms,
            };
            f.write("test-clock.json", &serde_json::to_string(&sample).unwrap());
        };
        let declaration = &mut host["execution"]["connectors"][READ];
        let operation = &mut declaration["operation"];
        operation["args_schema"]["properties"]["issue_number"] =
            toml::Value::try_from(json!({"enum":[1, 2, 4, 5]})).unwrap();
        let schema = serde_json::to_value(&operation["args_schema"]).unwrap();
        operation["args_schema_digest"] = af_connector::schema_digest(&schema).unwrap().into();
        declaration["ceiling"] =
            toml::Value::try_from(json!({"cost_microusd": 7, "tokens": 3})).unwrap();
        declaration.as_table_mut().unwrap().insert(
            "gateway".into(),
            toml::Value::try_from(json!({
                "database": db_path,
                "max_total_stored_bytes": 256 * 1024 * 1024,
                "max_clock_width_ms": 5000,
            }))
            .unwrap(),
        );
        f.write("host.toml", &toml::to_string(&host).unwrap());

        let can_launch = can_confine();
        assert!(can_launch || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        let source = READ_WORKFLOW
            .replace("repo: git.RepoSlug within policy.allowed_repos", "repo: git.RepoSlug within policy.allowed_repos, number: Int<1..5>")
            .replace("issue_number: 1, timeout: 1m", "issue_number: in.number, timeout: 10s, execution_mode: \"suspend_wait\", suspend_timeout: 5s")
            .replace("  step issue", r#"  obligation cleanup_wait(on: always) { let done = true }
  hook timeout_marker on_timeout(target: issue) for unavailable { let fired = true }
  step issue"#);
        set_clock("original-boot", 1_000_000, utc);
        let pin = f.pin(&source, true);

        for number in [1, 2, 4, 5] {
            set_clock("original-boot", 1_000_000, utc);
            if number == 1 && !can_launch {
                continue;
            }
            f.write(
                "inputs.json",
                &json!({"repo":"local/example","number":number}).to_string(),
            );
            let challenge = f.requester_challenge(&pin);
            let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
            let document: Value = serde_json::from_str(preimage).unwrap();
            let run = document["run"]["run_id"].as_str().unwrap();
            let resume = ["resume", run];
            let proof = sign(&f.starter, preimage.as_bytes());
            let start = Fixture::signed_args(&pin, &challenge, &proof);
            let lost_reply = number == 5 || !can_launch;
            let started = f.json(&start, if lost_reply { 3 } else { 0 }, None);

            let db =
                rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
            let wait = || {
                db.query_row(
                    "SELECT phase, host_wait_token, deadline_anchor_boot_ms, suspend_deadline_boot_ms,
                            deadline_anchor_utc_hi_ms, suspend_deadline_utc_hi_ms
                     FROM suspend_waits WHERE run_id = ?1",
                    [run],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                              row.get::<_, i64>(2)?, row.get::<_, Option<i64>>(3)?,
                              row.get::<_, i64>(4)?, row.get::<_, Option<i64>>(5)?)),
                ).unwrap()
            };
            let settled = || {
                db.query_row(
                    "SELECT settled FROM obligations WHERE run_id = ?1 AND obligation_name = 'cleanup_wait'",
                    [run],
                    |row| row.get::<_, bool>(0),
                ).unwrap()
            };
            let token = wait().1;
            if number == 1 {
                assert_eq!(started["outputs"]["title"], "Read-only connector answered");
            } else {
                assert!(!settled());
                if number == 5 {
                    assert_eq!(wait().0, "initiating");
                } else {
                    let parked = if lost_reply {
                        f.json(&resume, 0, None)
                    } else {
                        started
                    };
                    assert_eq!(parked["status"], "suspended_call");
                    let first = wait();
                    assert_eq!(first.0, "suspended");
                    assert!(first.3.unwrap() <= first.2);
                    assert!(first.5.unwrap() <= first.4);
                    set_clock("rolled-back-boot", 3, utc - 1);
                    assert!(
                        f.json(&resume, 3, None)["error"]
                            .as_str()
                            .unwrap()
                            .contains("boot continuity")
                    );
                    assert_eq!(wait(), first);
                    set_clock("second-boot", 4, utc + 1_000);
                    assert_eq!(f.json(&resume, 0, None), parked);
                    assert_eq!(wait(), first);
                    assert!(!settled());
                }

                let buffer_callback = |timestamp: i64| {
                    let body = serde_json::to_vec(&json!({
                        "author": APPROVER, "editors": [APPROVER], "title": "Gateway callback",
                        "requirements_ref": "artifact:sha256:9f4673dd2a46453eaa1b52b53c2ac2b52c9e6b654488a99f2af33b124d1367d4@text/markdown:4200"
                    })).unwrap();
                    // Reproduce the daemon's committed callback at the SQLite boundary.
                    // Authenticated HTTP delivery to that boundary is exercised in af-gateway.
                    assert_eq!(
                        callback_db
                            .execute(
                                "INSERT INTO buffered_callbacks (
                                callback_id, host_wait_token, h_redelivery, content_type,
                                payload, payload_sha256, signed_timestamp_ms, received_utc_ms,
                                retention_until_utc_ms
                             )
                             SELECT ?1, host_wait_token, ?1, 'application/json', ?2, ?3, ?4, ?4,
                                    retention_until_utc_ms
                             FROM wait_tokens WHERE host_wait_token = ?1",
                                rusqlite::params![token, body, digest(&body), timestamp],
                            )
                            .unwrap(),
                        1
                    );
                };
                let done = if number == 4 {
                    let deadline = wait().5.unwrap();
                    buffer_callback(deadline + 1);
                    // Both ends of the sampled UTC interval must be past the deadline.
                    set_clock("third-boot", 2, deadline + 2 * utc_error_ms + 1);
                    let done = f.json(&resume, 0, None);
                    assert_eq!(done["reason"], "suspend_wait_timeout");
                    assert_eq!(wait().0, "timed_out");
                    done
                } else {
                    let timestamp = utc + 2_000;
                    set_clock("callback-boot", 1, timestamp);
                    buffer_callback(timestamp);
                    let done = f.json(&resume, 0, None);
                    assert_eq!(done["outputs"]["title"], "Gateway callback");
                    done
                };
                assert!(settled());
                let settled_wait = wait();
                assert_eq!(f.json(&resume, 0, None), done);
                assert_eq!(wait(), settled_wait);
                if number == 4 {
                    let hook_checkpoints: i64 = db.query_row(
                        "SELECT count(*) FROM checkpoints WHERE run_id = ?1 AND frame_key LIKE '%/$hook/timeout_marker/fired'",
                        [run],
                        |row| row.get(0),
                    ).unwrap();
                    assert_eq!(hook_checkpoints, 1);
                }
            }
            assert!(settled());
            assert_eq!(
                wait().0,
                if number == 4 {
                    "timed_out"
                } else {
                    "completed"
                }
            );
            let usage = attempt(&f, run);
            assert_eq!((usage.0, usage.1, usage.2), (1, 7, 3));
            assert_eq!(usage.4.is_some(), number != 4);
            let launched: bool = db
                .query_row(
                    "SELECT launched FROM operation_attempts WHERE run_id = ?1",
                    [run],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(launched);
        }
    }

    #[test]
    fn decision_requested_hooks_wait_and_replay_without_resending() {
        let f = Fixture::new();
        write_fixture_host(&f, "afl-https-inference", None);
        let trust = fs::read_to_string(f.dir.path().join("trust.toml")).unwrap();
        let mut trust: toml::Table = toml::from_str(&trust).unwrap();
        trust.remove("root_signatures");
        trust.remove("policy_admin_signatures");
        trust["owners"].as_table_mut().unwrap().insert(
            "ci".into(),
            toml::Value::try_from([APPROVER, STARTER]).unwrap(),
        );
        f.sign_trust(&toml::to_string(&trust).unwrap());
        let pin = f.pin(
            r#"afl 1
import "@std/notify@1" as notify
workflow unavailable {
  inputs { protected: Bool, message: Text }
  limits { max_wall: 8m, max_active_wall: 4m }
  let captured = in.message
  hook ordinary on_decision_requested(target: ordinary_vote) for unavailable {
    step send = call notify.send@1(recipient: policy.reviewers, message: captured, timeout: 1m)
  }
  hook protected on_decision_requested(target: protected_vote) for unavailable {
    step send = call notify.send@1(recipient: policy.ci, message: "protected", timeout: 1m)
  }
  step gate = branch in.protected {
    true => {
      step protected_vote = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, require: [policy.ci], exclude: [run.requested_by, run.started_by], expires: 1m, bind: [])
      emit protected_vote is "yes"
    }
    else => {
      step ordinary_vote = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, exclude: [run.requested_by, run.started_by], expires: 1m, bind: [])
      emit ordinary_vote is "yes"
    }
  }
  outputs { approved: gate }
}
"#,
            true,
        );
        f.write("inputs.json", r#"{"protected":true,"message":"fixture"}"#);
        let (run, status) = local_git_cases::signed_start(&f, &pin, 0);
        let status = status.unwrap();
        assert_eq!(status["status"], "escalated");
        assert_eq!(status["reason"], "decide_unsatisfiable_escalated");
        assert_eq!(status["pending_decisions"], json!([]));
        let state = State(f.dir.path().join("state/afl"));
        let store = state.store(false).ok().unwrap();
        assert!(approval::waiting_decision(&store, &run).unwrap().is_none());
        drop(store);
        assert_eq!(f.json(&["status", &run], 0, None), status);
        assert_eq!(f.json(&["resume", &run], 0, None), status);

        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            return;
        }
        f.write("inputs.json", r#"{"protected":false,"message":"fixture"}"#);
        let (run, status) = local_git_cases::signed_start(&f, &pin, 0);
        let status = status.unwrap();
        assert_eq!(status["status"], "waiting_decision");
        let decisions = status["pending_decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), 1);
        let store = state.store(false).ok().unwrap();
        let key = approval::waiting_decision(&store, &run).unwrap().unwrap();
        assert_eq!(key.step_id, "ordinary_vote");
        let notification =
            FrameKey::new(format!("{}/$hook/ordinary/send", key.frame.as_str())).unwrap();
        assert!(store.checkpoint(&run, &notification).unwrap().is_some());
        drop(store);
        let saved = attempt(&f, &run);
        assert_eq!((saved.0, saved.1, saved.2), (1, 0, 0));
        assert_eq!(saved.4.as_deref(), Some(b"{}".as_slice()));
        assert_eq!(f.json(&["status", &run], 0, None), status);
        assert_eq!(f.json(&["resume", &run], 0, None), status);
        assert_eq!(attempt(&f, &run), saved);
    }

    #[test]
    fn signed_cli_dispatches_and_resumes_checked_local_effects() {
        let f = Fixture::new();
        let listener = configure(&f, "afl-https-inference");
        f.write("inputs.json", "{}");
        let can_confine = can_confine();
        for (source, operation) in [(LOCAL_WORKFLOW, LOCAL), (PROVIDER_WORKFLOW, PROVIDER)] {
            let pin = f.pin(source, true);
            let challenge = f.requester_challenge(&pin);
            let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
            let preimage: Value = serde_json::from_str(canonical).unwrap();
            let proof = sign(&f.starter, canonical.as_bytes());
            let run = preimage["run"]["run_id"].as_str().unwrap();
            let state = State(f.dir.path().join("state/afl"));
            let commitment = run.strip_prefix("run-exec-").unwrap();
            let saved_plan = state
                .get("execution", &format!("sha256:{commitment}"))
                .ok()
                .unwrap();
            validate(
                "cli-execution-v3",
                &serde_json::from_str(&saved_plan).unwrap(),
            );
            let start = Fixture::signed_args(&pin, &challenge, &proof);
            let service = (can_confine && operation == PROVIDER).then(|| {
                let socket = listener.try_clone().unwrap();
                std::thread::spawn(move || fixture_reply(socket, |_| Some("7".into())))
            });
            let result = if can_confine {
                Some(f.json(&start, 0, None))
            } else {
                assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
                let refusal = f.run(&start, None);
                assert_eq!(refusal.status.code(), Some(3), "{refusal:?}");
                assert!(
                    String::from_utf8_lossy(&refusal.stdout).contains("no confirmed outcome"),
                    "{refusal:?}"
                );
                None
            };
            let expected_attempt = if operation == LOCAL {
                (1, 0, 0)
            } else {
                (1, 250000, 120)
            };
            let saved = attempt(&f, run);
            assert_eq!((saved.0, saved.1, saved.2), expected_attempt);
            if let Some(result) = result {
                assert_eq!(f.json(&["resume", run], 0, None), result);
                let bytes = saved.4.as_deref().unwrap();
                if let Some(thread) = service {
                    let request = thread.join().unwrap().unwrap();
                    assert_eq!(
                        request,
                        json!({
                            "model":"fixture-model","effort":"low","max_output_tokens":12,
                            "messages":[{"role":"user","content":"fixture prompt"}],
                        })
                    );
                    assert_eq!(
                        serde_json::from_slice::<Value>(bytes).unwrap()["blockers"],
                        7
                    );
                    let decision = &result["pending_decisions"][0];
                    let signed =
                        fixture_jcs(&decision["choice_preimages"]["yes"]["canonical_jcs_object"]);
                    let receipt = json!({
                        "schema":"afl/signed-decision@3", "canonical_preimage_jcs":signed,
                        "signatures":[{"signer":APPROVER,"signature":sign(&f.approver, signed.as_bytes())}],
                    });
                    let succeeded = f.json(
                        &["decide", run, "--step", "allow", "--choice", "yes"],
                        0,
                        Some(&receipt),
                    );
                    assert_eq!(succeeded["outputs"], json!({"value":7}));
                    assert_eq!(f.json(&["resume", run], 0, None), succeeded);
                    let store = Store::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
                    let key = afl_engine::storage::DecisionKey {
                        run_id: run.into(),
                        frame: FrameKey::new("fk1:allow").unwrap(),
                        step_id: "allow".into(),
                        nonce: decision["nonce"].as_str().unwrap().into(),
                    };
                    let recorded = approval::inspect_receipt(&store, &key).unwrap().unwrap();
                    assert_eq!(serde_json::to_value(recorded).unwrap(), receipt);
                } else {
                    assert_eq!(result["outputs"], json!({"complete":true}));
                    assert_eq!(bytes, b"{}");
                }
            } else {
                assert!(saved.4.is_none());
                f.json(&["resume", run], 3, None);
            }
            assert_eq!(attempt(&f, run), saved);
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
    }

    fn pi_workflow() -> String {
        model_workflow(PROVIDER_WORKFLOW).replace(
            "provider: env.fixture",
            "provider: env.pi_kimi\n    model: \"kimi-for-coding\"",
        )
    }

    fn pi_completion() -> String {
        pi_completion_with(&json!({"blockers":7,"summary":"Pi fixture"}))
    }

    fn pi_completion_with(value: &Value) -> String {
        let chunk = |choices: Value, usage: Value| {
            format!(
                "data: {}\r\n\r\n",
                json!({
                    "id": "fixture-turn",
                    "object": "chat.completion.chunk",
                    "model": "kimi-for-coding",
                    "choices": choices,
                    "usage": usage,
                })
            )
        };
        [
            chunk(json!([{"index":0,"delta":{"role":"assistant","reasoning_content":"fixture reasoning"},
                "finish_reason":null}]), Value::Null),
            chunk(json!([{"index":0,"delta":{"content":value.to_string()},
                "finish_reason":"stop"}]), Value::Null),
            chunk(json!([]), json!({
                "prompt_tokens":36,"completion_tokens":16,"total_tokens":52,
                "prompt_cache_hit_tokens":4,"completion_tokens_details":{"reasoning_tokens":3}
            })),
            "data: [DONE]\r\n\r\n".into(),
        ].concat()
    }

    #[test]
    fn pi_native_turn_requires_final_usage_and_terminal_marker() {
        let reply = pi_completion();
        let malformed = reply.replace("\"content\":", "\"other\":");
        assert!(af_runner_pi::kimi::completed(malformed.as_bytes()).is_none());
        let (value, usage) =
            af_runner_pi::kimi::completed_with_usage(malformed.as_bytes()).unwrap();
        assert!(value.is_none());
        assert_eq!(usage.tokens(), Some(52));
        let limited = reply.replace("\"stop\"", "\"length\"");
        let (value, usage) = af_runner_pi::kimi::completed_with_usage(limited.as_bytes()).unwrap();
        assert!(value.is_none());
        assert_eq!(usage.tokens(), Some(52));
        let (value, usage) = af_runner_pi::kimi::completed(reply.as_bytes()).unwrap();
        assert_eq!(value, json!({"blockers":7,"summary":"Pi fixture"}));
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.tokens(),
                usage.cached_input()
            ),
            (36, 16, Some(52), Some(4))
        );
        for invalid in [
            reply.replace("data: [DONE]\r\n\r\n", ""),
            reply.replace("\"stop\"", "\"length\""),
            reply.replace("\"prompt_tokens\":36", "\"prompt_tokens\":null"),
            reply.replace("\"reasoning_tokens\":3", "\"reasoning_tokens\":17"),
            reply.replace(
                "\"prompt_cache_hit_tokens\":4",
                "\"prompt_cache_hit_tokens\":37",
            ),
            reply.replace("\"total_tokens\":52", "\"total_tokens\":51"),
            reply.replace("kimi-for-coding", "other-model"),
            reply.replace(
                "\"role\":\"assistant\"",
                "\"role\":\"assistant\",\"tool_calls\":[{}]",
            ),
        ] {
            assert!(
                af_runner_pi::kimi::completed(invalid.as_bytes()).is_none(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn signed_pi_route_settles_once_and_resumes() {
        signed_pi_route_case(true);
    }

    #[test]
    fn signed_pi_route_can_build_messages_from_mounts_alone() {
        signed_pi_route_case(false);
    }

    fn signed_pi_route_case(include_text: bool) {
        let f = Fixture::new();
        let listener = configure(&f, "pi-personal");
        let patch = "fixture diff";
        let patch_id = digest(patch.as_bytes());
        f.write(&format!("artifacts/{}", &patch_id[7..]), patch);
        f.write(
            "inputs.json",
            &json!({
                "diff": format!("artifact:{patch_id}@text/x-patch:{}", patch.len())
            })
            .to_string(),
        );
        let source = pi_workflow()
            .replace(
                "workflow unavailable {",
                "workflow unavailable {\n  inputs { diff: ArtifactRef }",
            )
            .replace(
                "max_tokens:",
                "mounts: { diff_patch: in.diff }, max_tokens:",
            );
        let source = if include_text {
            source
                .replace(
                    "read_only: true",
                    "read_only: true\n    role: \"Bug reviewer\"",
                )
                .replace("context: ctx)", "context: ctx, input: { focus: \"bugs\" })")
        } else {
            source.replace("include: [\"fixture prompt\"], ", "")
        };
        let pin = f.pin(&source, true);
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);

        if !can_confine() {
            assert!(
                std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                "required nested confinement is unavailable"
            );
            let failed = f.json(&start, 3, None);
            assert!(
                failed["error"]
                    .as_str()
                    .unwrap()
                    .contains("no confirmed outcome")
            );
            let saved = attempt(&f, run);
            assert_eq!(
                (saved.0, saved.1, saved.2, &saved.4),
                (1, 250000, MODEL_ATTEMPT_TOKENS as i64, &None)
            );
            f.json(&["resume", run], 3, None);
            assert_eq!(attempt(&f, run), saved);
            eprintln!(
                "AFL_PROVIDER route=pi branch=confinement_refused fixture_connections=0 attempts={} reserved_microusd={} reserved_tokens={}",
                saved.0, saved.1, saved.2
            );
        } else {
            let socket = listener.try_clone().unwrap();
            let service =
                std::thread::spawn(move || fixture_reply(socket, |_| Some(pi_completion())));
            let started = f.json(&start, 0, None);
            let mut request = service.join().unwrap().unwrap();
            let system = request["messages"].as_array_mut().unwrap().remove(0);
            assert_eq!(system["role"], "system");
            let schema = system["content"]
                .as_str()
                .unwrap()
                .strip_prefix("Return one JSON value matching this schema without Markdown: ")
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(schema).unwrap(),
                json!({
                    "type":"object","additionalProperties":false,"required":["blockers","summary"],
                    "properties":{"blockers":{"type":"integer"},"summary":{"type":"string"}}
                })
            );
            let mut messages = Vec::new();
            if include_text {
                messages.extend([
                    json!({"role": "user", "content": "Reviewer role: Bug reviewer"}),
                    json!({"role": "user", "content": "Review input: {\"focus\":\"bugs\"}"}),
                    json!({"role": "user", "content": "fixture prompt"}),
                ]);
            }
            messages.push(
                json!({"role": "user", "content": "Context artifact diff_patch:\nfixture diff"}),
            );
            assert_eq!(
                request,
                json!({
                    "model": "kimi-for-coding",
                    "reasoning_effort": "low",
                    "max_tokens": 20,
                    "stream": true,
                    "stream_options": {"include_usage": true},
                    "messages": messages
                })
            );
            let saved = attempt(&f, run);
            assert_eq!((saved.0, saved.1, saved.2), (1, 148, 52));
            assert_eq!(
                serde_json::from_slice::<Value>(saved.4.as_deref().unwrap()).unwrap(),
                json!({"blockers": 7, "summary": "Pi fixture"})
            );
            assert_eq!(f.json(&["resume", run], 0, None), started);
            assert_eq!(attempt(&f, run), saved);
            let result: Value = serde_json::from_slice(saved.4.as_deref().unwrap()).unwrap();
            eprintln!(
                "AFL_PROVIDER route=pi branch=settled fixture_connections=1 attempts={} cost_microusd={} tokens={} result={result} status={started}",
                saved.0, saved.1, saved.2
            );
        }
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn signed_pi_incompatible_resource_binding_is_refused() {
        let f = Fixture::new();
        let listener = configure(&f, "pi-personal");
        let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
        f.write(
            "host.toml",
            &host.replace("/v1/chat/completions", "/v1/responses"),
        );
        f.write("inputs.json", "{}");
        let pin = f.pin(&pi_workflow(), true);
        let failure = f.json(
            &[
                "auth-challenge",
                &pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            3,
            None,
        );
        assert!(
            failure["error"]
                .as_str()
                .unwrap()
                .contains("route or ceiling differs")
        );
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn signed_pi_soft_attempt_requires_run_budget_before_send() {
        let f = Fixture::new();
        let listener = configure(&f, "pi-personal");
        f.write("inputs.json", "{}");
        let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
        let mut configuration: toml::Value = toml::from_str(&host).unwrap();
        configuration["execution"]["run_ceiling"]["cost_microusd"] = toml::Value::Integer(240000);
        f.write("host.toml", &toml::to_string(&configuration).unwrap());
        let pin = f.pin(&pi_workflow(), true);
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);
        for (args, subject) in [(&start[..], pin.as_str()), (&["resume", run][..], run)] {
            let failed = f.json(args, 3, None);
            assert_eq!(
                failed["error"],
                format!("{subject}: AFL attempt exceeds the pinned run reservation"),
            );
        }
        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM operation_attempts WHERE run_id = ?1",
                [run],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    fn codex_completion() -> String {
        codex_completion_with(
            "fixture-model",
            json!({"blockers": 7, "summary": "Codex fixture"}),
        )
    }

    fn codex_completion_with(model: &str, result: Value) -> String {
        let event = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "service_tier": "default",
                "model": model,
                "usage": {
                    "input_tokens": 36, "input_tokens_details": {"cached_tokens": 4},
                    "output_tokens": 16, "total_tokens": 52
                },
                "output": [
                    {"type": "reasoning"},
                    {"type": "message", "role": "assistant", "status": "completed", "content": [
                        {"type": "output_text", "text": result.to_string()}
                    ]}
                ]
            }
        });
        format!(
            "event: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {event}\n\n",
            json!({"type": "response.output_text.delta", "delta": "{"})
        )
    }

    #[test]
    fn pi_harness_returns_one_confirmed_review() {
        use af_connector::protocol::{
            AgentMessage, Call, Hello, HostMessage, InferenceResponse, InferenceResult,
            InferenceUsage, read_frame, write_frame,
        };

        let hello = Hello {
            protocol: provider::pi_protocol().unwrap(),
            launch_nonce: "a".repeat(64),
        };
        let call = Call {
            operation: PROVIDER.into(),
            arguments: json!({
                "model": af_runner_pi::kimi::MODEL, "effort": "low", "max_output_tokens": 20,
                "context": {"include": ["fixture prompt"]}
            }),
            mounts: vec![],
            permits: vec!["opaque-permit".into()],
        };
        let reply = json!({"blockers": 7, "summary": "Pi fixture"});
        let mut input = Vec::new();
        write_frame(&mut input, &HostMessage::Hello(hello.clone())).unwrap();
        write_frame(&mut input, &HostMessage::Call(call)).unwrap();
        write_frame(
            &mut input,
            &HostMessage::InferenceResult(InferenceResult::Ok {
                response: InferenceResponse {
                    bytes: reply.to_string().into_bytes(),
                    usage: InferenceUsage::Observed {
                        input_tokens: 36,
                        output_tokens: 16,
                    },
                },
            }),
        )
        .unwrap();
        let mut frames = Vec::new();
        crate::lang::inference_harness(&mut input.as_slice(), &mut frames).unwrap();
        let mut frames = frames.as_slice();
        assert!(
            matches!(read_frame(&mut frames).unwrap(), AgentMessage::Hello(value) if value == hello)
        );
        let AgentMessage::Inference(request) = read_frame(&mut frames).unwrap() else {
            panic!("expected one broker inference request");
        };
        assert_eq!(request.permit, "opaque-permit");
        assert_eq!(request.request.model, af_runner_pi::kimi::MODEL);
        assert_eq!(request.request.effort, "low");
        assert_eq!(request.request.max_output_tokens, 20);
        assert!(
            matches!(read_frame(&mut frames).unwrap(), AgentMessage::Result(value) if value == reply)
        );
        assert!(frames.is_empty());
    }

    #[test]
    fn codex_harness_decodes_responses_frames() {
        use af_connector::protocol::{
            AgentMessage, Call, Hello, HostMessage, InferenceResponse, InferenceResult,
            InferenceUsage, read_frame, write_frame,
        };

        let hello = Hello {
            protocol: provider::codex_protocol().unwrap(),
            launch_nonce: "a".repeat(64),
        };
        let call = || Call {
            operation: PROVIDER.into(),
            arguments: json!({
                "model": "fixture-model", "effort": "low", "max_output_tokens": 20,
                "context": {"include": ["fixture prompt"]}
            }),
            mounts: vec![],
            permits: vec!["opaque-permit".into()],
        };
        let completion = codex_completion();
        for reply in [
            completion.as_str(),
            "data: {\"type\":\"response.failed\"}\n\n",
        ] {
            let mut input = Vec::new();
            write_frame(&mut input, &HostMessage::Hello(hello.clone())).unwrap();
            write_frame(&mut input, &HostMessage::Call(call())).unwrap();
            write_frame(
                &mut input,
                &HostMessage::InferenceResult(InferenceResult::Ok {
                    response: InferenceResponse {
                        bytes: reply.as_bytes().to_vec(),
                        usage: InferenceUsage::Observed {
                            input_tokens: 36,
                            output_tokens: 16,
                        },
                    },
                }),
            )
            .unwrap();
            let mut frames = Vec::new();
            let result = crate::lang::inference_harness(&mut input.as_slice(), &mut frames);
            let mut frames = frames.as_slice();
            assert!(
                matches!(read_frame(&mut frames).unwrap(), AgentMessage::Hello(value) if value == hello)
            );
            let AgentMessage::Inference(request) = read_frame(&mut frames).unwrap() else {
                panic!("expected one broker inference request");
            };
            assert_eq!(request.permit, "opaque-permit");
            assert_eq!(request.request.model, "fixture-model");
            assert_eq!(request.request.effort, "low");
            if reply == completion {
                result.unwrap();
                assert!(
                    matches!(read_frame(&mut frames).unwrap(), AgentMessage::Result(value)
                    if value == json!({"blockers": 7, "summary": "Codex fixture"}))
                );
            } else {
                assert!(result.is_err());
            }
            assert!(frames.is_empty());
        }
    }

    #[test]
    fn restart_restores_completed_provider_checkpoint_without_a_new_call() {
        use afl_engine::storage::EffectState;

        let f = Fixture::new();
        let listener = configure(&f, "codex-personal");
        f.write("inputs.json", "{}");
        let provider_wf = model_workflow(PROVIDER_WORKFLOW);
        let source_pin = f.pin(&provider_wf, true);
        fs::create_dir(f.dir.path().join("next")).unwrap();
        let decision = provider_wf
            .lines()
            .find(|line| line.contains("step allow"))
            .unwrap();
        f.write(
            "next/pipeline.afl",
            &provider_wf
                .replace(decision, "  let allow = response.blockers")
                .replace(
                    "outputs { value: response.blockers }",
                    "outputs { value: allow }",
                ),
        );
        f.json(&["pkg", "lock", "next/pipeline.afl"], 0, None);
        let target = f.json(
            &[
                "pin",
                "next/pipeline.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
                "--policy",
                "policy.toml",
            ],
            0,
            None,
        );
        let target_pin = target["pin_digest"].as_str().unwrap();

        let state = State(f.dir.path().join("state/afl"));
        let confined = can_confine();
        let (run, original_checkpoint) = if confined {
            let socket = listener.try_clone().unwrap();
            let service =
                std::thread::spawn(move || fixture_reply(socket, |_| Some(codex_completion())));
            let (run, _) = local_git_cases::signed_start(&f, &source_pin, 0);
            assert!(service.join().unwrap().is_some());
            let store = state.store(false).ok().unwrap();
            let effect = store.list_run_effects(&run).unwrap().pop().unwrap();
            let checkpoint = store
                .checkpoint(&run, &effect.request.frame)
                .unwrap()
                .unwrap();
            // Keep the completed receipt and recreate the crash boundary before checkpointing.
            let db = rusqlite::Connection::open(state.0.join("runs.sqlite")).unwrap();
            assert_eq!(
                db.execute(
                    "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                    rusqlite::params![run, effect.request.frame.as_str()]
                )
                .unwrap(),
                1
            );
            (run, checkpoint)
        } else {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            let (run, _) = local_git_cases::signed_start(&f, &source_pin, 3);
            let mut store = state.store(false).ok().unwrap();
            let effect = store.list_run_effects(&run).unwrap().pop().unwrap();
            assert_eq!(effect.state, EffectState::Ambiguous);
            // Exercise recovery offline from a durable, definitive fixture observation.
            store
                .record_reconciliation(
                    &effect.request,
                    &EffectState::Completed(
                        br#"{"blockers":7,"summary":"Codex fixture"}"#.to_vec(),
                    ),
                )
                .unwrap();
            (
                run,
                br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":{"blockers":7,"summary":"Codex fixture"}}}"#.to_vec(),
            )
        };
        let store = state.store(false).ok().unwrap();
        let effect = store.list_run_effects(&run).unwrap().pop().unwrap();
        assert!(matches!(effect.state, EffectState::Completed(_)));
        assert!(
            store
                .checkpoint(&run, &effect.request.frame)
                .unwrap()
                .is_none()
        );
        let saved = attempt(&f, &run);
        let args = ["restart", &run, "--pin", target_pin, "--from", "allow"];
        fs::write(state.0.join("stop-after-cutover-reconciling"), []).unwrap();
        assert_eq!(f.run(&args, None).status.code(), Some(99));
        let interrupted = store.active_migration_for_source(&run).unwrap().unwrap();
        let migrated = f.json(&args, 0, None);
        assert_eq!(migrated["migration_id"], interrupted.migration_id);
        assert_eq!(migrated["fence_epoch"], interrupted.fence_epoch + 1);
        assert_eq!(f.json(&args, 0, None), migrated);
        let target_run = migrated["target_run_id"].as_str().unwrap();
        assert_eq!(target_run, interrupted.target_run_id);
        assert_eq!(
            f.json(&["resume", target_run], 0, None)["outputs"]["value"],
            7
        );
        let rebuilt = store
            .checkpoint(&run, &effect.request.frame)
            .unwrap()
            .unwrap();
        assert_eq!(rebuilt, original_checkpoint);
        assert_eq!(
            store.checkpoint(target_run, &effect.request.frame).unwrap(),
            Some(rebuilt)
        );
        assert_eq!(attempt(&f, &run), saved);
        assert!(store.list_run_effects(target_run).unwrap().is_empty());
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn restart_preserves_wall_deadline_origin_and_run_clock_across_migrations() {
        let f = Fixture::new();
        let _listener = configure(&f, "codex-personal");
        f.write("inputs.json", "{}");
        let base_wf = r#"afl 1
workflow gated {
  limits { max_wall: 5m, max_active_wall: 3m }
  let first = 1
  step second = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1m, bind: [first])
  outputs { value: first }
}
"#;
        let source_pin = f.pin(base_wf, true);
        let state = State(f.dir.path().join("state/afl"));

        // Pin targets that widen max_wall (6m > 5m) or max_active_wall (4m > 3m).
        fs::create_dir(f.dir.path().join("wider_wall")).unwrap();
        f.write(
            "wider_wall/pipeline.afl",
            &base_wf.replace("max_wall: 5m", "max_wall: 6m"),
        );
        f.json(&["pkg", "lock", "wider_wall/pipeline.afl"], 0, None);
        let wider_wall_pin = f.json(
            &[
                "pin",
                "wider_wall/pipeline.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
                "--policy",
                "policy.toml",
            ],
            0,
            None,
        )["pin_digest"]
            .as_str()
            .unwrap()
            .to_owned();

        fs::create_dir(f.dir.path().join("wider_active")).unwrap();
        f.write(
            "wider_active/pipeline.afl",
            &base_wf.replace("max_active_wall: 3m", "max_active_wall: 4m"),
        );
        f.json(&["pkg", "lock", "wider_active/pipeline.afl"], 0, None);
        let wider_active_pin = f.json(
            &[
                "pin",
                "wider_active/pipeline.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
                "--policy",
                "policy.toml",
            ],
            0,
            None,
        )["pin_digest"]
            .as_str()
            .unwrap()
            .to_owned();

        // Pin a valid continuation keeping the same wall-time allowance.
        fs::create_dir(f.dir.path().join("next")).unwrap();
        f.write(
            "next/pipeline.afl",
            &base_wf.replace("outputs { value: first }", "outputs { value: first + 1 }"),
        );
        f.json(&["pkg", "lock", "next/pipeline.afl"], 0, None);
        let next_pin = f.json(
            &[
                "pin",
                "next/pipeline.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
                "--policy",
                "policy.toml",
            ],
            0,
            None,
        )["pin_digest"]
            .as_str()
            .unwrap()
            .to_owned();

        let (source_run, _) = local_git_cases::signed_start(&f, &source_pin, 0);

        // Widening max_wall or max_active_wall on migration must be refused.
        let err_wall = f.json(
            &[
                "restart",
                &source_run,
                "--pin",
                &wider_wall_pin,
                "--from",
                "second",
            ],
            3,
            None,
        );
        assert!(
            err_wall["error"]
                .as_str()
                .unwrap_or("")
                .contains("wall-time limit"),
            "unexpected wider_wall error: {err_wall}"
        );
        let err_active = f.json(
            &[
                "restart",
                &source_run,
                "--pin",
                &wider_active_pin,
                "--from",
                "second",
            ],
            3,
            None,
        );
        assert!(
            err_active["error"]
                .as_str()
                .unwrap_or("")
                .contains("active wall-time limit"),
            "unexpected wider_active error: {err_active}"
        );

        // Record retained run_clock evidence near the 5m (300_000ms) deadline on the source run.
        let db = rusqlite::Connection::open(state.0.join("runs.sqlite")).unwrap();
        db.execute(
            "INSERT INTO run_clocks
                (run_id, boot_id, boot_ms, elapsed_ms, utc_upper_ms,
                 anchor_boot_ms, anchor_utc_ms, last_raw_utc_ms)
             VALUES (?1, 'boot-old', 1000, 299000, 1797400000000,
                     1000, 1797400000000, 1797400000000)
             ON CONFLICT (run_id) DO UPDATE SET
                boot_id = excluded.boot_id,
                boot_ms = excluded.boot_ms,
                elapsed_ms = excluded.elapsed_ms,
                utc_upper_ms = excluded.utc_upper_ms,
                anchor_boot_ms = excluded.anchor_boot_ms,
                anchor_utc_ms = excluded.anchor_utc_ms,
                last_raw_utc_ms = excluded.last_raw_utc_ms",
            rusqlite::params![source_run],
        )
        .unwrap();

        // First migration preserves run_clock across cutover.
        let migrated_1 = f.json(
            &[
                "restart",
                &source_run,
                "--pin",
                &next_pin,
                "--from",
                "second",
            ],
            0,
            None,
        );
        let target_1 = migrated_1["target_run_id"].as_str().unwrap().to_owned();
        let (boot_1, elapsed_1, utc_1): (String, i64, i64) = db
            .query_row(
                "SELECT boot_id, elapsed_ms, utc_upper_ms FROM run_clocks WHERE run_id = ?1",
                [&target_1],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(boot_1, "boot-old");
        assert_eq!(elapsed_1, 299_000);
        assert!(utc_1 >= 1_797_400_000_000);

        // Second repeated migration preserves the same run_clock floor and boot continuity.
        let migrated_2 = f.json(
            &["restart", &target_1, "--pin", &next_pin, "--from", "second"],
            0,
            None,
        );
        let target_2 = migrated_2["target_run_id"].as_str().unwrap().to_owned();
        let (boot_2, elapsed_2, utc_2): (String, i64, i64) = db
            .query_row(
                "SELECT boot_id, elapsed_ms, utc_upper_ms FROM run_clocks WHERE run_id = ?1",
                [&target_2],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(boot_2, "boot-old");
        assert_eq!(elapsed_2, 299_000);
        assert!(utc_2 >= utc_1);
    }

    #[test]
    fn signed_codex_responses_route_settles_once_and_resumes() {
        let reply = codex_completion();
        let f = Fixture::new();
        let listener = configure(&f, "codex-personal");
        f.write("inputs.json", "{}");
        let pin = f.pin(&model_workflow(PROVIDER_WORKFLOW), true);
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);

        if !can_confine() {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            let failure = f.json(&start, 3, None);
            assert!(
                failure["error"]
                    .as_str()
                    .unwrap()
                    .contains("no confirmed outcome")
            );
            let saved = attempt(&f, run);
            assert_eq!(
                (saved.0, saved.1, saved.2, &saved.4),
                (1, 250000, MODEL_ATTEMPT_TOKENS as i64, &None)
            );
            f.json(&["resume", run], 3, None);
            assert_eq!(attempt(&f, run), saved);
            eprintln!(
                "AFL_PROVIDER route=codex branch=confinement_refused fixture_connections=0 attempts={} reserved_microusd={} reserved_tokens={}",
                saved.0, saved.1, saved.2
            );
        } else {
            let socket = listener.try_clone().unwrap();
            let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(reply)));
            let started = f.json(&start, 0, None);
            let request = service.join().unwrap().unwrap();
            assert_eq!(
                request,
                json!({
                    "model": "fixture-model",
                    "reasoning": {"effort": "low"},
                    "max_output_tokens": 20,
                    "input": [{"role": "user", "content": "fixture prompt"}],
                    "tools": [], "tool_choice": "none", "parallel_tool_calls": false,
                    "store": false, "stream": true, "service_tier": "default",
                    "text": {"format": {"type": "json_schema", "name": "afl_result", "strict": true,
                        "schema": {
                            "type": "object", "additionalProperties": false,
                            "required": ["blockers", "summary"],
                            "properties": {"blockers": {"type":"integer"}, "summary": {"type":"string"}}
                        }
                    }}
                })
            );
            let saved = attempt(&f, run);
            assert_eq!((saved.0, saved.1, saved.2), (1, 148, 52));
            assert_eq!(
                serde_json::from_slice::<Value>(saved.4.as_deref().unwrap()).unwrap(),
                json!({"blockers": 7, "summary": "Codex fixture"})
            );
            assert_eq!(f.json(&["resume", run], 0, None), started);
            let decision = &started["pending_decisions"][0];
            let signed = fixture_jcs(&decision["choice_preimages"]["yes"]["canonical_jcs_object"]);
            let receipt = json!({
                "schema":"afl/signed-decision@3", "canonical_preimage_jcs":signed,
                "signatures":[{"signer":APPROVER,"signature":sign(&f.approver, signed.as_bytes())}],
            });
            let succeeded = f.json(
                &["decide", run, "--step", "allow", "--choice", "yes"],
                0,
                Some(&receipt),
            );
            assert_eq!(succeeded["outputs"], json!({"value": 7}));
            assert_eq!(f.json(&["resume", run], 0, None), succeeded);
            assert_eq!(attempt(&f, run), saved);
            let db =
                rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM decisions WHERE run_id = ?1",
                    [run],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            let result: Value = serde_json::from_slice(saved.4.as_deref().unwrap()).unwrap();
            eprintln!(
                "AFL_PROVIDER route=codex branch=settled fixture_connections=1 attempts={} cost_microusd={} tokens={} result={result} status={succeeded}",
                saved.0, saved.1, saved.2
            );
        }
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn signed_codex_bounds_and_bills_memory_only_requests() {
        for mode in ["too-large", "accepted", "overreported"] {
            let f = Fixture::new();
            let listener = configure(&f, "codex-personal");
            f.write("inputs.json", "{}");
            let source = model_workflow(PROVIDER_WORKFLOW)
                .replace(
                    "  agent worker {",
                    r#"  memory notes : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent worker {"#,
                )
                .replace(
                    "    read_only: true",
                    "    read_only: true\n    memory: [notes]",
                )
                .replace("include: [\"fixture prompt\"]", "include: []");
            let source = if mode == "too-large" {
                // The rendered request with memory exceeds this token limit and
                // remains inside the configured 4096-byte transport limit.
                source.replace("max_tokens: 1024", "max_tokens: 100")
            } else {
                source
            };
            let pin = f.pin(&source, true);
            let challenge = f.requester_challenge(&pin);
            let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
            let preimage: Value = serde_json::from_str(canonical).unwrap();
            let run = preimage["run"]["run_id"].as_str().unwrap();
            let proof = sign(&f.starter, canonical.as_bytes());
            let start = Fixture::signed_args(&pin, &challenge, &proof);
            if mode == "too-large" || !can_confine() {
                if mode != "too-large" {
                    assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
                }
                let failed = f.json(&start, 3, None);
                let error = failed["error"].as_str().unwrap();
                if mode == "too-large" {
                    assert!(error.contains("pinned run reservation"), "{failed}");
                } else {
                    assert!(error.contains("no confirmed outcome"), "{failed}");
                }
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
                continue;
            }
            let service = std::thread::spawn(move || {
                fixture_reply(listener, |_| {
                    let reply = codex_completion();
                    Some(if mode == "overreported" {
                        reply
                            .replace("\"input_tokens\":36", "\"input_tokens\":1100")
                            .replace("\"total_tokens\":52", "\"total_tokens\":1116")
                    } else {
                        reply
                    })
                })
            });
            f.json(&start, if mode == "overreported" { 3 } else { 0 }, None);
            let request = service.join().unwrap().unwrap();
            let messages = request["input"].as_array().unwrap();
            assert_eq!(messages.len(), 1);
            assert!(
                messages[0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("Read-only memory notes (key_value, min_trust=TaskOutput)")
            );
            let saved = attempt(&f, run);
            if mode == "overreported" {
                assert_eq!(
                    (saved.0, saved.1, saved.2, saved.4),
                    (1, 250000, 1116, None)
                );
                let db =
                    rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
                let observed: String = db
                    .query_row(
                        "SELECT provider_failure_usage FROM operation_attempts WHERE run_id = ?1",
                        [run],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&observed).unwrap(),
                    json!({"cost_microusd":2276,"tokens":1116})
                );
            } else {
                assert_eq!((saved.0, saved.1, saved.2), (1, 148, 52));
            }
        }
    }

    #[test]
    fn signed_codex_interrupt_keeps_the_launched_reservation() {
        signed_interrupt(
            "codex-personal",
            &model_workflow(PROVIDER_WORKFLOW),
            "fixture-model",
        );
    }

    #[test]
    fn signed_pi_interrupt_keeps_the_launched_reservation() {
        signed_interrupt("pi-personal", &pi_workflow(), af_runner_pi::kimi::MODEL);
    }

    fn signed_interrupt(backend: &str, workflow: &str, model: &str) {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };

        if !can_confine() {
            assert!(
                std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                "required nested confinement is unavailable"
            );
            return;
        }

        let f = Fixture::new();
        let listener = configure(&f, backend);
        f.write("inputs.json", "{}");
        let pin = f.pin(workflow, true);
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let start = Fixture::signed_args(&pin, &challenge, &proof);

        let child = f.spawn(&start, false, false);
        let pid = Pid::from_raw(child.id().try_into().unwrap());
        let socket = listener.try_clone().unwrap();
        let (release, hold) = std::sync::mpsc::channel();
        let pi = backend == "pi-personal";
        let service = std::thread::spawn(move || {
            fixture_reply(socket, |stream| {
                if pi {
                    stream
                        .write_all(
                            pi_completion()
                                .split_once("data: [DONE]")
                                .unwrap()
                                .0
                                .as_bytes(),
                        )
                        .unwrap();
                }
                kill(pid, Signal::SIGTERM).unwrap();
                hold.recv_timeout(Duration::from_secs(5)).unwrap();
                None
            })
        });
        let output = child.wait_with_output().unwrap();
        release.send(()).unwrap();
        assert_eq!(service.join().unwrap().unwrap()["model"], model);
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(output.status.signal(), Some(Signal::SIGTERM as i32));
        let saved = attempt(&f, run);
        assert_eq!(
            (saved.0, saved.1, saved.2, &saved.4),
            (1, 250000, MODEL_ATTEMPT_TOKENS as i64, &None)
        );
        f.json(&["resume", run], 3, None);
        assert_eq!(attempt(&f, run), saved);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }
}

#[path = "../../../../../fixtures/afl-store/etcd_process.rs"]
mod etcd_process;

fn signed_cluster_fixture(endpoint: &str, gated: bool) -> (Fixture, String, Value, String, String) {
    let f = Fixture::new();
    let pin = if gated {
        let checksum = digest(b"fixture");
        let content = format!("artifact:{checksum}@text/plain:7");
        f.write(
            "inputs.json",
            &json!({"content": content, "checksum": checksum}).to_string(),
        );
        f.pin(DECISION, true)
    } else {
        f.write("inputs.json", r#"{"count":3}"#);
        f.pin(SIMPLE, false)
    };
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "host.toml",
        &format!(
            "{host}\n[cluster]\nprofile = \"unused-by-test\"\ntest_endpoint = {endpoint:?}\n",
        ),
    );
    let challenge = f.requester_challenge(&pin);
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, preimage.as_bytes());
    let run: Value = serde_json::from_str(preimage).unwrap();
    let run_id = run["run"]["run_id"].as_str().unwrap().to_owned();
    (f, pin, challenge, proof, run_id)
}

#[test]
fn installed_cli_lifecycle_recovers_real_etcd_root_slot_after_crash() {
    use afl_engine::cluster::{
        ClusterCoordinator, EtcdBackend, SlotLifecycle, quota, slot_lock_key,
    };

    let Some(etcd) = etcd_process::EtcdProcess::start() else {
        return;
    };
    eprintln!("installed AFL CLI real Etcd ready for crash recovery");
    let (f, pin, challenge, proof, run_id) = signed_cluster_fixture(&etcd.endpoint, false);
    let run_id = run_id.as_str();
    let args = Fixture::signed_args(&pin, &challenge, &proof);

    let mut command = f.command(&args);
    let crashed = command
        .env("AF_TEST_AFL_STOP_AFTER_DECISION", "0")
        .env("AF_TEST_AFL_CRASH_WITH_SLOT", "1")
        .output()
        .unwrap();
    assert_eq!(crashed.status.code(), Some(86), "{crashed:?}");

    let mut coord =
        ClusterCoordinator::connect_etcd(vec![etcd.endpoint.clone()], Default::default()).unwrap();
    let (before, _) = coord.read_slot(run_id, "root").unwrap();
    assert_eq!(before.state, SlotLifecycle::Active);
    let lease = coord
        .backend()
        .get(&slot_lock_key(run_id, "root").unwrap())
        .unwrap()
        .unwrap()
        .lease_id
        .unwrap();
    f.json(&["resume", run_id], 3, None);
    coord.backend_mut().revoke_lease(lease).unwrap();
    assert!(
        coord
            .release_owned_root_slot(run_id, "root", &before.fence(), "stale")
            .is_err()
    );

    let resumed = f.json(&["resume", run_id], 0, None);
    assert_eq!(resumed["status"], "succeeded");
    assert_eq!(resumed["run_id"], run_id);
    let (after, _) = coord.read_slot(run_id, "root").unwrap();
    assert_eq!(after.epoch, before.epoch + 2); // reacquire, then fenced retirement
    assert_eq!(after.state, SlotLifecycle::Completed);
    assert!(
        !quota::read_tier(coord.backend(), 0)
            .unwrap()
            .0
            .active
            .contains_key(run_id)
    );
    assert_eq!(f.json(&["resume", run_id], 0, None), resumed);
}

struct PausedClusterChild(Option<Child>);

impl Drop for PausedClusterChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn check_paused_cluster_takeover(point: &str, gated: bool) {
    use afl_engine::cluster::{ClusterCoordinator, EtcdBackend, SlotLifecycle, slot_lock_key};
    use nix::{
        sys::{
            signal::{Signal, kill},
            wait::{WaitPidFlag, WaitStatus, waitpid},
        },
        unistd::Pid,
    };
    use std::time::{Duration, Instant};

    let Some(etcd) = etcd_process::EtcdProcess::start() else {
        return;
    };
    eprintln!("installed AFL CLI real Etcd ready for {point}");
    let (f, pin, challenge, proof, run_id) = signed_cluster_fixture(&etcd.endpoint, gated);
    let mut command = f.command(&Fixture::signed_args(&pin, &challenge, &proof));
    let hold = f.dir.path().join("journal-writer-acquired");
    if point == "journal-project-writer" {
        command.env("AF_TEST_AFL_JOURNAL_HOLD", &hold);
    }
    let mut child = PausedClusterChild(Some(
        command
            .env("AF_TEST_AFL_PAUSE_CLUSTER", point)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ));
    let pid = Pid::from_raw(child.0.as_ref().unwrap().id().try_into().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED)).unwrap() {
            WaitStatus::StillAlive if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            WaitStatus::Stopped(stopped, Signal::SIGSTOP) if stopped == pid => break,
            status @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => {
                child.0.take();
                panic!("AFL fixture exited before {point}: {status:?}");
            }
            status => panic!("AFL fixture did not stop at {point}: {status:?}"),
        }
    }
    if point == "journal-project-writer" {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !hold.exists() {
            assert!(
                Instant::now() < deadline,
                "projection writer did not signal acquisition"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        db.busy_timeout(Duration::ZERO).unwrap();
        let locked = db.execute_batch("BEGIN IMMEDIATE").unwrap_err();
        assert_eq!(
            locked.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        let pending: bool = db
            .query_row(
                "SELECT pending IS NOT NULL FROM cluster_journal WHERE run_id = ?1",
                [&run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pending, "projection had settled before the fixture paused");
        fs::remove_file(&hold).unwrap();
    }
    let coord =
        ClusterCoordinator::connect_etcd(vec![etcd.endpoint.clone()], Default::default()).unwrap();
    let (before, _) = coord.read_slot(&run_id, "root").unwrap();
    assert_eq!(before.state, SlotLifecycle::Active);
    let lock = slot_lock_key(&run_id, "root").unwrap();
    assert!(
        coord
            .backend()
            .get(&lock)
            .unwrap()
            .unwrap()
            .lease_id
            .is_some()
    );
    coord
        .check_slot_fence(&run_id, "root", &before.fence())
        .unwrap();

    let head = coord.root_journal_head(&run_id).unwrap();
    assert_eq!(
        head.is_some(),
        matches!(point, "journal-published" | "journal-project-writer")
    );
    f.json(&["resume", &run_id], 3, None);

    let deadline = Instant::now() + Duration::from_secs(40);
    while coord.backend().get(&lock).unwrap().is_some() {
        assert!(
            Instant::now() < deadline,
            "Etcd did not expire the root lease"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        coord
            .check_slot_fence(&run_id, "root", &before.fence())
            .is_err()
    );

    let resumed = f.json(&["resume", &run_id], 0, None);
    let (resumed, outputs, expected_epoch, signed_receipt) = if gated {
        assert_eq!(resumed["status"], "waiting_decision");
        let decision = &resumed["pending_decisions"][0];
        let preimage = fixture_jcs(&decision["choice_preimages"]["yes"]["canonical_jcs_object"]);
        let receipt = json!({
            "schema": "afl/signed-decision@3",
            "canonical_preimage_jcs": preimage,
            "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
        });
        let settled = f.json(
            &["decide", &run_id, "--step", "allow", "--choice", "yes"],
            0,
            Some(&receipt),
        );
        (
            settled,
            json!({"complete": true}),
            before.epoch + 3,
            Some(receipt),
        )
    } else {
        (resumed, json!({"value": 4}), before.epoch + 2, None)
    };
    assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert_eq!(resumed["status"], "succeeded");
    assert_eq!(resumed["outputs"], outputs);
    let (completed, completed_revision) = coord.read_slot(&run_id, "root").unwrap();
    assert_eq!(completed.epoch, expected_epoch);
    assert_eq!(completed.state, SlotLifecycle::Completed);

    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let completed_head = coord.root_journal_head(&run_id).unwrap().unwrap();
    let verify = || {
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        for (table, expected) in [
            ("runs", 1),
            ("requester_challenges", 1),
            ("decisions", i64::from(gated)),
            ("effects", i64::from(gated)),
            ("operation_attempts", 0),
            ("decision_uses", i64::from(gated)),
        ] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, expected, "{table}");
        }
        let proofs: i64 = db
            .query_row(
                "SELECT count(*) FROM requester_challenges WHERE proof IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(proofs, 1);
        if let Some(expected) = &signed_receipt {
            let receipt: Vec<u8> = db
                .query_row("SELECT signed_receipt FROM decision_uses", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                &serde_json::from_slice::<Value>(&receipt).unwrap(),
                expected
            );
            let (state, result): (String, Vec<u8>) = db
                .query_row("SELECT state, result FROM effects", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!(state, "completed");
            assert_eq!(result, br#"{"choice":"yes"}"#);
        }
        let fixture: Vec<Vec<u8>> = db
            .prepare("SELECT checkpoint FROM checkpoints WHERE frame_key = 'fk1:cluster-publication-fixture'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        if matches!(point, "journal-published" | "journal-project-writer") {
            assert_eq!(fixture, [b"fixture transaction".to_vec()]);
        } else {
            assert!(fixture.is_empty());
        }
        let pending: i64 = db
            .query_row(
                "SELECT count(*) FROM cluster_journal WHERE pending IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0);
        let checkpoint: Vec<u8> = db
            .query_row(
                "SELECT checkpoint FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                [&run_id, terminal_frame().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let document: Value = serde_json::from_slice(&checkpoint).unwrap();
        assert_eq!(
            document,
            json!({
                "schema": TERMINAL_SCHEMA, "run_id": run_id, "pin_digest": pin,
                "status": "succeeded", "outputs": outputs
            })
        );
        let (settled, epoch, applied): (String, i64, bool) = db
            .query_row(
                "SELECT settled, epoch, applied FROM cluster_journal WHERE run_id = ?1",
                [&run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(settled, completed_head);
        assert_eq!(u64::try_from(epoch).unwrap() + 1, completed.epoch);
        assert!(applied);
        let revision: i64 = db
            .query_row("SELECT revision FROM store_identity", [], |row| row.get(0))
            .unwrap();
        let mut statement = db
            .prepare("SELECT run_id, frame_key, checkpoint FROM checkpoints ORDER BY 1, 2")
            .unwrap();
        let checkpoints = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        (revision, checkpoints)
    };
    let checkpoint = verify();
    kill(pid, Signal::SIGCONT).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
            assert_eq!(status.code(), Some(3), "stale fixture exited unexpectedly");
            break;
        }
        assert!(Instant::now() < deadline, "stale fixture did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.json(&["resume", &run_id], 0, None), resumed);
    let (after, after_revision) = coord.read_slot(&run_id, "root").unwrap();
    assert_eq!(after, completed);
    assert_eq!(after_revision, completed_revision);
    assert_eq!(
        coord.root_journal_head(&run_id).unwrap().as_deref(),
        Some(completed_head.as_str())
    );
    assert_eq!(verify(), checkpoint);
}

#[test]
fn installed_cli_lifecycle_recovers_real_etcd_root_slot_while_owner_paused() {
    check_paused_cluster_takeover("slot-open", false);
}

#[test]
fn installed_cli_lifecycle_fences_real_etcd_paused_journal_publication() {
    check_paused_cluster_takeover("journal-authorized", true);
}

#[test]
fn installed_cli_lifecycle_recovers_real_etcd_published_journal_before_projection() {
    check_paused_cluster_takeover("journal-published", false);
}

#[test]
fn installed_cli_lifecycle_recovers_real_etcd_with_projection_writer_acquired() {
    check_paused_cluster_takeover("journal-project-writer", false);
}

#[test]
fn clustered_run_refuses_to_resume_without_its_admitted_profile() {
    let f = Fixture::new();
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", r#"{"count":3}"#);
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "host.toml",
        &format!(
            "{host}\n[cluster]\nprofile = \"unused-by-test\"\ntest_endpoint = \"invalid://etcd\"\n"
        ),
    );
    let challenge = f.requester_challenge(&pin);
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, preimage.as_bytes());
    f.json(&Fixture::signed_args(&pin, &challenge, &proof), 3, None);

    f.write("host.toml", &host);
    let run: Value = serde_json::from_str(preimage).unwrap();
    let run_id = run["run"]["run_id"].as_str().unwrap();
    let output = f.run(&["resume", run_id], None);
    assert_eq!(output.status.code(), Some(3));
    let message = String::from_utf8_lossy(&output.stdout);
    assert!(
        message.contains("requires its admitted etcd cluster"),
        "{output:?}"
    );
}

#[test]
fn clustered_child_decision_respects_root_slot_ownership_and_takeover() {
    use afl_engine::cluster::{ClusterCoordinator, EtcdBackend, SlotLifecycle};

    let Some(etcd) = etcd_process::EtcdProcess::start() else {
        return;
    };
    let f = Fixture::new();
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["packages"]["@std/control@1"]["allowed_ops"] =
        toml::Value::try_from(json!(["decide", "spawn_subrun"])).unwrap();
    trust["workflows"]["gated"]["allowed_ops"] = toml::Value::try_from(json!([
        "@std/control@1.spawn_subrun@1",
        "@std/control@1.decide@1"
    ]))
    .unwrap();
    f.sign_trust(&toml::to_string(&trust).unwrap());
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write(
        "host.toml",
        &format!(
            "{host}\n[cluster]\nprofile = \"unused-by-test\"\ntest_endpoint = {:?}\n",
            etcd.endpoint
        ),
    );
    let checksum = digest(b"fixture");
    let content = format!("artifact:{checksum}@text/plain:7");
    let child_pin = f.pin_source("child/child.afl", DECISION, true);
    let parent_source = format!(
        r#"afl 1
import "@std/control@1" as control
workflow gated {{
  inputs {{ content: Artifact<text/plain>, checksum: Text }}
  limits {{ max_wall: 1m, max_active_wall: 30s, max_subrun_depth: 1 }}
  step child = call control.spawn_subrun@1(
    target: "gated",
    pin_digest: "{child_pin}",
    inputs: {{ content: in.content, checksum: in.checksum }},
    child_max_active_wall: 20s,
    child_max_wall: 40s,
    child_admission_wait: 5s,
    parent_slot_reacquire_wait: 5s
  )
  outputs {{ complete: true }}
}}
"#
    );
    f.write(
        "inputs.json",
        &json!({"content": content, "checksum": checksum}).to_string(),
    );
    let parent_pin = f.pin(&parent_source, true);
    let challenge = f.requester_challenge(&parent_pin);
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, preimage.as_bytes());
    let run: Value = serde_json::from_str(preimage).unwrap();
    let root_id = run["run"]["run_id"].as_str().unwrap().to_owned();

    let started = f.json(
        &Fixture::signed_args(&parent_pin, &challenge, &proof),
        0,
        None,
    );
    assert_eq!(started["status"], "waiting_decision");
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let child_id: String = db
        .query_row(
            "SELECT run_id FROM runs WHERE run_id != ?1",
            rusqlite::params![&root_id],
            |row| row.get(0),
        )
        .unwrap();
    let inspect = f.json(
        &["decide", &child_id, "--step", "allow", "--inspect"],
        0,
        None,
    );
    let decision_preimage =
        fixture_jcs(&inspect["choice_preimages"]["yes"]["canonical_jcs_object"]);
    let receipt = json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": decision_preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, decision_preimage.as_bytes())}],
    });

    // Acquire the root slot with a competing lease: child decision MUST be refused and leave the decision pending.
    let mut coord =
        ClusterCoordinator::connect_etcd(vec![etcd.endpoint.clone()], Default::default()).unwrap();
    let lease = coord.backend_mut().grant_lease(30).unwrap();
    let _fence = coord
        .acquire_slot(&root_id, "root", "competing-owner", 0, Some(lease))
        .unwrap();
    let head_before = coord.root_journal_head(&root_id).unwrap();
    f.json(
        &["decide", &child_id, "--step", "allow", "--choice", "yes"],
        3,
        Some(&receipt),
    );
    let uses_while_owned: i64 = db
        .query_row("SELECT count(*) FROM decision_uses", [], |row| row.get(0))
        .unwrap();
    assert_eq!(uses_while_owned, 0);

    // Revoke the competing lease: child decision MUST now succeed through the fenced root slot without retiring root.
    coord.backend_mut().revoke_lease(lease).unwrap();
    let settled = f.json(
        &["decide", &child_id, "--step", "allow", "--choice", "yes"],
        0,
        Some(&receipt),
    );
    assert_eq!(settled["status"], "succeeded");
    assert_eq!(settled["run_id"], child_id);
    let head_after_child = coord.root_journal_head(&root_id).unwrap();
    assert_ne!(head_after_child, head_before);
    let (slot_after_child, _) = coord.read_slot(&root_id, "root").unwrap();
    assert_ne!(slot_after_child.state, SlotLifecycle::Completed);

    // Resuming the root now completes the parent and retires the root slot.
    let completed = f.json(&["resume", &root_id], 0, None);
    assert_eq!(completed["status"], "succeeded");
    assert_eq!(completed["run_id"], root_id);
    let (slot_final, _) = coord.read_slot(&root_id, "root").unwrap();
    assert_eq!(slot_final.state, SlotLifecycle::Completed);
}

fn stage_7d_command(f: &Fixture, args: &[&str]) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--nocapture",
        "--format",
        "terse",
        "--exact",
        "lang::lifecycle::tests::fixture_process",
    ])
    .env("AF_TEST_AFL_ARGS", serde_json::to_string(args).unwrap())
    .env("AF_TEST_AFL_HOST_FILE", f.dir.path().join("host.toml"))
    .env("AF_TEST_AFL_STOP_AFTER_DECISION", "0")
    .env("HOME", f.dir.path())
    .env("XDG_STATE_HOME", f.dir.path().join("state"))
    .env("XDG_CONFIG_HOME", f.dir.path().join("config"))
    .env("XDG_CACHE_HOME", f.dir.path().join("cache"))
    .env("XDG_DATA_HOME", f.dir.path().join("data"))
    .env_remove("AF_AFL_OTLP_ENDPOINT")
    .current_dir(f.dir.path())
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd
}

// The offline checks and decoder qualification assert the same CLI export.
fn decode_stage_7d_batch(
    body: &str,
    decoder_python: Option<&std::ffi::OsStr>,
    store_id: &str,
) -> Vec<Value> {
    let payload: Value = if let Some(python) = decoder_python {
        let decoded = decode_with_otlp_proto(python, body);
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let mut invalid: Value = serde_json::from_str(body).unwrap();
        invalid["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["endTimeUnixNano"] =
            json!("18446744073709551616");
        let rejected = decode_with_otlp_proto(python, &invalid.to_string());
        assert_eq!(rejected.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("endTimeUnixNano"));
        serde_json::from_slice(&decoded.stdout).unwrap()
    } else {
        serde_json::from_str(body).unwrap()
    };

    let attrs = payload["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .expect("OTLP resource attributes");
    assert_eq!(attribute(attrs, "service.name"), "af");
    assert_eq!(attribute(attrs, "af.store_id"), store_id);
    assert_eq!(
        payload["resourceSpans"][0]["scopeSpans"][0]["scope"]["name"],
        "af.lang.otlp"
    );
    let decode_id = |value: &Value, bytes: usize| {
        let hex = value.as_str().unwrap();
        assert_eq!(hex.len(), bytes * 2);
        assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(hex.bytes().any(|byte| byte != b'0'));
    };
    let spans = payload["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("OTLP trace spans");
    assert!(!spans.is_empty());
    for span in spans {
        decode_id(&span["traceId"], 16);
        decode_id(&span["spanId"], 8);
        assert!(span["name"].as_str().is_some_and(|name| !name.is_empty()));
        assert_eq!(span["kind"], 1);
        let began = span["startTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let ended = span["endTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!(0 < began && began <= ended);
        if let Some(links) = span.get("links") {
            for link in links.as_array().unwrap() {
                decode_id(&link["traceId"], 16);
                decode_id(&link["spanId"], 8);
            }
        }
    }
    spans.clone()
}

fn attribute<'a>(attributes: &'a [Value], key: &str) -> &'a str {
    attributes.iter().find(|attr| attr["key"] == key).unwrap()["value"]["stringValue"]
        .as_str()
        .unwrap()
}

fn decode_with_otlp_proto(python: &std::ffi::OsStr, body: &str) -> Output {
    let root = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let script = root.join("crates/af/tests/fixtures/decode-afl-otlp.py");
    let mut child = Command::new(python)
        .arg("-I")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start AF_TEST_AFL_OTLP_PYTHON for OTLP decoder qualification");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

struct Stage7dReceiver(std::net::TcpListener);

impl Stage7dReceiver {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn endpoint(&self) -> String {
        format!("http://{}/v1/traces", self.0.local_addr().unwrap())
    }

    fn receive(&self, child: &mut Child) -> std::net::TcpStream {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.0.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline && child.try_wait().unwrap().is_none(),
                        "command exited or timed out without posting OTLP"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept OTLP: {error}"),
            }
        }
    }
}

fn stage_7d_store_id(f: &Fixture) -> String {
    af_telemetry::trace::store_id(&f.dir.path().join("state/afl/runs.sqlite")).unwrap()
}

fn stage_7d_result(bytes: &[u8]) -> Value {
    String::from_utf8_lossy(bytes)
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .expect("printed lifecycle result")
}

#[test]
fn lifecycle_start_exports_otlp_span_links_after_flushing_result() {
    use std::io::{BufRead, BufReader};

    let f = Fixture::new();
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", r#"{"count": 2}"#);
    let receiver = Stage7dReceiver::new();
    let removed_file = f.dir.path().join("telemetry.ndjson");
    let mut child = stage_7d_command(
        &f,
        &Fixture::argv(&["start", &pin, "--inputs", "inputs.json"]),
    )
    .env("AF_AFL_OTLP_FILE", &removed_file)
    .env("AF_AFL_OTLP_ENDPOINT", receiver.endpoint())
    .env("AF_TEST_AFL_NOW_MS", "1796000000000")
    .spawn()
    .unwrap();
    let mut stream = receiver.receive(&mut child);
    let body = crate::lang::otlp::read_test_request(&mut stream);

    // Read the CLI result while the receiver still holds its HTTP acknowledgement.
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let status = stdout
        .lines()
        .map(|line| line.unwrap())
        .find_map(|line| serde_json::from_str::<Value>(&line).ok())
        .expect("printed lifecycle result");
    assert_eq!(status["status"], "succeeded");
    assert!(child.try_wait().unwrap().is_none());
    let rejection = br#"{"partialSuccess":{"rejectedSpans":"1","errorMessage":"rejected a span"}}"#;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        rejection.len()
    )
    .unwrap();
    stream.write_all(rejection).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("partial success: rejected spans = 1")
    );
    assert!(!removed_file.exists());

    let spans = decode_stage_7d_batch(&body, None, &stage_7d_store_id(&f));
    let run = spans.iter().find(|span| span["name"] == "afl.run").unwrap();
    assert_eq!(run["startTimeUnixNano"], "1796000000000000000");
    assert_eq!(run["endTimeUnixNano"], "1796000000000000000");
    assert!(
        run["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|attribute| {
                attribute["key"] == "afl.run.id"
                    && attribute["value"]["stringValue"] == status["run_id"]
            })
    );
    assert!(spans.iter().any(|span| {
        span["name"] == "afl.step"
            && span["links"]
                .as_array()
                .unwrap()
                .iter()
                .any(|link| link["traceId"] == run["traceId"] && link["spanId"] == run["spanId"])
    }));
}

#[test]
fn lifecycle_exports_run_span_only_after_terminal_commit_in_another_invocation() {
    let decoder_python = std::env::var_os("AF_TEST_AFL_OTLP_PYTHON");
    let f = Fixture::new();
    let checksum = digest(b"fixture");
    let content = format!("artifact:{checksum}@text/plain:7");
    f.write(
        "inputs.json",
        &json!({"content": content, "checksum": checksum}).to_string(),
    );
    let pin = f.pin(DECISION, true);
    let receiver = Stage7dReceiver::new();

    let mut start = stage_7d_command(
        &f,
        &Fixture::argv(&["start", &pin, "--inputs", "inputs.json"]),
    )
    .env("AF_AFL_OTLP_ENDPOINT", receiver.endpoint())
    .env("AF_TEST_AFL_NOW_MS", "1796000000000")
    .spawn()
    .unwrap();
    let mut stream = receiver.receive(&mut start);
    let paused_body = crate::lang::otlp::read_test_request(&mut stream);
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
        .unwrap();
    let output = start.wait_with_output().unwrap();
    assert!(output.status.success());
    let store_id = stage_7d_store_id(&f);
    let paused_spans = decode_stage_7d_batch(&paused_body, decoder_python.as_deref(), &store_id);
    let paused = stage_7d_result(&output.stdout);
    assert_eq!(paused["status"], "waiting_decision");
    assert!(paused_spans.iter().all(|span| span["name"] != "afl.run"));
    let decision = paused_spans
        .iter()
        .find(|span| span["name"] == "afl.decision")
        .unwrap();

    let run = paused["run_id"].as_str().unwrap();
    let waiting = stage_7d_command(&f, &Fixture::argv(&["resume", run]))
        .env("AF_TEST_AFL_NOW_MS", "1796000001000")
        .output()
        .unwrap();
    assert!(waiting.status.success());
    assert_eq!(stage_7d_result(&waiting.stdout), paused);

    let child_id = stage_7d_store_subrun_evidence(&f, run, &pin);
    let preimage = fixture_jcs(
        &paused["pending_decisions"][0]["choice_preimages"]["yes"]["canonical_jcs_object"],
    );
    let receipt = json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
    });
    let mut decide = stage_7d_command(
        &f,
        &Fixture::argv(&["decide", run, "--step", "allow", "--choice", "yes"]),
    )
    .env("AF_AFL_OTLP_ENDPOINT", receiver.endpoint())
    .env("AF_TEST_AFL_NOW_MS", "1796000002000")
    .stdin(Stdio::piped())
    .spawn()
    .unwrap();
    decide
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&receipt).unwrap())
        .unwrap();
    let mut stream = receiver.receive(&mut decide);
    let body = crate::lang::otlp::read_test_request(&mut stream);
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n")
        .unwrap();
    let output = decide.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("AFL OTLP export problem"));
    let finished = stage_7d_result(&output.stdout);
    assert_eq!(finished["status"], "succeeded");
    assert_eq!(finished["run_id"], run);
    let spans = decode_stage_7d_batch(&body, decoder_python.as_deref(), &store_id);
    let root = spans.iter().find(|span| span["name"] == "afl.run").unwrap();
    assert_eq!(root["traceId"], decision["traceId"]);
    assert_eq!(root["spanId"], decision["parentSpanId"]);
    assert_eq!(root["startTimeUnixNano"], "1796000000000000000");
    assert_eq!(root["endTimeUnixNano"], "1796000002000000000");
    assert_eq!(
        root["traceId"],
        crate::lang::otlp::run_trace_id(&store_id, run)
    );
    assert_eq!(
        root["spanId"],
        crate::lang::otlp::run_span_id(&store_id, run)
    );
    let links = root["links"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    let link = &links[0];
    assert_eq!(
        link["traceId"],
        crate::lang::otlp::run_trace_id(&store_id, &child_id)
    );
    assert_eq!(
        link["spanId"],
        crate::lang::otlp::run_span_id(&store_id, &child_id)
    );
    let attributes = link["attributes"].as_array().unwrap();
    assert_eq!(
        attribute(attributes, "afl.link.relation"),
        "parent_to_subrun"
    );
    assert_eq!(attribute(attributes, "afl.subrun.id"), child_id);
    // The child was not observed reaching a terminal event.
    assert!(spans.iter().all(|span| span["name"] != "afl.subrun"));
    if decoder_python.is_some() {
        eprintln!(
            "OTLP qualification passed: decoded both CLI exports and rejected invalid timestamps"
        );
    }
}

fn stage_7d_store_subrun_evidence(f: &Fixture, run: &str, pin: &str) -> String {
    use afl_engine::storage::{ConsumerBinding, EffectKey, EffectRequest, EffectState, RunHeader};

    let mut store = Store::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let bound_id = |frame| {
        digest(format!("afl/subrun@1{run}{frame}").as_bytes())
            .strip_prefix("sha256:")
            .unwrap()
            .to_owned()
    };
    for (frame, op_id, child_id, binding) in [
        (
            "fk1:bound_child",
            "@std/control@1.spawn_subrun@1",
            bound_id("fk1:bound_child"),
            json!({"parent_run_id":run, "parent_frame":"fk1:bound_child"}),
        ),
        (
            "fk1:wrong_frame",
            "@std/control@1.spawn_subrun@1",
            bound_id("fk1:wrong_frame"),
            json!({"parent_run_id":run, "parent_frame":"fk1:other"}),
        ),
        (
            "fk1:wrong_parent",
            "@std/control@1.spawn_subrun@1",
            bound_id("fk1:wrong_parent"),
            json!({"parent_run_id":"other-parent", "parent_frame":"fk1:wrong_parent"}),
        ),
        (
            "fk1:ordinary",
            "@af/github@2.fetch_issue@2",
            "unrelated-run".to_owned(),
            json!({}),
        ),
    ] {
        store
            .record_run(
                &child_id,
                &RunHeader {
                    pin_digest: pin.into(),
                    bytes: serde_json::to_vec(&binding).unwrap(),
                },
            )
            .unwrap();
        let request = EffectRequest {
            key: EffectKey {
                authority_instance_id: "fixture".into(),
                effect_id: frame.into(),
            },
            run_id: run.into(),
            frame: FrameKey::new(frame).unwrap(),
            idempotency_key: frame.into(),
            consumer: ConsumerBinding {
                op_id: op_id.into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        assert_eq!(
            store.reserve_effect(&request).unwrap(),
            afl_engine::storage::Reservation::Send
        );
        let result = json!({"schema":"afl/subrun@1", "child_run_id":child_id});
        store
            .record_reconciliation(
                &request,
                &EffectState::Completed(serde_json::to_vec(&result).unwrap()),
            )
            .unwrap();
    }
    let child_id = bound_id("fk1:bound_child");
    let inspected = store.inspect_run(run).unwrap().unwrap();
    let [child] = inspected.subruns.as_slice() else {
        panic!("expected one bound subrun, got {:?}", inspected.subruns);
    };
    assert_eq!(child.run_id, child_id);
    assert_eq!(child.parent_frame.as_deref(), Some("fk1:bound_child"));
    child_id
}

#[test]
fn lifecycle_watch_projects_only_the_bound_subrun() {
    let f = Fixture::new();
    let checksum = digest(b"fixture");
    f.write(
        "inputs.json",
        &json!({
            "content": format!("artifact:{checksum}@text/plain:7"),
            "checksum": checksum
        })
        .to_string(),
    );
    let pin = f.pin(DECISION, true);
    let paused = f.json(&["start", &pin, "--inputs", "inputs.json"], 0, None);
    let run = paused["run_id"].as_str().unwrap();
    let child_id = stage_7d_store_subrun_evidence(&f, run, &pin);
    let watch = stage_7d_command(&f, &["lang", "watch", run, "--once"])
        .output()
        .unwrap();
    assert!(watch.status.success());
    let watch = String::from_utf8(watch.stdout).unwrap();
    assert!(watch.contains("\nStatus: waiting_decision\n"));
    assert!(watch.contains("\n[Subruns] (1 direct)\n"));
    assert!(watch.contains(&format!("{child_id} (depth=1")));
}

#[test]
fn lifecycle_watch_terminates_on_durable_denial_before_terminal_checkpoint() {
    let f = Fixture::new();
    let checksum = digest(b"fixture");
    f.write(
        "inputs.json",
        &json!({
            "content": format!("artifact:{checksum}@text/plain:7"),
            "checksum": checksum
        })
        .to_string(),
    );
    let pin = f.pin(DECISION, true);
    let paused = f.json(&["start", &pin, "--inputs", "inputs.json"], 0, None);
    let run = paused["run_id"].as_str().unwrap();
    assert_eq!(f.json(&["status", run], 0, None), paused);
    assert_eq!(
        f.json(&["watch", run], 0, None)["status"],
        "waiting_decision"
    );
    let receipt = denial_receipt(&f, &paused);
    let denied = f.run_until(
        &["decide", run, "--step", "allow", "--choice", "no"],
        Some(&receipt),
        true,
    );
    assert_eq!(denied.status.code(), Some(86));
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let set_receipt = |bytes: &[u8]| {
        assert_eq!(
            db.execute(
                "UPDATE decisions SET denial_receipt = ?2 WHERE run_id = ?1 AND frame_key = 'fk1:allow'",
                rusqlite::params![run, bytes],
            )
            .unwrap(),
            1
        );
    };
    let approval_preimage = fixture_jcs(
        &paused["pending_decisions"][0]["choice_preimages"]["yes"]["canonical_jcs_object"],
    );
    let mismatched_receipt = json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": approval_preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, approval_preimage.as_bytes())}],
    });
    set_receipt(b"{}");
    assert_denial_observation_refused(&f, run, "missing field");
    set_receipt(fixture_jcs(&mismatched_receipt).as_bytes());
    assert_denial_observation_refused(&f, run, "decision binding differs");
    set_receipt(fixture_jcs(&receipt).as_bytes());

    let set_checkpoint = |bytes: &[u8]| {
        assert_eq!(
            db.execute(
                "UPDATE checkpoints SET checkpoint = ?2 WHERE run_id = ?1 AND frame_key = 'fk1:allow'",
                rusqlite::params![run, bytes],
            )
            .unwrap(),
            1
        );
    };
    for checkpointed in [false, true] {
        if checkpointed {
            let stopped = interrupt_after_decision_checkpoint(&f, run);
            assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");
            let checkpoint: Vec<u8> = db
                .query_row(
                    "SELECT checkpoint FROM checkpoints WHERE run_id = ?1 AND frame_key = 'fk1:allow'",
                    [run],
                    |row| row.get(0),
                )
                .unwrap();
            set_checkpoint(b"{");
            assert_denial_observation_refused(&f, run, "EOF while parsing");
            let unknown_checkpoint = json!({
                "schema": "afl/structural-checkpoint@0",
                "control": {"transition": "cancelled", "value": approval::DECLINED},
            });
            set_checkpoint(&serde_json::to_vec(&unknown_checkpoint).unwrap());
            assert_denial_observation_refused(&f, run, "invalid checkpoint schema");
            set_checkpoint(&checkpoint);
        }
        let before = assert_watch_denial(
            &f,
            run,
            approval::STRUCTURAL_DECISION_OP,
            checkpointed,
            "cancelled",
        );
        let watch = stage_7d_command(&f, &["lang", "watch", run])
            .spawn()
            .unwrap();
        let output = wait_for_watch(watch);
        assert!(output.status.success());
        let human = String::from_utf8(output.stdout).unwrap();
        assert!(human.contains("\nStatus: cancelled\n"));
        assert!(human.contains("\nRun reached terminal state `cancelled`.\n"));
        assert_eq!(f.json(&["watch", run], 0, None), before);
    }
    let result = f.json(&["resume", run], 0, None);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(result["reason"], approval::DECLINED);
    set_receipt(b"{}");
    set_checkpoint(b"{");
    assert_eq!(f.json(&["status", run], 0, None), result);
    assert_eq!(f.json(&["watch", run], 0, None)["status"], "cancelled");
}

fn assert_denial_observation_refused(f: &Fixture, run: &str, reason: &str) {
    for command in ["status", "watch"] {
        let error = f.json(&[command, run], 3, None);
        assert_eq!(error["schema"], "af/error@2");
        assert!(error["error"].as_str().unwrap().contains(reason), "{error}");
    }
    let watch = stage_7d_command(f, &["lang", "watch", run])
        .spawn()
        .unwrap();
    let output = wait_for_watch(watch);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(reason),
        "{output:?}"
    );
}

fn denial_receipt(f: &Fixture, paused: &Value) -> Value {
    let preimage = fixture_jcs(
        &paused["pending_decisions"][0]["choice_preimages"]["no"]["canonical_jcs_object"],
    );
    json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, preimage.as_bytes())}],
    })
}

fn interrupt_after_decision_checkpoint(f: &Fixture, run: &str) -> Output {
    stage_7d_command(f, &Fixture::argv(&["resume", run]))
        .env("AF_TEST_AFL_INTERRUPT_AT_COMMIT", "fk1:allow")
        .output()
        .unwrap()
}

fn assert_watch_denial(
    f: &Fixture,
    run: &str,
    op_id: &str,
    checkpointed: bool,
    status: &str,
) -> Value {
    let store = Store::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let snapshot = store.inspect_run(run).unwrap().unwrap();
    let json = f.json(&["watch", run], 0, None);
    assert_eq!(json["snapshot"], serde_json::to_value(snapshot).unwrap());
    assert_watch_denial_snapshot(&json, op_id, checkpointed, status);
    let observed = f.json(&["status", run], 0, None);
    assert_eq!(observed["status"], status);
    assert_eq!(observed["pending_decisions"], serde_json::json!([]));
    assert_eq!(
        observed.get("reason").and_then(Value::as_str),
        (status == "cancelled").then_some(approval::DECLINED)
    );
    json
}

fn assert_watch_denial_snapshot(watch: &Value, op_id: &str, checkpointed: bool, status: &str) {
    assert_eq!(watch["schema"], "afl/watch@1");
    assert_eq!(watch["status"], status);
    let [decision] = watch["snapshot"]["decisions"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("expected one decision in {watch}");
    };
    assert_eq!(decision["op_id"], op_id);
    assert_eq!(decision["status"]["kind"], "denied");
    let checkpoints = watch["snapshot"]["checkpoints"].as_array().unwrap();
    assert_eq!(
        checkpoints
            .iter()
            .any(|cp| cp["frame"] == decision["frame"]),
        checkpointed
    );
    assert!(checkpoints.iter().all(|cp| cp["frame"] != TERMINAL_FRAME));
}

fn wait_for_watch(mut watch: Child) -> Output {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    while watch.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            watch.kill().unwrap();
            watch.wait().unwrap();
            panic!("watch did not exit after the run reached a terminal state");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    watch.wait_with_output().unwrap()
}

#[test]
fn lifecycle_preserves_success_when_otlp_diagnostic_stderr_is_closed() {
    let f = Fixture::new();
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", r#"{"count": 2}"#);
    let mut child = stage_7d_command(
        &f,
        &Fixture::argv(&["start", &pin, "--inputs", "inputs.json"]),
    )
    .env("AF_AFL_OTLP_ENDPOINT", "https://invalid.example/v1/traces")
    .spawn()
    .unwrap();
    drop(child.stderr.take().unwrap());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(stage_7d_result(&output.stdout)["status"], "succeeded");
}

#[test]
fn lifecycle_escapes_output_path_in_human_cli_output() {
    let f = Fixture::new();
    let path = "dev\nforged\x1b.toml";
    let output = stage_7d_command(
        &f,
        &[
            "lang",
            "trust-dev-init",
            "--unsafe-local-dev",
            "--out",
            path,
        ],
    )
    .output()
    .unwrap();
    assert!(output.status.success());
    let human = String::from_utf8(output.stdout).unwrap();
    assert!(human.contains("Created dev\\u{a}forged\\u{1b}.toml\n"));
    assert!(f.dir.path().join(path).is_file());
}

#[test]
fn stage_7d_export_refusal_preserves_result_and_watch_prints_lifecycle_lines() {
    let f = Fixture::new();
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", r#"{"count": 2}"#);
    let removed_file = f.dir.path().join("telemetry.ndjson");
    let output = stage_7d_command(
        &f,
        &Fixture::argv(&["start", &pin, "--inputs", "inputs.json"]),
    )
    .env("AF_AFL_OTLP_FILE", &removed_file)
    .env("AF_AFL_OTLP_ENDPOINT", "https://invalid.example/v1/traces")
    .output()
    .unwrap();
    assert!(
        output.status.success(),
        "start failed with {}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid OTLP export configuration"));
    assert!(!removed_file.exists());
    let text = String::from_utf8(output.stdout).unwrap();
    let status: Value = text
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap();
    assert_eq!(status["status"], "succeeded");
    let run_id = status["run_id"].as_str().unwrap();
    for args in [
        vec!["lang", "watch", run_id, "--once"],
        vec!["lang", "watch", run_id],
    ] {
        let output = stage_7d_command(&f, &args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let human = String::from_utf8(output.stdout).unwrap();
        assert!(human.contains("\nStatus: succeeded\n"));
        assert!(human.contains("\n[Barriers] (0)\n"));
        if !args.contains(&"--once") {
            assert!(human.contains("\nRun reached terminal state `succeeded`.\n"));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn grant_backed_resume_error_retains_reservation_and_subrun_executes_under_root_grant() {
    use afl_engine::subrun::derive_child_run_id;
    use std::os::unix::fs::OpenOptionsExt;

    let f = Fixture::new();
    let read_op = "@af/git@1.read_files@1";
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["packages"]["@std/control@1"]["allowed_ops"] =
        toml::Value::try_from(json!(["decide", "spawn_subrun"])).unwrap();
    trust["packages"]["@af/git@1"]["allowed_ops"] =
        toml::Value::try_from(json!(["read_files"])).unwrap();
    trust["packages"]["@af/git@1"]["allowed_effect_classes"] =
        toml::Value::try_from(json!(["read_only"])).unwrap();
    trust["workflows"]["gated"]["allowed_ops"] = toml::Value::try_from(json!([
        "@std/control@1.spawn_subrun@1",
        "@std/control@1.decide@1",
        read_op
    ]))
    .unwrap();
    trust["workflows"]["unavailable"]["allowed_ops"] =
        toml::Value::try_from(json!([read_op])).unwrap();
    f.sign_trust(&toml::to_string(&trust).unwrap());

    let ws_root = f.dir.path().join("ws");
    let patches_dir = f.dir.path().join("patches");
    fs::create_dir_all(&ws_root).unwrap();
    fs::create_dir_all(&patches_dir).unwrap();
    fs::write(ws_root.join("hello.txt"), "hello from subrun\n").unwrap();
    let ws_canon = fs::canonicalize(&ws_root).unwrap();
    let patches_canon = fs::canonicalize(&patches_dir).unwrap();
    let git_canon = fs::canonicalize("/usr/bin/git").unwrap();

    f.write(
        "env.toml",
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100500\n",
    );
    let mut host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    host.push_str(&format!(
        "\n[execution.clock]\nmax_slew_ppm = 100500\nutc_error_ms = 25\n\
         [execution.run_ceiling]\ncost_microusd = 0\ntokens = 0\n\
         [execution.local_repositories.\"local/example\"]\n\
         repository = {:?}\n\
         git = {:?}\n\
         branches = [\"main\"]\n\
         changed_paths = [\"hello.txt\"]\n\
         patch_directory = {:?}\n",
        ws_canon.to_string_lossy(),
        git_canon.to_string_lossy(),
        patches_canon.to_string_lossy(),
    ));
    f.write("host.toml", &host);
    f.write("inputs.json", "{}");

    let child_pin = f.pin_source(
        "child/child.afl",
        r#"afl 1
import "@af/git@1" as git
workflow unavailable {
  limits { max_wall: 1m, max_active_wall: 30s }
  step files = call git.read_files@1(
    paths: ["hello.txt"]
    timeout: 30s
  )
  outputs { count: files.count }
}
"#,
        false,
    );
    let parent_pin = f.pin(
        &format!(
            r#"afl 1
import "@std/control@1" as control
import "@af/git@1" as git
workflow gated {{
  limits {{ max_wall: 4m, max_active_wall: 1m, max_subrun_depth: 1 }}
  step child = call control.spawn_subrun@1(
    target: "unavailable",
    pin_digest: "{child_pin}",
    authority_ops: ["{read_op}"],
    inputs: {{}},
    child_max_active_wall: 30s,
    child_max_wall: 1m,
    child_admission_wait: 10s,
    parent_slot_reacquire_wait: 10s
  )
  step root_files = call git.read_files@1(
    paths: ["hello.txt"]
    timeout: 30s
  )
  step confirm = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1m, bind: [child.outputs_digest])
  outputs {{ id: child.child_run_id, status: child.status }}
}}
"#
        ),
        true,
    );

    let parse_harness_json = |bytes: &[u8]| -> Value {
        let text = String::from_utf8_lossy(bytes);
        let start = text
            .find('{')
            .unwrap_or_else(|| panic!("expected JSON object in output:\n{text}"));
        let end = text
            .rfind('}')
            .unwrap_or_else(|| panic!("expected JSON closing brace in output:\n{text}"));
        serde_json::from_str(&text[start..=end])
            .unwrap_or_else(|e| panic!("invalid JSON in output ({e}):\n{text}"))
    };

    // Issue a real user grant in the fixture's isolated XDG_STATE_HOME.
    let grant_out = stage_7d_command(
        &f,
        &[
            "auth",
            "grant",
            "--providers",
            "*",
            "--ttl",
            "1h",
            "--tokens",
            "100000",
            "--mode",
            "all",
            "--json",
        ],
    )
    .output()
    .unwrap();
    assert!(
        grant_out.status.success(),
        "auth grant failed: {}",
        String::from_utf8_lossy(&grant_out.stderr)
    );
    let grant_doc = parse_harness_json(&grant_out.stdout);
    let grant_id = grant_doc["grant"]["id"].as_str().unwrap().to_owned();

    // Admit the root run while subrun capacity is busy so it stays nonterminal before spawning the child.
    let challenge = f.requester_challenge(&parent_pin);
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, preimage.as_bytes());
    let binding: Value = serde_json::from_str(preimage).unwrap();
    let run_id = binding["run"]["run_id"].as_str().unwrap().to_owned();

    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(f.dir.path().join("state/afl/runs.sqlite-afl-subrun"))
        .unwrap();
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let busy = f.run(&Fixture::signed_args(&parent_pin, &challenge, &proof), None);
    assert!(!busy.status.success());

    // Bind the root run to the user grant and reserve a slot under the root run ID.
    let auth_status = || -> Value {
        let out = stage_7d_command(&f, &["auth", "status", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
        parse_harness_json(&out.stdout)
    };
    // Reserve & persist the run grant binding inside the fixture state dir.
    {
        let state = State(f.dir.path().join("state/afl"));
        let ledger_path = f.dir.path().join("state/af/auth/grants.json");
        let mut ledger: Value =
            serde_json::from_str(&fs::read_to_string(&ledger_path).unwrap()).unwrap();
        ledger["grants"][0]["reservations"] = json!([{
            "run_id": run_id,
            "reserved_tokens": 10000,
            "reserved_cost_microusd": 0,
            "created_at_ms": now().unwrap(),
            "status": "active"
        }]);
        fs::write(&ledger_path, serde_json::to_vec_pretty(&ledger).unwrap()).unwrap();
        let bound = crate::auth::BoundUserGrant {
            grant_id: grant_id.clone(),
            run_id: run_id.clone(),
            reserved_tokens: 10_000,
            reserved_cost_microusd: None,
            strict_token_ceiling: false,
            mode: crate::auth::GrantMode::All,
            providers: vec!["*".into()],
            repositories: Vec::new(),
            expires_at_ms: None,
        };
        oneshot::save_run_grant_binding(&state, &run_id, &parent_pin, &bound, None).unwrap();
    }
    assert_eq!(auth_status()["grants"][0]["active_reservations"], 1);

    // 1) Resuming while subrun capacity is still locked fails inside advance on a nonterminal run.
    //    The active grant reservation must NOT be retired or converted to unknown_usage.
    let retry_busy = stage_7d_command(&f, &["lang", "resume", &run_id, "--json"])
        .output()
        .unwrap();
    assert!(!retry_busy.status.success());
    let status_after_err = auth_status();
    assert_eq!(status_after_err["grants"][0]["active_reservations"], 1);
    assert_eq!(status_after_err["grants"][0]["runs_used"], 0);
    assert_eq!(status_after_err["grants"][0]["reserved_tokens"], 10000);

    // 2) Release the lock and resume: the child subrun calls `@af/review@1.summarize_reviews@1`
    //    and must be authorized under the root grant reservation after lineage verification.
    drop(lease);
    let waiting_out = stage_7d_command(&f, &["lang", "resume", &run_id, "--json"])
        .output()
        .unwrap();
    assert!(
        waiting_out.status.success(),
        "resume after transient error failed: {}\n{}",
        String::from_utf8_lossy(&waiting_out.stdout),
        String::from_utf8_lossy(&waiting_out.stderr),
    );
    let waiting = parse_harness_json(&waiting_out.stdout);
    assert_eq!(waiting["status"], "waiting_decision");
    assert_eq!(auth_status()["grants"][0]["active_reservations"], 1);

    // 3) Verify both root and descendant subrun attempt usage are aggregated into root grant reconciliation.
    let child_id = derive_child_run_id(&run_id, &FrameKey::new("fk1:child").unwrap()).unwrap();
    let store_path = f.dir.path().join("state/afl/runs.sqlite");
    {
        let conn = rusqlite::Connection::open(&store_path).unwrap();
        let updated_root = conn
            .execute(
                "UPDATE operation_attempts
                 SET tokens = 100, reserved_tokens = 100, cost_microusd = 3, reserved_cost_microusd = 3, usage_reported = 1
                 WHERE run_id = ?1",
                [run_id.as_str()],
            )
            .unwrap();
        assert_eq!(updated_root, 1, "expected root operation attempt row");
        let updated_child = conn
            .execute(
                "UPDATE operation_attempts
                 SET tokens = 321, reserved_tokens = 321, cost_microusd = 7, reserved_cost_microusd = 7, usage_reported = 1
                 WHERE run_id = ?1",
                [child_id.as_str()],
            )
            .unwrap();
        assert_eq!(
            updated_child, 1,
            "expected child subrun operation attempt row"
        );
    }
    let queried = oneshot::query_run_usage(&store_path, &run_id).unwrap();
    assert!(!queried.unknown_usage);
    assert_eq!(queried.trace.tokens, 421);
    assert_eq!(queried.trace.cost_microusd, 10);

    // 4) Decide to completion; root reconciliation settles the grant with root + descendant usage.
    let decision_preimage = fixture_jcs(
        &waiting["pending_decisions"][0]["choice_preimages"]["yes"]["canonical_jcs_object"],
    );
    let receipt = json!({
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": decision_preimage,
        "signatures": [{"signer": APPROVER, "signature": sign(&f.approver, decision_preimage.as_bytes())}],
    });
    let done = f.json(
        &["decide", &run_id, "--step", "confirm", "--choice", "yes"],
        0,
        Some(&receipt),
    );
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["outputs"]["id"], child_id);
    let final_status = auth_status();
    assert_eq!(final_status["grants"][0]["active_reservations"], 0);
    assert_eq!(final_status["grants"][0]["runs_used"], 1);
    assert_eq!(final_status["grants"][0]["tokens_used"], 421);
    assert_eq!(final_status["grants"][0]["cost_microusd_used"], 10);
}

#[test]
fn status_revise_state_reports_committed_epochs_and_last_state_after_exhaustion() {
    let f = Fixture::new();
    let workflow = r#"afl 1
workflow simple {
  inputs { start: Int<0..10>, stop_at: Int<0..10> }
  step refine = revise(
    initial: { round: in.start, score: in.start * 10 },
    max_iterations: 2,
    on_exhaust: emit_state
  ) state {
    let next_round = state.round + 1
    let next_score = state.score + 5
    branch (next_round >= in.stop_at) {
      true => { break { round: next_round, score: next_score } }
      else => { continue { round: next_round, score: next_score } }
    }
  }
  require refine.round >= in.stop_at else escalate("revise bound exhausted")
  outputs { result: refine }
}
"#;
    let pin = f.pin(workflow, false);

    // 1. Exhausted revise loop (stop_at = 5 > max_iterations = 2): status is escalated,
    //    default `status` omits `revise_states`, and `status --revise-state` surfaces
    //    both committed epochs (0 and 1) plus the exact last_committed_state payload.
    f.write("inputs.json", r#"{"start": 0, "stop_at": 5}"#);
    let challenge = f.requester_challenge(&pin);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, canonical.as_bytes());
    let started = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 0, None);
    let run_id = started["run_id"].as_str().unwrap().to_owned();
    assert_eq!(started["status"], "escalated");

    let plain = f.json(&["status", &run_id], 0, None);
    validate("status-v1", &plain);
    assert!(plain.get("revise_states").is_none());

    let inspected = f.json(&["status", &run_id, "--revise-state"], 0, None);
    validate("status-v1", &inspected);
    let loops = inspected["revise_states"].as_array().unwrap();
    assert_eq!(loops.len(), 1, "{inspected}");
    assert_eq!(loops[0]["loop_frame"], "fk1:refine");
    assert_eq!(loops[0]["committed_epochs"], 2);
    assert_eq!(loops[0]["last_epoch"], 1);
    assert_eq!(
        loops[0]["last_committed_state"],
        json!({"round": 2, "score": 10})
    );
    let epochs = loops[0]["epochs"].as_array().unwrap();
    assert_eq!(epochs.len(), 2);
    assert_eq!(epochs[0]["epoch"], 0);
    assert_eq!(epochs[0]["outcome"], "continue");
    assert_eq!(epochs[0]["transition_frame"], "fk1:refine@0/$exit");
    assert_eq!(epochs[0]["state"], json!({"round": 1, "score": 5}));
    assert_eq!(epochs[1]["epoch"], 1);
    assert_eq!(epochs[1]["outcome"], "continue");
    assert_eq!(epochs[1]["transition_frame"], "fk1:refine@1/$exit");
    assert_eq!(epochs[1]["state"], json!({"round": 2, "score": 10}));

    // Closed schema checks on `schemas/afl-status-v1.json` for `revise_states`.
    let status_schema = validator("status-v1");
    let mut bad_extra_loop = inspected.clone();
    bad_extra_loop["revise_states"][0]["unexpected"] = json!(true);
    assert!(!status_schema.is_valid(&bad_extra_loop));
    let mut bad_extra_epoch = inspected.clone();
    bad_extra_epoch["revise_states"][0]["epochs"][0]["unexpected"] = json!(true);
    assert!(!status_schema.is_valid(&bad_extra_epoch));
    let mut bad_outcome = inspected.clone();
    bad_outcome["revise_states"][0]["epochs"][0]["outcome"] = json!("bogus");
    assert!(!status_schema.is_valid(&bad_outcome));

    // 2. Converged revise loop (stop_at = 2 breaks on epoch 1): completed=true & final_value set.
    f.write("inputs.json", r#"{"start": 0, "stop_at": 2}"#);
    let challenge2 = f.requester_challenge(&pin);
    let canonical2 = challenge2["canonical_preimage_jcs"].as_str().unwrap();
    let proof2 = sign(&f.starter, canonical2.as_bytes());
    let started2 = f.json(&Fixture::signed_args(&pin, &challenge2, &proof2), 0, None);
    let run_id2 = started2["run_id"].as_str().unwrap().to_owned();
    assert_eq!(started2["status"], "succeeded");
    let inspected2 = f.json(&["status", &run_id2, "--revise-state"], 0, None);
    validate("status-v1", &inspected2);
    let loops2 = inspected2["revise_states"].as_array().unwrap();
    assert_eq!(loops2.len(), 1, "{inspected2}");
    assert_eq!(loops2[0]["completed"], true);
    assert_eq!(loops2[0]["final_value"], json!({"round": 2, "score": 10}));
    assert_eq!(
        loops2[0]["last_committed_state"],
        json!({"round": 2, "score": 10})
    );
    assert_eq!(loops2[0]["epochs"][1]["outcome"], "break");
    assert_eq!(
        loops2[0]["epochs"][1]["transition_frame"],
        "fk1:refine@1/$exit"
    );
}

#[test]
fn status_revise_state_handles_decision_wait_concurrent_snapshot_readonly_wal_zero_iter_folds_and_aux_checkpoints()
 {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let gated_revise = r#"afl 1
workflow gated {
  inputs { start: Int<0..5>, stop_at: Int<1..5> }
  limits { max_wall: 4h, max_active_wall: 1h }
  step refine = revise(
    initial: { round: in.start },
    max_iterations: 3,
    on_exhaust: emit_state
  ) state {
    let next_round = state.round + 1
    step approve = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1h)
    branch (next_round >= in.stop_at) {
      true => { break { round: next_round } }
      else => { continue { round: next_round } }
    }
  }
  outputs { result: refine }
}
"#;
    let pin = f.pin(gated_revise, true);
    f.write("inputs.json", r#"{"start": 0, "stop_at": 2}"#);
    let challenge = f.requester_challenge(&pin);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let proof = sign(&f.starter, canonical.as_bytes());
    let started = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 0, None);
    let run_id = started["run_id"].as_str().unwrap().to_owned();
    assert_eq!(started["status"], "waiting_decision");

    // 1. At decision wait inside epoch 0: `next_round` is checkpointed as in-progress evidence,
    //    `committed_epochs` MUST be 0, and `last_epoch` MUST be absent (not 0).
    let waiting0 = f.json(&["status", &run_id, "--revise-state"], 0, None);
    validate("status-v1", &waiting0);
    assert_eq!(waiting0["status"], "waiting_decision");
    assert_eq!(waiting0["pending_decisions"].as_array().unwrap().len(), 1);
    let loop0 = &waiting0["revise_states"][0];
    assert_eq!(loop0["loop_frame"], "fk1:refine");
    assert_eq!(loop0["committed_epochs"], 0);
    assert!(loop0.get("last_epoch").is_none(), "{loop0}");
    assert_eq!(loop0["completed"], false);
    assert!(loop0.get("last_committed_state").is_none(), "{loop0}");
    assert_eq!(loop0["epochs"].as_array().unwrap().len(), 1);
    assert_eq!(loop0["epochs"][0]["epoch"], 0);
    assert_eq!(loop0["epochs"][0]["outcome"], "in_progress");
    assert_eq!(loop0["epochs"][0]["step_outputs"]["next_round"], 1);

    // 2. Approve epoch 0 -> advances into epoch 1 decision wait:
    //    epoch 0 is committed (`continue`, state {round: 1}), epoch 1 is `in_progress` with
    //    `next_round: 2`, and `committed_epochs == 1`, `last_epoch == 0`.
    let sign_yes = |decision: &Value| {
        let preimage = fixture_jcs(&decision["choice_preimages"]["yes"]["canonical_jcs_object"]);
        json!({
            "schema": "afl/signed-decision@3",
            "canonical_preimage_jcs": preimage,
            "signatures": [{
                "signer": APPROVER,
                "signature": sign(&f.approver, preimage.as_bytes()),
            }],
        })
    };
    let d0 = &waiting0["pending_decisions"][0];
    let receipt0 = sign_yes(d0);
    let after0 = f.json(
        &[
            "decide",
            &run_id,
            "--step",
            "refine/approve",
            "--choice",
            "yes",
        ],
        0,
        Some(&receipt0),
    );
    assert_eq!(after0["status"], "waiting_decision");
    let waiting1 = f.json(&["status", &run_id, "--revise-state"], 0, None);
    validate("status-v1", &waiting1);
    let loop1 = &waiting1["revise_states"][0];
    assert_eq!(loop1["committed_epochs"], 1);
    assert_eq!(loop1["last_epoch"], 0);
    assert_eq!(loop1["completed"], false);
    assert_eq!(loop1["last_committed_state"], json!({"round": 1}));
    assert_eq!(loop1["epochs"].as_array().unwrap().len(), 2);
    assert_eq!(loop1["epochs"][0]["outcome"], "continue");
    assert_eq!(loop1["epochs"][0]["state"], json!({"round": 1}));
    assert_eq!(loop1["epochs"][1]["outcome"], "in_progress");
    assert_eq!(loop1["epochs"][1]["step_outputs"]["next_round"], 2);

    // 3. Concurrent advancement single-snapshot regression:
    //    Start `observe_in_store` on a live Store handle while the run is waiting at epoch 1's
    //    decision; INSIDE the open read transaction callback, concurrently consume the decision
    //    and complete the loop in a subprocess! The single-snapshot projection MUST NOT mix
    //    `waiting_decision` with `completed: true`.
    let d1 = waiting1["pending_decisions"][0].clone();
    let receipt1 = sign_yes(&d1);
    let state_dir = f.dir.path().join("state/afl");
    let state = State(state_dir.clone());
    let reader = state.store(false).ok().unwrap();
    let observed = observe_in_store(&state, &reader, &run_id, true, || {
        let completed = f.json(
            &[
                "decide",
                &run_id,
                "--step",
                "refine/approve",
                "--choice",
                "yes",
            ],
            0,
            Some(&receipt1),
        );
        assert_eq!(completed["status"], "succeeded");
    })
    .ok()
    .unwrap();
    let observed_json = serde_json::to_value(observed.as_status()).unwrap();
    validate("status-v1", &observed_json);
    assert_eq!(observed_json["status"], "waiting_decision");
    assert_eq!(
        observed_json["pending_decisions"].as_array().unwrap().len(),
        1
    );
    assert_eq!(observed_json["revise_states"][0]["completed"], false);
    assert_eq!(observed_json["revise_states"][0]["committed_epochs"], 1);
    drop(reader);

    // Now the Store reflects the completed run cleanly.
    let done = f.json(&["status", &run_id, "--revise-state"], 0, None);
    validate("status-v1", &done);
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["revise_states"][0]["completed"], true);
    assert_eq!(done["revise_states"][0]["committed_epochs"], 2);
    assert_eq!(done["revise_states"][0]["last_epoch"], 1);

    // 4. Read-only Store + uncheckpointed WAL preservation:
    //    Simulate an interrupted writer with committed frames only in `runs.sqlite-wal`
    //    (using an active `Store::open` writer that hasn't checkpointed yet, copied into a
    //    fresh cold read-only Store dir with `0400` files & `0500` dir).
    {
        let f_wal = Fixture::new();
        let wal_pin = f_wal.pin(gated_revise, true);
        f_wal.write("inputs.json", r#"{"start": 0, "stop_at": 2}"#);
        let ch = f_wal.requester_challenge(&wal_pin);
        let can = ch["canonical_preimage_jcs"].as_str().unwrap();
        let prf = sign(&f_wal.starter, can.as_bytes());
        let mut interrupt = f_wal.command(&Fixture::signed_args(&wal_pin, &ch, &prf));
        interrupt.env("AF_TEST_AFL_INTERRUPT_AT_COMMIT", "fk1:refine@0/next_round");
        let out = interrupt.output().unwrap();
        assert_eq!(out.status.code(), Some(86), "{out:?}");

        let wal_state_dir = f_wal.dir.path().join("state/afl");
        let db_path = wal_state_dir.join("runs.sqlite");
        let wal_file = wal_state_dir.join("runs.sqlite-wal");
        assert!(
            wal_file.exists() && fs::metadata(&wal_file).unwrap().len() > 0,
            "interrupted writer must leave uncheckpointed WAL frames"
        );
        let preimage: Value = serde_json::from_str(can).unwrap();
        let wal_run_id = preimage["run"]["run_id"].as_str().unwrap().to_owned();

        let db_before = fs::read(&db_path).unwrap();
        let wal_before = fs::read(&wal_file).unwrap();
        let shm_file = wal_state_dir.join("runs.sqlite-shm");
        let had_shm = shm_file.exists();

        if !nix::unistd::geteuid().is_root() {
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o400)).unwrap();
            fs::set_permissions(&wal_file, fs::Permissions::from_mode(0o400)).unwrap();
            if had_shm {
                fs::set_permissions(&shm_file, fs::Permissions::from_mode(0o400)).unwrap();
            }
            fs::set_permissions(&wal_state_dir, fs::Permissions::from_mode(0o500)).unwrap();
        }

        let ro_status = f_wal.json(&["status", &wal_run_id, "--revise-state"], 0, None);
        validate("status-v1", &ro_status);
        assert_eq!(ro_status["status"], "running");
        assert_eq!(ro_status["revise_states"][0]["loop_frame"], "fk1:refine");
        assert_eq!(ro_status["revise_states"][0]["committed_epochs"], 0);
        assert!(ro_status["revise_states"][0].get("last_epoch").is_none());
        assert_eq!(
            ro_status["revise_states"][0]["epochs"][0]["outcome"],
            "in_progress"
        );
        assert_eq!(
            ro_status["revise_states"][0]["epochs"][0]["step_outputs"]["next_round"],
            1
        );

        if !nix::unistd::geteuid().is_root() {
            fs::set_permissions(&wal_state_dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&wal_file, fs::Permissions::from_mode(0o600)).unwrap();
            if had_shm {
                fs::set_permissions(&shm_file, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        assert_eq!(
            fs::read(&db_path).unwrap(),
            db_before,
            "read-only status must not checkpoint WAL into main DB"
        );
        assert_eq!(
            fs::read(&wal_file).unwrap(),
            wal_before,
            "read-only status must preserve WAL bytes"
        );
        assert_eq!(
            shm_file.exists(),
            had_shm,
            "read-only status must not create or delete -shm"
        );
    }

    // 5. Zero-iteration revise + empty/nonempty sequential `for` fold + publication gate checkpoint
    //    + fail-closed corrupt structural checkpoint.
    let zero_and_fold = r#"afl 1
workflow simple {
  inputs { items: List<Text> }
  step zero = revise(
    initial: { round: 0, tag: "init" },
    max_iterations: 0,
    on_exhaust: emit_state
  ) state {
    break { round: state.round + 1, tag: "never" }
  }
  step joined = for item in in.items acc acc_val: Text = "" with (max_items: 4) {
    emit acc_val + item + ";"
  }
  outputs { zero: zero, joined: joined }
}
"#;
    let zpin = f.pin(zero_and_fold, false);
    f.write("inputs.json", r#"{"items": ["a", "b"]}"#);
    let ch_z = f.requester_challenge(&zpin);
    let can_z = ch_z["canonical_preimage_jcs"].as_str().unwrap();
    let prf_z = sign(&f.starter, can_z.as_bytes());
    let z_started = f.json(&Fixture::signed_args(&zpin, &ch_z, &prf_z), 0, None);
    let z_run = z_started["run_id"].as_str().unwrap().to_owned();
    assert_eq!(z_started["status"], "succeeded");

    // Inject a valid `fk1:review-publication/...` GateEvidence checkpoint into this run's Store
    // and assert `--revise-state` tolerates it while projecting zero-iteration revise & for-fold.
    let gate_frame =
        afl_engine::publication::GateEvidence::review_frame(&FrameKey::new("fk1:goal").unwrap())
            .unwrap();
    let gate = afl_engine::publication::GateEvidence {
        schema: "afl/publication-gate@1".into(),
        commit_sha: "1111111111111111111111111111111111111111".into(),
        diff_digest: format!("sha256:{}", "a".repeat(64)),
        checks: std::collections::BTreeMap::from([(
            "cargo-test".into(),
            afl_engine::publication::Check {
                passed: true,
                receipt_digest: format!("sha256:{}", "b".repeat(64)),
            },
        )]),
        review_digest: format!("sha256:{}", "c".repeat(64)),
        evaluation_digest: format!("sha256:{}", "d".repeat(64)),
    };
    {
        let mut s = State(f.dir.path().join("state/afl"))
            .store(false)
            .ok()
            .unwrap();
        gate.record(&mut s, &z_run, &gate_frame).unwrap();
    }

    let z_status = f.json(&["status", &z_run, "--revise-state"], 0, None);
    validate("status-v1", &z_status);
    let z_loops = z_status["revise_states"].as_array().unwrap();
    assert_eq!(z_loops.len(), 2, "{z_status}");
    let joined_loop = z_loops
        .iter()
        .find(|l| l["loop_frame"] == "fk1:joined")
        .unwrap();
    assert_eq!(joined_loop["completed"], true);
    assert_eq!(joined_loop["committed_epochs"], 2);
    assert_eq!(joined_loop["last_epoch"], 1);
    assert_eq!(joined_loop["final_value"], "a;b;");
    assert_eq!(joined_loop["last_committed_state"], "a;b;");
    assert_eq!(joined_loop["epochs"][0]["outcome"], "emit");
    assert_eq!(joined_loop["epochs"][0]["state"], "a;");
    assert_eq!(joined_loop["epochs"][1]["outcome"], "emit");
    assert_eq!(joined_loop["epochs"][1]["state"], "a;b;");

    let zero_loop = z_loops
        .iter()
        .find(|l| l["loop_frame"] == "fk1:zero")
        .unwrap();
    assert_eq!(zero_loop["completed"], true);
    assert_eq!(zero_loop["committed_epochs"], 0);
    assert!(zero_loop.get("last_epoch").is_none());
    assert_eq!(zero_loop["final_value"], json!({"round": 0, "tag": "init"}));
    assert_eq!(
        zero_loop["last_committed_state"],
        json!({"round": 0, "tag": "init"})
    );
    assert_eq!(zero_loop["epochs"], json!([]));

    // Corrupt a structural checkpoint (`fk1:$outputs`) -> `--revise-state` must refuse fail-closed.
    {
        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        db.execute(
            "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = 'fk1:$outputs'",
            (b"{corrupt".as_slice(), &z_run),
        )
        .unwrap();
    }
    let corrupt_out = f.run(&["status", &z_run, "--revise-state"], None);
    assert_eq!(corrupt_out.status.code(), Some(3), "{corrupt_out:?}");
}

#[test]
fn host_load_merges_repositories_d_drop_ins_and_refuses_host_admission_shadowing() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let repos_dir = f.dir.path().join("repositories.d");
    fs::create_dir(&repos_dir).unwrap();
    fs::set_permissions(&repos_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let dropin = repos_dir.join("dropin-example.toml");
    fs::write(
        &dropin,
        format!(
            r#"schema = "af/repository-profile@1"
slug = "local/dropin"
repository = "{}"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
            f.dir.path().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&dropin, fs::Permissions::from_mode(0o644)).unwrap();

    // Verify Host::load via subprocess test hook merges drop-in repos cleanly when slug is unique,
    // and fails closed when a drop-in collides with [execution.local_repositories] in host.toml.
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host.as_table_mut().unwrap().insert(
        "execution".into(),
        toml::Value::try_from(json!({
            "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
            "run_ceiling": {"cost_microusd": 0, "tokens": 1000},
            "local_repositories": {
                "local/example": {
                    "repository": f.dir.path(),
                    "git": "/usr/bin/git",
                    "branches": ["main"],
                    "changed_paths": ["src/"]
                }
            }
        }))
        .unwrap(),
    );
    f.write("host.toml", &toml::to_string(&host).unwrap());

    // Unique slug succeeds during `af lang pin`.
    let mut pin_ok = Command::new(std::env::current_exe().unwrap());
    pin_ok
        .args([
            "--exact",
            "lang::lifecycle::tests::fixture_process",
            "--nocapture",
        ])
        .current_dir(f.dir.path())
        .env("XDG_STATE_HOME", f.dir.path().join("state"))
        .env("AF_TEST_AFL_HOST_FILE", f.dir.path().join("host.toml"))
        .env("AF_TEST_AFL_REPOSITORIES_DIR", &repos_dir)
        .env(
            "AF_TEST_AFL_ARGS",
            serde_json::to_string(&[
                "lang",
                "pin",
                "simple.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
                "--json",
            ])
            .unwrap(),
        );
    f.write("simple.afl", SIMPLE);
    f.json(&["pkg", "lock", "simple.afl"], 0, None);
    let ok_out = pin_ok.output().unwrap();
    assert!(
        ok_out.status.success(),
        "expected unique drop-in slug to load cleanly: {}",
        String::from_utf8_lossy(&ok_out.stdout)
    );

    // Conflicting slug ("local/example") in repositories.d is refused fail-closed.
    let conflict = repos_dir.join("shadow-example.toml");
    fs::write(
        &conflict,
        format!(
            r#"schema = "af/repository-profile@1"
slug = "local/example"
repository = "{}"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
            f.dir.path().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&conflict, fs::Permissions::from_mode(0o644)).unwrap();

    let mut pin_conflict = Command::new(std::env::current_exe().unwrap());
    pin_conflict
        .args([
            "--exact",
            "lang::lifecycle::tests::fixture_process",
            "--nocapture",
        ])
        .current_dir(f.dir.path())
        .env("XDG_STATE_HOME", f.dir.path().join("state"))
        .env("AF_TEST_AFL_HOST_FILE", f.dir.path().join("host.toml"))
        .env("AF_TEST_AFL_REPOSITORIES_DIR", &repos_dir)
        .env(
            "AF_TEST_AFL_ARGS",
            serde_json::to_string(&[
                "lang",
                "pin",
                "simple.afl",
                "--env",
                "env.toml",
                "--trust",
                "trust.toml",
                "--json",
            ])
            .unwrap(),
        );
    let bad_out = pin_conflict.output().unwrap();
    assert_eq!(bad_out.status.code(), Some(3));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&bad_out.stdout),
        String::from_utf8_lossy(&bad_out.stderr)
    );
    assert!(
        combined.contains("conflicts with existing [execution.local_repositories]"),
        "expected conflict diagnostic, got: {combined}"
    );
}

#[test]
fn repositories_d_drop_in_pins_local_git_adapter_digest_and_refuses_mutation() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let repo_path = f.dir.path().join("dropin-git-repo");
    fs::create_dir(&repo_path).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("/usr/bin/git")
            .current_dir(&repo_path)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "AFL test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z")
            .env("GIT_COMMITTER_NAME", "AFL test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    git(&["init", "-q", "-b", "main", "--template="]);
    fs::write(repo_path.join("answer"), b"before\n").unwrap();
    git(&["add", "answer"]);
    git(&["commit", "-qm", "initial"]);

    // Configure host admission WITHOUT any `[execution.local_repositories]` entry so the
    // local Git adapter comes exclusively from `repositories.d`.
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host.as_table_mut().unwrap().insert(
        "execution".into(),
        toml::Value::try_from(json!({
            "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
            "run_ceiling": {"cost_microusd": 0, "tokens": 0},
        }))
        .unwrap(),
    );
    f.write("host.toml", &toml::to_string(&host).unwrap());

    let trust_body = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."{STARTER}"]
pubkey = "{}"
[principals."{APPROVER}"]
pubkey = "{}"
[owners]
reviewers = ["{APPROVER}"]

[packages."@af/git@1"]
allowed_ops = ["checkout_worktree", "release_worktree"]
allowed_effect_classes = ["read_only", "reconcilable_mutation", "cas_mutation"]
allowed_attestations = ["observation"]

[workflows.dropin_git_fixture]
repositories = ["local/example"]
allowed_ops = ["@af/git@1.checkout_worktree@1", "@af/git@1.release_worktree@1"]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
        public(&f.starter),
        public(&f.approver)
    );
    f.sign_trust(&trust_body);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );

    let repos_dir = f.dir.path().join("repositories.d");
    fs::create_dir(&repos_dir).unwrap();
    fs::set_permissions(&repos_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let dropin_path = repos_dir.join("01-local-example.toml");
    let write_dropin = |changed_path: &str| {
        let body = toml::to_string(&json!({
            "schema": "af/repository-profile@1",
            "slug": "local/example",
            "repository": repo_path.canonicalize().unwrap(),
            "git": fs::canonicalize("/usr/bin/git").unwrap(),
            "branches": ["main"],
            "changed_paths": [changed_path],
        }))
        .unwrap();
        fs::write(&dropin_path, body).unwrap();
        fs::set_permissions(&dropin_path, fs::Permissions::from_mode(0o644)).unwrap();
    };
    write_dropin("answer");

    let run_with_dropin = |args: &[&str], code: i32| -> Value {
        let out = f
            .command(args)
            .env("AF_TEST_AFL_REPOSITORIES_DIR", &repos_dir)
            .output()
            .unwrap();
        Fixture::json_output(args, code, out)
    };

    let source = r#"afl 1
import "@af/git@1" as git
workflow dropin_git_fixture {
  inputs { repo: git.RepoSlug within policy.allowed_repos, base_branch: git.Branch }
  limits { max_wall: 5m, max_active_wall: 4m }
  step base = call git.checkout_worktree@1(repo: in.repo, branch: in.base_branch, issue_number: 1, timeout: 30s)
  cleanup(on: always) {
    step release = call git.release_worktree@1(worktree_ref: base.worktree_ref, timeout: 30s)
  }
  outputs { branch: in.base_branch, checkout: base }
}
"#;
    f.write("dropin_git_fixture.afl", source);
    f.json(&["pkg", "lock", "dropin_git_fixture.afl"], 0, None);
    let pin_doc = run_with_dropin(
        &[
            "pin",
            "dropin_git_fixture.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
            "--policy",
            "policy.toml",
        ],
        0,
    );
    let pin = pin_doc["pin_digest"].as_str().unwrap().to_owned();
    f.write(
        "inputs.json",
        r#"{"repo": "local/example", "base_branch": "main"}"#,
    );

    // 1. Signed execution backed exclusively by the `repositories.d` drop-in succeeds.
    let ch1 = run_with_dropin(
        &[
            "auth-challenge",
            &pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ],
        0,
    );
    let proof1 = sign(
        &f.starter,
        ch1["canonical_preimage_jcs"].as_str().unwrap().as_bytes(),
    );
    let started1 = run_with_dropin(&Fixture::signed_args(&pin, &ch1, &proof1), 0);
    assert_eq!(started1["status"], "succeeded", "{started1}");
    assert_eq!(started1["outputs"]["branch"], "main");

    // 2. Mutating the `repositories.d` drop-in AFTER capture/auth-challenge (changing
    //    `changed_paths` -> changing the live `adapter_digest`) MUST fail closed at execution.
    let ch2 = run_with_dropin(
        &[
            "auth-challenge",
            &pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ],
        0,
    );
    let proof2 = sign(
        &f.starter,
        ch2["canonical_preimage_jcs"].as_str().unwrap().as_bytes(),
    );
    write_dropin("mutated-path");
    let refused_start = f
        .command(&Fixture::signed_args(&pin, &ch2, &proof2))
        .env("AF_TEST_AFL_REPOSITORIES_DIR", &repos_dir)
        .output()
        .unwrap();
    assert_eq!(refused_start.status.code(), Some(3), "{refused_start:?}");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&refused_start.stdout),
        String::from_utf8_lossy(&refused_start.stderr)
    );
    assert!(
        combined.contains("AFL local Git mapping differs from the signed run"),
        "expected adapter digest refusal after mutating repositories.d drop-in, got: {combined}"
    );
}

#[test]
fn artifact_list_and_export_verify_run_ownership_digest_and_permissions() {
    let f = Fixture::new();
    let source = r#"afl 1
workflow simple {
  inputs { patch: ArtifactRef }
  outputs { patch: in.patch }
}
"#;
    let patch_bytes = b"diff --git a/design.md b/design.md\n--- a/design.md\n+++ b/design.md\n@@ -1 +1 @@\n-old\n+new\n";
    let patch_digest = digest(patch_bytes);
    let patch_ref = format!("artifact:{patch_digest}@text/x-patch:{}", patch_bytes.len());
    let pin = f.pin(source, false);
    let start_once = |f: &Fixture| -> Value {
        f.write("inputs.json", &json!({"patch": patch_ref}).to_string());
        let challenge = f.requester_challenge(&pin);
        let proof = sign(
            &f.starter,
            challenge["canonical_preimage_jcs"]
                .as_str()
                .unwrap()
                .as_bytes(),
        );
        let args = Fixture::signed_args(&pin, &challenge, &proof);
        f.json(&args, 0, None)
    };
    let started = start_once(&f);
    assert_eq!(started["status"], "succeeded");
    let run_id = started["run_id"].as_str().unwrap().to_owned();

    // Seed the run-owned local-diff blob (mimicking a sealed local_git diff output).
    let state = State(f.dir.path().join("state/afl"));
    let run_hash = digest(run_id.as_bytes());
    let run_hash_hex = run_hash.trim_start_matches("sha256:");
    let stored_path = state
        .object(&format!("local-diff-{run_hash_hex}"), &patch_digest)
        .unwrap();
    host::write_new(&stored_path, patch_bytes).unwrap();

    // 1. `af lang artifact list <run_id> --json` reports the exportable sealed output.
    let listed = f.json(&["artifact", "list", &run_id], 0, None);
    assert_eq!(listed["schema"], "afl/artifact-list@1");
    assert_eq!(listed["run_id"], run_id);
    assert_eq!(listed["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(listed["artifacts"][0]["artifact_ref"], patch_ref);
    assert_eq!(listed["artifacts"][0]["exportable"], true);
    assert_eq!(listed["artifacts"][0]["sources"], json!(["outputs.patch"]));

    // 2. `af lang artifact export` writes exact verified bytes with 0600 permissions.
    let dest = f.dir.path().join("exported.patch");
    let dest_str = dest.to_str().unwrap().to_owned();
    let exported = f.json(
        &[
            "artifact", "export", &run_id, &patch_ref, "--out", &dest_str,
        ],
        0,
        None,
    );
    assert_eq!(exported["schema"], "afl/artifact-export@1");
    assert_eq!(exported["digest"], patch_digest);
    assert_eq!(exported["size"], patch_bytes.len());
    assert_eq!(fs::read(&dest).unwrap(), patch_bytes);
    assert_eq!(fs::metadata(&dest).unwrap().mode() & 0o777, 0o600);

    // 3. Refuses overwrite without --force, succeeds with --force.
    let refuse_overwrite = f.run(
        &[
            "artifact", "export", &run_id, &patch_ref, "--out", &dest_str,
        ],
        None,
    );
    assert!(!refuse_overwrite.status.success());
    let force_overwrite = f.json(
        &[
            "artifact", "export", &run_id, &patch_ref, "--out", &dest_str, "--force",
        ],
        0,
        None,
    );
    assert_eq!(force_overwrite["size"], patch_bytes.len());

    // 4. Refuses symlink destination and symlinked parent ancestors with and without --force.
    let link_path = f.dir.path().join("link.patch");
    std::os::unix::fs::symlink(&dest, &link_path).unwrap();
    let refuse_symlink = f.run(
        &[
            "artifact",
            "export",
            &run_id,
            &patch_ref,
            "--out",
            link_path.to_str().unwrap(),
            "--force",
        ],
        None,
    );
    assert!(!refuse_symlink.status.success());

    let real_target_dir = f.dir.path().join("real-target-dir");
    fs::create_dir_all(&real_target_dir).unwrap();
    let redirect_dir = f.dir.path().join("redirect-dir");
    std::os::unix::fs::symlink(&real_target_dir, &redirect_dir).unwrap();
    let via_symlink_parent = redirect_dir.join("redirected.patch");
    let refuse_parent_link = f.run(
        &[
            "artifact",
            "export",
            &run_id,
            &patch_ref,
            "--out",
            via_symlink_parent.to_str().unwrap(),
        ],
        None,
    );
    assert!(!refuse_parent_link.status.success());
    assert!(
        fs::read_dir(&real_target_dir).unwrap().next().is_none(),
        "symlinked parent target directory must remain completely untouched"
    );

    let existing_in_target = real_target_dir.join("existing.patch");
    fs::write(&existing_in_target, b"do not overwrite").unwrap();
    let via_symlink_force = redirect_dir.join("existing.patch");
    let refuse_parent_link_force = f.run(
        &[
            "artifact",
            "export",
            &run_id,
            &patch_ref,
            "--out",
            via_symlink_force.to_str().unwrap(),
            "--force",
        ],
        None,
    );
    assert!(!refuse_parent_link_force.status.success());
    assert_eq!(fs::read(&existing_in_target).unwrap(), b"do not overwrite");
    assert_eq!(fs::read_dir(&real_target_dir).unwrap().count(), 1);

    // 4b. Refuses replacing special files (FIFO, Unix socket, directory) even with --force.
    use std::os::unix::fs::FileTypeExt;
    let fifo_path = f.dir.path().join("export.fifo");
    nix::unistd::mkfifo(
        &fifo_path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    for extra in [&[][..], &["--force"][..]] {
        let mut args = vec![
            "artifact",
            "export",
            &run_id,
            &patch_ref,
            "--out",
            fifo_path.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let res = f.run(&args, None);
        assert!(!res.status.success());
        assert!(
            fs::symlink_metadata(&fifo_path)
                .unwrap()
                .file_type()
                .is_fifo(),
            "FIFO must survive refused export"
        );
    }

    let sock_path = f.dir.path().join("export.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    let refuse_socket = f.run(
        &[
            "artifact",
            "export",
            &run_id,
            &patch_ref,
            "--out",
            sock_path.to_str().unwrap(),
            "--force",
        ],
        None,
    );
    assert!(!refuse_socket.status.success());
    assert!(
        fs::symlink_metadata(&sock_path)
            .unwrap()
            .file_type()
            .is_socket(),
        "Unix socket must survive refused export"
    );

    let dir_out = f.dir.path().join("dir-target");
    fs::create_dir_all(&dir_out).unwrap();
    for bad_dir_out in [
        dir_out.to_str().unwrap().to_owned(),
        format!("{}/", dir_out.display()),
        format!("{}/.", dir_out.display()),
        format!("{}/../via-symlink-dotdot.patch", redirect_dir.display()),
    ] {
        let refuse_dir = f.run(
            &[
                "artifact",
                "export",
                &run_id,
                &patch_ref,
                "--out",
                &bad_dir_out,
                "--force",
            ],
            None,
        );
        assert!(
            !refuse_dir.status.success(),
            "expected refusal for {bad_dir_out}"
        );
    }
    assert!(fs::symlink_metadata(&dir_out).unwrap().is_dir());
    assert!(!f.dir.path().join("via-symlink-dotdot.patch").exists());

    // 5. Raw stdout export works when --out is omitted or `-`, and rejects --json without file --out.
    for extra in [&[][..], &["--out", "-"][..]] {
        let mut cmd_args = vec!["lang", "artifact", "export", &run_id, &patch_ref];
        cmd_args.extend_from_slice(extra);
        let stdout_out = stage_7d_command(&f, &cmd_args).output().unwrap();
        assert!(
            stdout_out.status.success(),
            "{}",
            String::from_utf8_lossy(&stdout_out.stderr)
        );
        assert!(
            stdout_out
                .stdout
                .windows(patch_bytes.len())
                .any(|w| w == patch_bytes),
            "stdout did not contain exact exported patch bytes"
        );
    }
    assert!(!f.dir.path().join("-").exists());
    let json_stdout_err = f.run(&["artifact", "export", &run_id, &patch_ref], None);
    assert!(!json_stdout_err.status.success());

    // 6. Unrecorded / orphaned run-local blob cannot be exported even with matching digest & size.
    let orphan_bytes = b"diff --git a/orphan.md b/orphan.md\n+unrecorded\n";
    let orphan_digest = digest(orphan_bytes);
    let orphan_ref = format!(
        "artifact:{orphan_digest}@text/x-patch:{}",
        orphan_bytes.len()
    );
    let orphan_path = state
        .object(&format!("local-patch-{run_hash_hex}"), &orphan_digest)
        .unwrap();
    host::write_new(&orphan_path, orphan_bytes).unwrap();
    let orphan_list = f.json(&["artifact", "list", &run_id], 0, None);
    assert_eq!(orphan_list["artifacts"].as_array().unwrap().len(), 1);
    let orphan_export = f.run(
        &[
            "artifact",
            "export",
            &run_id,
            &orphan_ref,
            "--out",
            dest_str.as_str(),
            "--force",
        ],
        None,
    );
    assert!(!orphan_export.status.success());

    // 7. Cross-run export is refused even when the second run exists in the same Store.
    let second = start_once(&f);
    let other_run = second["run_id"].as_str().unwrap();
    let cross_run = f.run(
        &[
            "artifact", "export", other_run, &patch_ref, "--out", &dest_str, "--force",
        ],
        None,
    );
    assert!(!cross_run.status.success());
    // Genuinely absent external artifact is listed as external (exportable: false) without failing.
    let other_list = f.json(&["artifact", "list", other_run], 0, None);
    assert_eq!(other_list["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(other_list["artifacts"][0]["exportable"], false);

    // 8. Tampered Store blobs (digest mismatch, size mismatch, symlink) fail closed on BOTH
    // `artifact list` and `artifact export` without leaking internal Store paths.
    let state_root_str = f.dir.path().to_str().unwrap();
    let mut perms = fs::metadata(&stored_path).unwrap().permissions();
    perms.set_mode(0o600);
    fs::set_permissions(&stored_path, perms).unwrap();
    fs::write(&stored_path, vec![b'Z'; patch_bytes.len()]).unwrap();
    for cmd in [
        vec!["artifact", "list", &run_id],
        vec![
            "artifact", "export", &run_id, &patch_ref, "--out", &dest_str, "--force",
        ],
    ] {
        let out = f.run(&cmd, None);
        assert!(
            !out.status.success(),
            "{cmd:?} must fail on digest corruption"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains(state_root_str) && !combined.contains("local-diff-"),
            "diagnostic leaked internal Store path: {combined}"
        );
    }

    // Wrong size corruption fails closed on both commands.
    fs::write(&stored_path, b"truncated").unwrap();
    assert!(!f.run(&["artifact", "list", &run_id], None).status.success());
    assert!(
        !f.run(
            &[
                "artifact", "export", &run_id, &patch_ref, "--out", &dest_str, "--force",
            ],
            None,
        )
        .status
        .success()
    );

    // Symlink corruption in Store fails closed on both commands.
    let decoy = f.dir.path().join("decoy.patch");
    fs::write(&decoy, patch_bytes).unwrap();
    fs::remove_file(&stored_path).unwrap();
    std::os::unix::fs::symlink(&decoy, &stored_path).unwrap();
    assert!(!f.run(&["artifact", "list", &run_id], None).status.success());
    assert!(
        !f.run(
            &[
                "artifact", "export", &run_id, &patch_ref, "--out", &dest_str, "--force",
            ],
            None,
        )
        .status
        .success()
    );
}

#[test]
fn artifact_list_sanitizes_effect_json_keys_in_human_output() {
    use afl_engine::storage::{ConsumerBinding, EffectKey, EffectRequest, EffectState};

    let f = Fixture::new();
    let source = r#"afl 1
workflow simple {
  inputs { count: Int<1..4> }
  outputs { value: in.count }
}
"#;
    let pin = f.pin(source, false);
    f.write("inputs.json", &json!({"count": 1}).to_string());
    let challenge = f.requester_challenge(&pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let started = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 0, None);
    assert_eq!(started["status"], "succeeded");
    let run_id = started["run_id"].as_str().unwrap().to_owned();

    let patch_bytes = b"diff --git a/x b/x\n+1\n";
    let patch_ref = format!(
        "artifact:{}@text/x-patch:{}",
        digest(patch_bytes),
        patch_bytes.len()
    );
    let injected_key = "k\n  artifact:sha256:0000000000000000000000000000000000000000000000000000000000000000@text/x-patch:1 [exportable] (outputs.forged)";
    let mut result_map = serde_json::Map::new();
    result_map.insert(injected_key.to_owned(), Value::String(patch_ref.clone()));
    let result_bytes = serde_json::to_vec(&Value::Object(result_map)).unwrap();

    let state = State(f.dir.path().join("state/afl"));
    let mut store = state.store(false).unwrap();
    let req = EffectRequest {
        key: EffectKey {
            authority_instance_id: "fixture-authority".into(),
            effect_id: "eff-newline-key".into(),
        },
        run_id: run_id.clone(),
        frame: FrameKey::new("fk1:step_inject").unwrap(),
        idempotency_key: "idem-newline-key".into(),
        consumer: ConsumerBinding {
            op_id: "@std/notify@1.send@1".into(),
            args_jcs: b"{}".to_vec(),
        },
    };
    let _ = store.reserve_effect(&req).unwrap();
    store
        .record_reconciliation(&req, &EffectState::Completed(result_bytes))
        .unwrap();
    drop(store);

    let human = stage_7d_command(&f, &["lang", "artifact", "list", &run_id])
        .output()
        .unwrap();
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    let stdout = String::from_utf8(human.stdout).unwrap();
    let artifact_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("  artifact:"))
        .collect();
    assert_eq!(
        artifact_lines.len(),
        1,
        "embedded newline in effect key must not inject extra artifact lines:\n{stdout}"
    );
    assert!(artifact_lines[0].contains(&patch_ref));
    assert!(
        !stdout
            .lines()
            .any(|line| line.contains("outputs.forged") && !line.contains(&patch_ref))
    );

    let listed = f.json(&["artifact", "list", &run_id], 0, None);
    assert_eq!(listed["artifacts"].as_array().unwrap().len(), 1);
}

#[test]
fn artifact_commands_do_not_expose_internal_sqlite_path_on_cantopen() {
    let f = Fixture::new();
    let marker = "secret-store-segment";
    let mut deep_state = f.dir.path().to_path_buf();
    // Build a path exceeding SQLite's 512-byte UNIX_MAX_PATH while staying below OS PATH_MAX.
    for idx in 0..8 {
        deep_state.push(format!("{marker}-{idx:02}-{}", "x".repeat(60)));
        fs::create_dir(&deep_state).unwrap();
        fs::set_permissions(&deep_state, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let afl_dir = deep_state.join("afl");
    fs::create_dir(&afl_dir).unwrap();
    fs::set_permissions(&afl_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let seed_path = f.dir.path().join("seed.sqlite");
    drop(Store::create(&seed_path).unwrap());
    let db_path = afl_dir.join("runs.sqlite");
    fs::copy(&seed_path, &db_path).unwrap();
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        db_path.as_os_str().len() > 512,
        "expected path > 512 bytes, got {}",
        db_path.as_os_str().len()
    );

    // Confirm raw Store::open actually triggers the SQLite URI path-bearing error on this host.
    let raw_err = Store::open(&db_path).err().unwrap().to_string();
    assert!(
        raw_err.contains("file:") || raw_err.contains(marker) || raw_err.contains("runs.sqlite"),
        "expected raw Store::open error to contain URI/path, got: {raw_err}"
    );

    let dummy_ref = format!("artifact:{}@text/x-patch:1", digest(b"x"));
    let dest = f.dir.path().join("never-written.patch");
    let dest_str = dest.to_str().unwrap();

    for args in [
        vec!["lang", "artifact", "list", "run-1"],
        vec!["lang", "artifact", "list", "run-1", "--json"],
        vec!["lang", "artifact", "export", "run-1", &dummy_ref],
        vec![
            "lang", "artifact", "export", "run-1", &dummy_ref, "--out", dest_str, "--json",
        ],
    ] {
        let out = stage_7d_command(&f, &args)
            .env("XDG_STATE_HOME", &deep_state)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let combined = format!("{stdout}{stderr}");
        assert!(
            !combined.contains("file:")
                && !combined.contains(marker)
                && !combined.contains("%73%65%63%72%65%74")
                && !combined.contains("runs.sqlite")
                && !combined.contains("%72%75%6e%73"),
            "artifact command {args:?} leaked internal Store path:\n{combined}"
        );
    }
}

#[test]
fn lang_doctor_reports_group_writable_store_ancestor_and_static_prompt_preflight_warns() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    // 1. Clean 0700 state dir passes `af lang doctor`.
    let clean_dir = f.dir.path().join("clean-state");
    fs::create_dir_all(&clean_dir).unwrap();
    fs::set_permissions(&clean_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let ok_doc = f.json(
        &["doctor", "--state-dir", clean_dir.to_str().unwrap()],
        0,
        None,
    );
    assert_eq!(ok_doc["schema"], "afl/doctor@1");
    assert_eq!(ok_doc["ok"], true);

    // 2. Group-writable 0775 parent directory fails `af lang doctor` with exact path & mode.
    let shared_parent = f.dir.path().join("shared-parent");
    let nested_state = shared_parent.join("afl");
    fs::create_dir_all(&nested_state).unwrap();
    fs::set_permissions(&shared_parent, fs::Permissions::from_mode(0o775)).unwrap();
    fs::set_permissions(&nested_state, fs::Permissions::from_mode(0o700)).unwrap();
    let bad_doc = f.json(
        &["doctor", "--state-dir", nested_state.to_str().unwrap()],
        1,
        None,
    );
    assert_eq!(bad_doc["schema"], "afl/doctor@1");
    assert_eq!(bad_doc["ok"], false);
    let store_check = bad_doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "store.permissions")
        .unwrap();
    assert_eq!(store_check["status"], "error");
    let detail = store_check["detail"].as_str().unwrap();
    assert!(
        detail.contains("0775") && detail.contains(&shared_parent.display().to_string()),
        "expected exact path and mode in doctor detail: {detail}"
    );

    // 3. `af lang check --json` emits E0806 warning when a static literal matches auth markers.
    let marker = format!("Never emit {}", "refresh_token");
    let workflow = format!(
        r#"afl 1
workflow check_warn {{
  inputs {{ note: Text }}
  limits {{ max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }}
  agent reviewer {{
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context candidate {{
    include: [in.note, "{marker}"]
    max_tokens: 1024
    on_overflow: fail
  }}
  step r = agent.run(agent: reviewer, context: candidate, role: "critic")
  outputs {{ verdict: r }}
}}
"#
    );
    f.write("warn.afl", &workflow);
    f.json(&["pkg", "lock", "warn.afl"], 0, None);
    let checked = f.json(&["check", "warn.afl"], 0, None);
    assert_eq!(checked["schema"], "afl/diagnostics@1");
    assert_eq!(checked["error_count"], 0);
    assert_eq!(checked["warning_count"], 1);
    assert_eq!(checked["diagnostics"][0]["code"], "E0806");
    assert_eq!(checked["diagnostics"][0]["severity"], "warning");
    assert!(
        checked["diagnostics"][0]["primary_span"]["line"]
            .as_u64()
            .is_some_and(|line| line > 1),
        "expected real source line span instead of 1:1: {checked}"
    );
}

#[test]
fn lang_doctor_handles_regular_file_fresh_xdg_absent_host_redacted_parse_errors_and_local_git() {
    use std::os::unix::fs::PermissionsExt;

    let find_check = |doc: &Value, name: &str| -> Value {
        doc["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("missing doctor check `{name}` in {doc}"))
            .clone()
    };

    // 1. User-owned mode-0600 regular file at --state-dir MUST fail store.permissions.
    let f = Fixture::new();
    let regular_file = f.dir.path().join("state-file");
    fs::write(&regular_file, b"not a dir").unwrap();
    fs::set_permissions(&regular_file, fs::Permissions::from_mode(0o600)).unwrap();
    let file_doc = f.json(
        &["doctor", "--state-dir", regular_file.to_str().unwrap()],
        1,
        None,
    );
    assert_eq!(file_doc["ok"], false);
    let store_file_check = find_check(&file_doc, "store.permissions");
    assert_eq!(store_file_check["status"], "error");
    assert!(
        store_file_check["detail"]
            .as_str()
            .unwrap()
            .contains("not a directory"),
        "expected non-directory diagnostic: {store_file_check}"
    );

    // 2. Fresh uncreated XDG state hierarchy (missing intermediate dirs) under private ancestor passes.
    let fresh_state = f.dir.path().join("fresh-xdg/nested/afl");
    let fresh_doc = f.json(
        &["doctor", "--state-dir", fresh_state.to_str().unwrap()],
        0,
        None,
    );
    assert_eq!(fresh_doc["ok"], true);
    let fresh_check = find_check(&fresh_doc, "store.permissions");
    assert_eq!(fresh_check["status"], "ok");
    assert!(
        fresh_check["detail"]
            .as_str()
            .unwrap()
            .contains("does not exist yet"),
        "expected absent creatable suffix distinction: {fresh_check}"
    );

    // 3. Absent host admission file MUST NOT report loaded/ok; uses warn status and exits 0.
    let f_absent = Fixture::new();
    fs::remove_file(f_absent.dir.path().join("host.toml")).unwrap();
    let absent_state = f_absent.dir.path().join("clean-state");
    fs::create_dir_all(&absent_state).unwrap();
    fs::set_permissions(&absent_state, fs::Permissions::from_mode(0o700)).unwrap();
    let absent_doc = f_absent.json(
        &["doctor", "--state-dir", absent_state.to_str().unwrap()],
        0,
        None,
    );
    assert_eq!(absent_doc["ok"], true);
    let absent_host = find_check(&absent_doc, "host.admission");
    assert_eq!(absent_host["status"], "warn");
    let absent_detail = absent_host["detail"].as_str().unwrap();
    assert!(
        absent_detail.contains("absent") && !absent_detail.contains("loaded host admission"),
        "expected absent host admission status: {absent_host}"
    );

    // 4. Malformed host admission AND malformed system provider profile redact secret sentinels
    // in both JSON and human output while reporting file + location + failure category.
    let f_bad_host = Fixture::new();
    f_bad_host.write(
        "host.toml",
        "allow_unsafe_local_trust = false\napi_key = \"fixture-host-secret-777\"\n",
    );
    let bad_host_doc = f_bad_host.json(
        &["doctor", "--state-dir", fresh_state.to_str().unwrap()],
        1,
        None,
    );
    let bad_host_check = find_check(&bad_host_doc, "host.admission");
    assert_eq!(bad_host_check["status"], "error");
    let bad_host_detail = bad_host_check["detail"].as_str().unwrap();
    assert!(
        bad_host_detail.contains("host.toml")
            && bad_host_detail.contains("line 2")
            && bad_host_detail.contains("unknown configuration field"),
        "expected safe host parse diagnostic: {bad_host_detail}"
    );
    assert!(
        !bad_host_detail.contains("fixture-host-secret-777")
            && !bad_host_detail.contains("api_key"),
        "leaked host secret sentinel in JSON: {bad_host_detail}"
    );
    // Also verify human output omits secret sentinel.
    let human_bad_host = f_bad_host
        .command(&[])
        .env(
            "AF_TEST_AFL_ARGS",
            serde_json::to_string(&vec![
                "lang".to_owned(),
                "doctor".to_owned(),
                "--state-dir".to_owned(),
                fresh_state.display().to_string(),
            ])
            .unwrap(),
        )
        .output()
        .unwrap();
    assert_eq!(human_bad_host.status.code(), Some(1));
    let human_host_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&human_bad_host.stdout),
        String::from_utf8_lossy(&human_bad_host.stderr)
    );
    assert!(
        !human_host_text.contains("fixture-host-secret-777")
            && !human_host_text.contains("api_key"),
        "leaked host secret sentinel in human output: {human_host_text}"
    );

    // Malformed system provider profile with invalid-type secret value sentinel.
    let f_bad_prof = Fixture::new();
    let prof_dir = f_bad_prof.dir.path().join("sys-providers");
    fs::create_dir_all(&prof_dir).unwrap();
    fs::write(
        prof_dir.join("bad.toml"),
        "schema = \"af/provider-profile@1\"\nmax_attempts = \"sk-ant-api03-profile-secret-888\"\n",
    )
    .unwrap();
    let prof_out = f_bad_prof
        .command(&["doctor", "--state-dir", fresh_state.to_str().unwrap()])
        .env("AF_TEST_AFL_PROVIDERS_DIR", &prof_dir)
        .output()
        .unwrap();
    let prof_doc = Fixture::json_output(&["doctor"], 1, prof_out);
    let prof_detail = find_check(&prof_doc, "host.admission")["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        prof_detail.contains("bad.toml")
            && prof_detail.contains("line 2")
            && !prof_detail.contains("sk-ant-api03-profile-secret-888"),
        "provider profile parse error leaked secret or lacked location: {prof_detail}"
    );

    // 5. local_repositories canonicality, gitfile ownership, and patch_directory checks.
    let f_git = Fixture::new();
    let git_bin = fs::canonicalize(
        ["/usr/bin/git", "/bin/git"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .expect("git binary present"),
    )
    .unwrap();
    let real_repo = f_git.dir.path().join("real-repo");
    fs::create_dir_all(&real_repo).unwrap();
    let init_status = Command::new(&git_bin)
        .current_dir(&real_repo)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(init_status.success());
    let canonical_repo = fs::canonicalize(&real_repo).unwrap();

    // Symlinked ancestor pointing to the valid repo.
    let symlink_parent = f_git.dir.path().join("repo-link");
    std::os::unix::fs::symlink(&canonical_repo, &symlink_parent).unwrap();

    // Root-owned canonical directory (e.g. /usr) for passing patch_dir AND failing gitfile target.
    let root_canonical_dir = fs::canonicalize("/usr").unwrap();
    let non_canonical_patch = root_canonical_dir.join("bin/..");
    let user_owned_patch = f_git.dir.path().join("user-patch");
    fs::create_dir_all(&user_owned_patch).unwrap();
    let user_owned_patch_canonical = fs::canonicalize(&user_owned_patch).unwrap();

    // Checkout owned by invoking user, but `.git` gitfile points to root-owned dir.
    let dubious_repo = f_git.dir.path().join("dubious-gitfile-repo");
    fs::create_dir_all(&dubious_repo).unwrap();
    fs::write(
        dubious_repo.join(".git"),
        format!("gitdir: {}\n", root_canonical_dir.display()),
    )
    .unwrap();
    let canonical_dubious_repo = fs::canonicalize(&dubious_repo).unwrap();

    // Unadmitted executable scripts that would create marker files if spawned by `af lang doctor`.
    let marker_writable = f_git.dir.path().join("unadmitted-writable-ran.marker");
    let writable_git = f_git.dir.path().join("fake-git-writable.sh");
    fs::write(
        &writable_git,
        format!("#!/bin/sh\ntouch '{}'\n", marker_writable.display()),
    )
    .unwrap();
    fs::set_permissions(&writable_git, fs::Permissions::from_mode(0o777)).unwrap();
    let canonical_writable_git = fs::canonicalize(&writable_git).unwrap();

    let marker_user = f_git.dir.path().join("unadmitted-user-ran.marker");
    let user_git = f_git.dir.path().join("fake-git-user.sh");
    fs::write(
        &user_git,
        format!("#!/bin/sh\ntouch '{}'\n", marker_user.display()),
    )
    .unwrap();
    fs::set_permissions(&user_git, fs::Permissions::from_mode(0o755)).unwrap();
    let canonical_user_git = fs::canonicalize(&user_git).unwrap();

    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f_git.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 0},
        "local_repositories": {
            "clean/repo": {
                "repository": canonical_repo,
                "git": git_bin,
                "branches": ["main"],
                "changed_paths": [],
                "patch_directory": root_canonical_dir,
            },
            "symlink/repo": {
                "repository": symlink_parent,
                "git": git_bin,
                "branches": ["main"],
                "changed_paths": [],
                "patch_directory": non_canonical_patch,
            },
            "dubious/repo": {
                "repository": canonical_dubious_repo,
                "git": git_bin,
                "branches": ["main"],
                "changed_paths": [],
                "patch_directory": user_owned_patch_canonical,
            },
            "unadmitted/writable-git": {
                "repository": canonical_repo,
                "git": canonical_writable_git,
                "branches": ["main"],
                "changed_paths": [],
            },
            "unadmitted/user-git": {
                "repository": canonical_repo,
                "git": canonical_user_git,
                "branches": ["main"],
                "changed_paths": [],
            },
        }
    }))
    .unwrap();
    host.as_table_mut()
        .unwrap()
        .insert("execution".into(), execution);
    f_git.write("host.toml", &toml::to_string(&host).unwrap());

    let git_doc = f_git.json(
        &["doctor", "--state-dir", fresh_state.to_str().unwrap()],
        1,
        None,
    );
    assert!(
        !marker_writable.exists(),
        "doctor must refuse unadmitted writable git executable without spawning it"
    );
    assert_eq!(
        find_check(&git_doc, "local_repository.unadmitted/writable-git")["status"],
        "error"
    );
    if nix::unistd::geteuid().as_raw() != 0 {
        assert!(
            !marker_user.exists(),
            "doctor must refuse user-owned git executable without spawning it"
        );
        let user_git_check = find_check(&git_doc, "local_repository.unadmitted/user-git");
        assert_eq!(user_git_check["status"], "error");
        assert!(
            user_git_check["detail"]
                .as_str()
                .unwrap()
                .contains("expected uid 0")
                || user_git_check["detail"].as_str().unwrap().contains("root"),
            "expected root-ownership rejection on unadmitted git executable: {user_git_check}"
        );
    }
    assert_eq!(
        find_check(&git_doc, "local_repository.clean/repo")["status"],
        "ok"
    );
    assert_eq!(
        find_check(&git_doc, "local_repository.clean/repo.patch_directory")["status"],
        "ok"
    );

    let sym_repo = find_check(&git_doc, "local_repository.symlink/repo");
    assert_eq!(sym_repo["status"], "error");
    assert!(
        sym_repo["detail"]
            .as_str()
            .unwrap()
            .contains("is not canonical; use")
            && sym_repo["detail"]
                .as_str()
                .unwrap()
                .contains(&canonical_repo.display().to_string()),
        "expected canonical spelling for symlink repo: {sym_repo}"
    );

    let non_canon_patch = find_check(&git_doc, "local_repository.symlink/repo.patch_directory");
    assert_eq!(non_canon_patch["status"], "error");
    assert!(
        non_canon_patch["detail"]
            .as_str()
            .unwrap()
            .contains("is not canonical; use"),
        "expected canonical check failure on patch_directory with `..`: {non_canon_patch}"
    );

    if nix::unistd::geteuid().as_raw() != 0 {
        let dubious = find_check(&git_doc, "local_repository.dubious/repo");
        assert_eq!(dubious["status"], "error");
        assert!(
            dubious["detail"]
                .as_str()
                .unwrap()
                .contains(&root_canonical_dir.display().to_string())
                && dubious["detail"]
                    .as_str()
                    .unwrap()
                    .contains("dubious ownership")
                && dubious["hint"].as_str().unwrap().contains("chown -R"),
            "expected gitfile target ownership diagnostic with chown -R hint: {dubious}"
        );

        let user_patch = find_check(&git_doc, "local_repository.dubious/repo.patch_directory");
        assert_eq!(user_patch["status"], "error");
        assert!(
            user_patch["detail"]
                .as_str()
                .unwrap()
                .contains("expected uid 0"),
            "expected root-ownership enforcement on patch_directory: {user_patch}"
        );
    }
}

#[test]
fn static_prompt_preflight_e0806_matches_rendered_prompt_and_real_spans() {
    let f = Fixture::new();

    // 1. Adjacent split markers, concatenation, let bindings, and record keys in `input` all trigger
    // E0806 with distinct real source spans on both `check` and `validate`, preserving exit 0.
    let p1 = "refresh_";
    let p2 = "token";
    let key = format!("{p1}{p2}");
    let workflow_hits = format!(
        r#"afl 1
workflow preflight_hits {{
  inputs {{ note: Text }}
  limits {{ max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }}
  agent reviewer {{
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }}
  let part = "{p1}"
  context split_ctx {{
    include: ["{p1}", "{p2}"]
    max_tokens: 1024
    on_overflow: fail
  }}
  context concat_ctx {{
    include: [part + "{p2}"]
    max_tokens: 1024
    on_overflow: fail
  }}
  context clean_ctx {{
    include: ["safe summary"]
    max_tokens: 1024
    on_overflow: fail
  }}
  step s_split = agent.run(agent: reviewer, context: split_ctx, role: "critic")
  step s_concat = agent.run(agent: reviewer, context: concat_ctx, role: "critic")
  step s_record_key = agent.run(agent: reviewer, context: clean_ctx, role: "critic", input: {{ {key}: in.note }})
  outputs {{ verdict: s_record_key }}
}}
"#
    );
    f.write("hits.afl", &workflow_hits);
    f.json(&["pkg", "lock", "hits.afl"], 0, None);
    for verb in ["check", "validate"] {
        let doc = f.json(&[verb, "hits.afl"], 0, None);
        assert_eq!(doc["error_count"], 0, "{verb}: {doc}");
        assert_eq!(doc["warning_count"], 3, "{verb}: {doc}");
        let diags = doc["diagnostics"].as_array().unwrap();
        let lines: std::collections::BTreeSet<u64> = diags
            .iter()
            .map(|d| {
                assert_eq!(d["code"], "E0806");
                assert_eq!(d["severity"], "warning");
                let line = d["primary_span"]["line"].as_u64().unwrap();
                assert!(line > 1, "{verb}: span must not be hardcoded 1:1: {d}");
                line
            })
            .collect();
        assert_eq!(
            lines.len(),
            3,
            "{verb}: expected 3 distinct source lines for split_ctx, concat_ctx, and s_record_key: {diags:?}"
        );
    }

    // 2. Unused context, Boolean comparison operands, and dynamic gaps between split pieces MUST
    // NOT emit E0806 false positives.
    let workflow_clean = format!(
        r#"afl 1
workflow preflight_clean {{
  inputs {{ note: Text }}
  limits {{ max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }}
  agent reviewer {{
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context unused_dirty {{
    include: ["{key}"]
    max_tokens: 1024
    on_overflow: fail
  }}
  context dynamic_gap {{
    include: ["{p1}", in.note, "{p2}"]
    max_tokens: 1024
    on_overflow: fail
  }}
  step r1 = agent.run(agent: reviewer, context: dynamic_gap, role: "critic", input: ("{key}" == "other"))
  step r2 = agent.run(agent: reviewer, context: dynamic_gap, role: "critic", input: ("{key}" == in.note))
  outputs {{ verdict: r2 }}
}}
"#
    );
    f.write("clean.afl", &workflow_clean);
    f.json(&["pkg", "lock", "clean.afl"], 0, None);
    for verb in ["check", "validate"] {
        let doc = f.json(&[verb, "clean.afl"], 0, None);
        assert_eq!(doc["error_count"], 0, "{verb}: {doc}");
        assert_eq!(
            doc["warning_count"], 0,
            "{verb}: expected zero false positives for unused context / bool comparisons / dynamic gap: {doc}"
        );
    }

    // 3. Cross-boundary split across `role` and `context.include` triggers E0806 at the call site.
    let workflow_boundary = format!(
        r#"afl 1
workflow preflight_boundary {{
  limits {{ max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }}
  agent reviewer {{
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context tail_ctx {{
    include: ["{p2}"]
    max_tokens: 1024
    on_overflow: fail
  }}
  step cross = agent.run(agent: reviewer, context: tail_ctx, role: "{p1}")
  outputs {{ verdict: cross }}
}}
"#
    );
    f.write("boundary.afl", &workflow_boundary);
    f.json(&["pkg", "lock", "boundary.afl"], 0, None);
    let boundary_doc = f.json(&["check", "boundary.afl"], 0, None);
    assert_eq!(boundary_doc["warning_count"], 1, "{boundary_doc}");
    assert!(
        boundary_doc["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("`cross`"),
        "expected cross-boundary warning attributed to `cross`: {boundary_doc}"
    );
    assert!(
        boundary_doc["diagnostics"][0]["primary_span"]["line"]
            .as_u64()
            .unwrap()
            >= 15,
        "expected span pointing at step `cross`: {boundary_doc}"
    );
}

#[test]
fn ws3_ws4_ws5_diagnostics_doctor_preflight_and_static_implementer_checks() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let find_check = |doc: &Value, name: &str| -> Value {
        doc["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("missing doctor check `{name}` in {doc}"))
            .clone()
    };

    // 1. admit_afl_state_dir creates missing nested state_root components as 0700 and preserves
    //    detailed mode/remediation when an existing AFL state dir is 0775.
    let tmp = tempfile::tempdir().unwrap();
    let nested_root = tmp.path().join("stores/run_x/cell_x/state");
    let created = admit_afl_state_dir(&nested_root, true).unwrap();
    assert_eq!(created, nested_root.join("afl"));
    for ancestor in [
        tmp.path().join("stores"),
        tmp.path().join("stores/run_x"),
        tmp.path().join("stores/run_x/cell_x"),
        nested_root.clone(),
        created.clone(),
    ] {
        let mode = fs::symlink_metadata(&ancestor).unwrap().mode() & 0o7777;
        assert_eq!(
            mode,
            0o700,
            "expected newly created '{}' to have mode 0700, got {:04o}",
            ancestor.display(),
            mode
        );
    }
    fs::set_permissions(&created, fs::Permissions::from_mode(0o775)).unwrap();
    let mode_err = admit_afl_state_dir(&nested_root, false).unwrap_err();
    assert!(
        mode_err.contains("AFL state must be a private user-owned directory")
            && mode_err.contains("0775")
            && mode_err.contains(&created.display().to_string())
            && mode_err.contains("chmod 0700"),
        "expected detailed state-dir remediation: {mode_err}"
    );

    // 2. bounded_subscription_attempts reports exact step, alias, timeout_ms vs max_attempt_ms,
    //    and retries != 0 instead of generic "requires bounded read-only calls".
    let timeout_opcodes = vec![afl_ir::Opcode {
        op: "call".into(),
        path: "/dev_loop/bugs".into(),
        operands: json!({
            "harness": "afl-harness@1",
            "operation": "@std/agent@1.run@1",
            "read_only": true,
            "tools": [],
            "timing": {"retries": 0, "timeout_ms": 1_200_000},
            "args": {"provider": {"expression": {"ref": "env.codex_fast"}}}
        }),
    }];
    let timeout_err = provider::codex_subscription::bounded_subscription_attempts(
        &timeout_opcodes,
        "codex_fast",
        "AFL Codex subscription",
        600_000,
        false,
    )
    .unwrap_err();
    assert!(
        timeout_err.message.contains("codex_fast")
            && timeout_err.message.contains("/dev_loop/bugs")
            && timeout_err.message.contains("1200000")
            && timeout_err.message.contains("600000"),
        "expected actionable timeout mismatch diagnostic: {}",
        timeout_err.message
    );

    let retry_opcodes = vec![afl_ir::Opcode {
        op: "call".into(),
        path: "/dev_loop/retry_step".into(),
        operands: json!({
            "harness": "afl-harness@1",
            "operation": "@std/agent@1.run@1",
            "read_only": true,
            "tools": [],
            "timing": {"retries": 2, "timeout_ms": 5_000},
            "args": {"provider": {"expression": {"ref": "env.codex_fast"}}}
        }),
    }];
    let retry_err = provider::codex_subscription::bounded_subscription_attempts(
        &retry_opcodes,
        "codex_fast",
        "AFL Codex subscription",
        600_000,
        false,
    )
    .unwrap_err();
    assert!(
        retry_err.message.contains("/dev_loop/retry_step")
            && retry_err.message.contains("retries=2"),
        "expected actionable retries diagnostic: {}",
        retry_err.message
    );

    // 3. Static E0807 check in `af lang check`, `af lang explain E0807`, `af lang tools plan`,
    //    and `af lang doctor --workflow` catches unknown/missing built-in implementer `input` keys.
    let f = Fixture::new();
    let bad_impl_workflow = r#"afl 1
tool_contract "afl.tools/1"
import "@af/git@1" as git
import "@std/exec@1" as exec

workflow bad_impl {
  inputs { sha: git.Sha, req: ArtifactRef, tree: git.RepoTree, diff: ArtifactRef }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent coder {
    provider: env.codex_fast
    model: "gpt-6.3-astra"
    role: "implementer"
    timeout: 20s
    retries: 0
    read_only: false
    accepts: [git.apply_patch@1, exec.run@1]
    result_schema: "@af/git@1/PatchCandidate"
  }
  context patch_ctx {
    include: ["Implement the requested fix."]
    mounts: { source_tree: in.tree, requirements: in.req, prior_diff: in.diff }
    max_tokens: 1024
    on_overflow: fail
  }
  step patch = agent.run(
    agent: coder,
    context: patch_ctx,
    tools: [git.apply_patch@1, exec.run@1],
    input: { round: 1, base_sha: in.sha, base_tree_ref: in.tree, prior_feedback: "extra" }
  )
  outputs { result: patch }
}
"#;
    f.write("bad-impl.afl", bad_impl_workflow);
    f.write(
        "afl.env.toml",
        r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100

[providers.codex_fast]
backend = "codex-subscription"
endpoint = "codex-cli"
credential_ref = "codex-local"
model = "gpt-6.3-astra"
reasoning_effort = "medium"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"#,
    );
    f.json(&["pkg", "lock", "bad-impl.afl"], 0, None);
    let checked = f.json(&["check", "bad-impl.afl"], 0, None);
    assert_eq!(checked["error_count"], 0, "{checked}");
    let e0807 = checked["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "E0807")
        .unwrap_or_else(|| panic!("expected E0807 diagnostic: {checked}"));
    let e0807_msg = e0807["message"].as_str().unwrap();
    assert!(
        e0807_msg.contains("prior_feedback") && e0807_msg.contains("prior_sha"),
        "expected unknown and missing keys in E0807 message: {e0807_msg}"
    );
    assert!(
        e0807["primary_span"]["line"].as_u64().unwrap_or(0) > 1,
        "expected real call-site span: {e0807}"
    );

    let explained = f.json(&["explain", "E0807"], 0, None);
    assert_eq!(explained["code"], "E0807");

    let planned = f.json(
        &["tools", "plan", "bad-impl.afl", "--env", "afl.env.toml"],
        0,
        None,
    );
    let plan_reason = planned["calls"][0]["tools"][0]["route"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        plan_reason.contains("prior_feedback") && plan_reason.contains("prior_sha"),
        "expected exact implementer key diff in tools plan reason: {plan_reason}"
    );

    // 4. `af lang doctor` checks local profiles (Codex + Claude), env-var skew, opt-in
    //    `--check-auth` (never spawning tampered binaries!), and `--workflow` dry-run bounds.
    let state_dir = f.dir.path().join("clean-state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let bin_dir = f.dir.path().join("fake-bins");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let fake_codex = bin_dir.join("codex");
    fs::write(
        &fake_codex,
        "#!/bin/sh\necho 'Logged in using ChatGPT'\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_codex = fake_codex.canonicalize().unwrap();
    let codex_digest = digest(&fs::read(&fake_codex).unwrap());

    let fake_helper = bin_dir.join("codex-code-mode-host");
    fs::write(&fake_helper, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_helper, fs::Permissions::from_mode(0o755)).unwrap();
    let helper_digest = digest(&fs::read(&fake_helper).unwrap());

    let fake_claude = bin_dir.join("claude");
    fs::write(
        &fake_claude,
        "#!/bin/sh\necho '{\"loggedIn\":false}'\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_claude = fake_claude.canonicalize().unwrap();
    let claude_digest = digest(&fs::read(&fake_claude).unwrap());

    let tampered_marker = f.dir.path().join("tampered-ran.marker");
    let tampered_bin = bin_dir.join("tampered-claude");
    fs::write(
        &tampered_bin,
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", tampered_marker.display()),
    )
    .unwrap();
    fs::set_permissions(&tampered_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let tampered_bin = tampered_bin.canonicalize().unwrap();

    let codex_home = f.dir.path().join("codex-home");
    fs::create_dir(&codex_home).unwrap();
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).unwrap();
    let codex_home = codex_home.canonicalize().unwrap();

    let claude_home = f.dir.path().join("claude-home");
    fs::create_dir(&claude_home).unwrap();
    fs::set_permissions(&claude_home, fs::Permissions::from_mode(0o700)).unwrap();
    let claude_home = claude_home.canonicalize().unwrap();

    let user_profs = f.dir.path().join("config/af/providers.d");
    fs::create_dir_all(&user_profs).unwrap();
    fs::set_permissions(&user_profs, fs::Permissions::from_mode(0o700)).unwrap();
    let write_prof = |name: &str, body: String| {
        let p = user_profs.join(format!("{name}.toml"));
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write_prof(
        "codex-local",
        format!(
            r#"schema = "af/provider-profile@2"
name = "codex_fast"
backend = "codex-subscription"
authority_instance_id = "local-codex"
executable = "{}"
executable_digest = "{codex_digest}"
code_mode_host_digest = "{helper_digest}"
home = "{}"
max_attempt_ms = 10000
"#,
            fake_codex.display(),
            codex_home.display()
        ),
    );
    write_prof(
        "claude-expired",
        format!(
            r#"schema = "af/provider-profile@2"
name = "claude-expired"
backend = "claude-subscription"
authority_instance_id = "local-claude"
executable = "{}"
executable_digest = "{claude_digest}"
home = "{}"
"#,
            fake_claude.display(),
            claude_home.display()
        ),
    );
    write_prof(
        "claude-tampered",
        format!(
            r#"schema = "af/provider-profile@2"
name = "claude-tampered"
backend = "claude-subscription"
authority_instance_id = "local-claude-tampered"
executable = "{}"
executable_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
home = "{}"
"#,
            tampered_bin.display(),
            claude_home.display()
        ),
    );

    let skewed_codex_home = f.dir.path().join("other-codex-home");
    fs::create_dir(&skewed_codex_home).unwrap();

    let out = f
        .command(&[
            "doctor",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--workflow",
            "bad-impl.afl",
            "--env",
            "afl.env.toml",
            "--check-auth",
        ])
        .env("CODEX_HOME", &skewed_codex_home)
        .output()
        .unwrap();
    let doc = Fixture::json_output(&["doctor"], 1, out);

    // Security invariant: tampered binary MUST NOT be spawned even with --check-auth.
    assert!(
        !tampered_marker.exists(),
        "doctor --check-auth must never spawn an executable whose digest failed verification"
    );
    assert_eq!(
        find_check(&doc, "provider.profile.local.claude-tampered.executable")["status"],
        "error"
    );
    // Verified Codex profile: exe ok, helper ok, auth ok, skew warn.
    assert_eq!(
        find_check(&doc, "provider.profile.local.codex_fast.executable")["status"],
        "ok"
    );
    assert_eq!(
        find_check(&doc, "provider.profile.local.codex_fast.code_mode_host")["status"],
        "ok"
    );
    assert_eq!(
        find_check(&doc, "provider.profile.local.codex_fast.auth")["status"],
        "ok"
    );
    assert_eq!(
        find_check(&doc, "provider.profile.local.codex_fast.auth_skew")["status"],
        "warn"
    );
    // Expired Claude auth fails with exact login hint.
    let claude_auth = find_check(&doc, "provider.profile.local.claude-expired.auth");
    assert_eq!(claude_auth["status"], "error");
    assert!(
        claude_auth["hint"]
            .as_str()
            .unwrap()
            .contains("claude auth login"),
        "expected login remediation hint: {claude_auth}"
    );
    // Workflow dry-run catches BOTH static implementer input error AND timeout/scope bounds error!
    let impl_check = find_check(&doc, "workflow.implementer.patch");
    assert_eq!(impl_check["status"], "error");
    assert!(
        impl_check["detail"]
            .as_str()
            .unwrap()
            .contains("prior_feedback"),
        "{impl_check}"
    );
    let bounds_check = find_check(&doc, "workflow.provider.codex_fast.bounds");
    assert_eq!(bounds_check["status"], "error");
}
