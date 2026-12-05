use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Parser;
use ed25519_dalek::{Signer, SigningKey};

use super::*;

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
  limits { max_wall: 2h, max_active_wall: 1h }
  step allow = decide(choice: ["yes", "no"], authorized_choices: ["yes"], quorum: 1 of policy.reviewers, expires: 1h, bind: [])
  outputs { complete: true }
}
"#;

#[test]
fn fixture_process() {
    let Some(args) = std::env::var_os("AF_TEST_AFL_ARGS") else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(args.to_str().unwrap()).unwrap();
    let parsed = crate::cli::Af::try_parse_from(["af".to_owned()].into_iter().chain(args)).unwrap();
    let Some(crate::cli::Command::Lang { command }) = parsed.command else {
        panic!("expected AFL command");
    };
    std::process::exit(super::super::run(&command));
}

struct Fixture {
    dir: tempfile::TempDir,
    starter: SigningKey,
    approver: SigningKey,
    root: SigningKey,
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
        let fixture = Self {
            dir: tempfile::tempdir().unwrap(),
            starter: SigningKey::from_bytes(&[7; 32]),
            approver: SigningKey::from_bytes(&[8; 32]),
            root: SigningKey::from_bytes(&[9; 32]),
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
        let preimage = VerifiedTrust::signing_bytes(&body).unwrap();
        let signature = sign(&fixture.root, &preimage);
        fixture.write("trust.toml", &format!(
            "root_signatures = [{{signer = \"root\", signature = \"{signature}\"}}]\npolicy_admin_signatures = [{{signer = \"root\", signature = \"{signature}\"}}]\n{body}"
        ));
        fixture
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
        let argv: Vec<_> = ["lang"]
            .into_iter()
            .chain(args.iter().copied())
            .chain(["--json"])
            .collect();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--nocapture",
                "--format",
                "terse",
                "--exact",
                "lang::lifecycle::tests::fixture_process",
            ])
            .env("AF_TEST_AFL_ARGS", serde_json::to_string(&argv).unwrap())
            .env("AF_TEST_AFL_HOST_FILE", self.dir.path().join("host.toml"))
            .env(
                "AF_TEST_AFL_STOP_AFTER_DECISION",
                if stop_after_decision { "1" } else { "0" },
            )
            .env("HOME", self.dir.path())
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .current_dir(self.dir.path())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(stdin) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(stdin).unwrap())
                .unwrap();
        }
        child.wait_with_output().unwrap()
    }

    fn json(&self, args: &[&str], code: i32, stdin: Option<&Value>) -> Value {
        let output = self.run(args, stdin);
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
        self.write("pipeline.afl", source);
        self.json(&["pkg", "lock", "pipeline.afl"], 0, None);
        let mut args = vec![
            "pin",
            "pipeline.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
        ];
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
    f.write("inputs.json", "{}");
    let pin = f.pin(DECISION, true);
    for (choice, signed_start) in [("yes", false), ("no", false), ("yes", true), ("no", true)] {
        let start = ["start", &pin, "--inputs", "inputs.json"];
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
    let effect_count: i64 = db
        .query_row(
            "SELECT count(*) FROM effects WHERE run_id = ?1",
            [run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(effect_count, 1);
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
    let inputs = Inputs::parse("{}".into()).ok().unwrap();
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
    let rejected = f.json(
        &["restart", "run", "--pin", &pin, "--from", "send"],
        1,
        None,
    );
    assert_eq!(rejected["diagnostics"][0]["code"], "E0901");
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
