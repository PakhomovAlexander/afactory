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
    let path = root.join(format!("schemas/afl-{name}-v1.json"));
    let schema: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    jsonschema::validator_for(&schema).unwrap()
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
allowed_ops = ["tag"]
allowed_effect_classes = ["reconcilable_mutation"]
"#,
            public(&fixture.starter),
            public(&fixture.approver)
        );
        let mut body = heading;
        for workflow in ["simple", "gated", "unavailable", "publish"] {
            use std::fmt::Write as _;
            let operations = if workflow == "publish" {
                r#"["@af/git@1.tag@1"]"#
            } else {
                r#"["@std/control@1.decide@1"]"#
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
        validate("pin", &pinned["pin"]);
        pinned["pin_digest"].as_str().unwrap().into()
    }
}

#[test]
fn signed_requester_and_structural_result_survive_fresh_processes() {
    let f = Fixture::new();
    let pin = f.pin(SIMPLE, false);
    f.write("inputs.json", r#"{"count":3}"#);
    let challenge = f.json(
        &[
            "auth-challenge",
            &pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ],
        0,
        None,
    );
    validate("auth-challenge", &challenge);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let preimage: Value = serde_json::from_str(canonical).unwrap();
    validate("auth-challenge-preimage", &preimage);
    assert!(!validator("auth-challenge").is_valid(&preimage));
    assert!(!validator("auth-challenge-preimage").is_valid(&challenge));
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
    validate("run-status", &started);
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

#[test]
fn waiting_decisions_apply_signed_approval_and_retain_signed_denial() {
    let f = Fixture::new();
    f.write("inputs.json", "{}");
    let pin = f.pin(DECISION, true);
    for choice in ["yes", "no"] {
        let started = f.json(&["start", &pin, "--inputs", "inputs.json"], 0, None);
        validate("run-status", &started);
        assert_eq!(started["status"], "waiting");
        let run = started["run_id"].as_str().unwrap();
        assert_eq!(f.json(&["wait", run], 0, None), started);
        let inspect = ["decide", run, "--step", "allow", "--inspect"];
        let inspected = f.json(&inspect, 0, None);
        let mut show_diff = inspect.to_vec();
        show_diff.push("--show-diff");
        f.json(&show_diff, 3, None);
        let preimage = inspected["signing_choices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["choice"] == choice)
            .unwrap()["canonical_preimage_jcs"]
            .as_str()
            .unwrap();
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
        f.host(false, &[]);
        let result = f.json(&submit, 0, Some(&receipt));
        validate("run-status", &result);
        if choice == "yes" {
            assert_eq!(result["outputs"], json!({"complete": true}));
        } else {
            assert_eq!(result["status"], "denied");
            assert_eq!(result["receipt"], receipt);
        }
        assert_eq!(f.json(&["status", run], 0, None), result);
        assert_eq!(f.json(&["resume", run], 0, None), result);
    }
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
    validate("run-status", &status);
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
