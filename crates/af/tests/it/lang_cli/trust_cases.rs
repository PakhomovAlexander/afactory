use serde_json::Value;
use std::{path::Path, process::Output};

use super::schemas::{valid, validator};

pub(super) const QUICKSTART: &str =
    include_str!("../../../../afl-lang/tests/fixtures/quickstart.afl");

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn sha256_hex(bytes: &[u8]) -> String {
    af_contracts::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(bytes))
}

pub(super) fn success(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        err(&output),
        out(&output)
    );
    out(&output)
}

pub(super) fn refuses(output: std::process::Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{}", out(&output));
    assert!(err(&output).contains(message), "{}", err(&output));
}

pub(super) fn rehash_ir(artifact: &mut Value) {
    let mut ir: afl_ir::Ir = serde_json::from_value(artifact["ir"].clone()).unwrap();
    ir.ir_digest.clear();
    ir.ir_digest = format!("sha256:{}", sha256_hex(&serde_json::to_vec(&ir).unwrap()));
    artifact["source_map"]["ir_digest"] = ir.ir_digest.clone().into();
    artifact["ir"] = serde_json::to_value(ir).unwrap();
}

pub(super) struct TrustFixture {
    pub(super) root: ed25519_dalek::SigningKey,
    pub(super) admin: ed25519_dalek::SigningKey,
    pub(super) owner: ed25519_dalek::SigningKey,
}

impl TrustFixture {
    pub(super) fn new() -> Self {
        Self {
            root: ed25519_dalek::SigningKey::from_bytes(&[11; 32]),
            admin: ed25519_dalek::SigningKey::from_bytes(&[22; 32]),
            owner: ed25519_dalek::SigningKey::from_bytes(&[33; 32]),
        }
    }

    fn public(key: &ed25519_dalek::SigningKey) -> String {
        use std::fmt::Write as _;

        let mut public = String::from("ed25519:");
        for byte in key.verifying_key().to_bytes() {
            write!(&mut public, "{byte:02x}").unwrap();
        }
        public
    }

    pub(super) fn host(&self, revoked: &str, admin: &ed25519_dalek::SigningKey) -> String {
        format!(
            r#"revoked_principals = [{revoked}]
[anchor]
minimum_serial = 2
[anchor.roots]
threshold = 1
[anchor.roots.keys]
test_root = "{}"
[anchor.policy_admins]
threshold = 1
[anchor.policy_admins.keys]
test_admin = "{}"
"#,
            Self::public(&self.root),
            Self::public(admin),
        )
    }

    pub(super) fn body(&self) -> String {
        format!(
            r#"schema = "afl-trust/1"
serial = 2
expires_at = "2099-12-01T00:00:00Z"
[principals."principal:test-owner"]
pubkey = "{}"
[owners]
maintainers = ["principal:test-owner"]

[workflows.quick_pr_check]
repositories = ["example/test-only"]
allowed_ops = ["@af/git@1.fetch_pr@1", "@af/git@1.merge@1", "@std/agent@1.run@1", "@std/control@1.decide@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."@af/git@1"]
allowed_ops = ["fetch_pr", "merge"]
allowed_effect_classes = ["read_only", "reconcilable_mutation"]
allowed_attestations = ["observation"]
[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]
"#,
            Self::public(&self.owner),
        )
    }

    pub(super) fn sign(&self, body: &str) -> String {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::Signer as _;

        // Independent wire preimage for these ASCII fixture keys. Populate the
        // optional fields the lifecycle wire format includes as null or empty.
        let table: toml::Table = toml::from_str(body).unwrap();
        let mut wire = serde_json::to_value(&table).unwrap();
        for name in [
            "identity_directory",
            "payee_directory",
            "requester_delegates",
        ] {
            wire[name] = serde_json::json!({});
        }
        for workflow in wire["workflows"].as_object_mut().unwrap().values_mut() {
            let workflow = workflow.as_object_mut().unwrap();
            for (field, default) in [
                ("sole_operator", Value::Null),
                ("protected_group", Value::Null),
                ("all_of_groups", serde_json::json!([])),
            ] {
                workflow.entry(field).or_insert(default);
            }
        }
        for package in wire["packages"].as_object_mut().unwrap().values_mut() {
            package["max_output_trust"] = Value::Null;
            package
                .as_object_mut()
                .unwrap()
                .entry("protected_paths")
                .or_insert(serde_json::json!([]));
            if package.get("allowed_attestations").is_none() {
                package["allowed_attestations"] = serde_json::json!([]);
            }
        }
        let bytes = af_store::canonicalize(&wire).unwrap();
        assert_eq!(
            bytes,
            afl_ir::trust::VerifiedTrust::signing_bytes(body).unwrap()
        );
        let signature =
            |key: &ed25519_dalek::SigningKey| URL_SAFE_NO_PAD.encode(key.sign(&bytes).to_bytes());
        format!(
            r#"root_signatures = [{{signer = "test_root", signature = "ed25519:{}"}}]
policy_admin_signatures = [{{signer = "test_admin", signature = "ed25519:{}"}}]
{body}"#,
            signature(&self.root),
            signature(&self.admin),
        )
    }
}

pub(super) fn simulated_call_suite(scenario: &str, mocks: Value, expect: Value) -> Value {
    serde_json::json!({
        "schema": "afl/sim-suite@2",
        "scenario": scenario,
        "mocks_mode": "strict",
        "policy": {},
        "trust": {"owners": {}},
        "cases": [{
            "name": "single simulated call",
            "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
            "inputs": {},
            "mocks": mocks,
            "expect": expect
        }]
    })
}

pub(super) fn offline_compilation_authenticates_trust_and_applies_signed_ceilings(
    run_cli: impl Fn(&Path, &[&str]) -> Output,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixture = TrustFixture::new();
    let body = fixture.body();
    let trust = fixture.sign(&body);
    let host = fixture.host("", &fixture.admin);
    let policy = "schema = \"afl/policy@9\"\nallowed_repos = ['example/test-only']\n";
    let policy_path = root.join("policy.toml");
    std::fs::write(&policy_path, policy).unwrap();
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    std::fs::write(root.join("trust.toml"), &trust).unwrap();
    refuses(
        run_cli(root, &["check", "quick.afl", "--trust", "trust.toml"]),
        3,
        "machine admission policy",
    );
    let run = |verb: &str, file: &str, anchor: &str, json: bool| {
        std::fs::write(root.join("anchor.toml"), anchor).unwrap();
        let digest = format!("sha256:{}", sha256_hex(anchor.as_bytes()));
        let mut args = vec![
            verb,
            file,
            "--trust",
            "trust.toml",
            "--trust-anchor",
            "anchor.toml",
            "--trust-anchor-digest",
            &digest,
            "--policy",
            "policy.toml",
        ];
        if json {
            args.push("--json");
        }
        run_cli(root, &args)
    };

    // Compile symbolically as well as with authenticated trust.
    let compiled = success(run("compile", "quick.afl", &host, false));
    assert_eq!(compiled, success(run_cli(root, &["compile", "quick.afl"])));
    std::fs::write(root.join("quick.ir.json"), compiled).unwrap();
    for verb in ["check", "validate"] {
        for file in ["quick.afl", "quick.ir.json"] {
            success(run(verb, file, &host, false));
        }
    }
    refuses(
        run(
            "check",
            "quick.ir.json",
            &fixture.host("", &fixture.owner),
            false,
        ),
        3,
        "invalid trust signature",
    );
    refuses(
        run(
            "validate",
            "quick.afl",
            &fixture.host("", &fixture.root),
            false,
        ),
        3,
        "distinct keys",
    );
    refuses(
        run(
            "compile",
            "quick.afl",
            &fixture.host(r#""test_root""#, &fixture.admin),
            false,
        ),
        3,
        "revoked trust signer",
    );
    let denied = [
        (body.replace("2099-12-01", "2000-12-01"), "expired"),
        (body.replace("serial = 2", "serial = 1"), "serial"),
        (
            body.replace("reconcilable_mutation", "cas_mutation"),
            "signed package ceiling",
        ),
    ];
    for (body, message) in denied {
        std::fs::write(root.join("trust.toml"), fixture.sign(&body)).unwrap();
        refuses(run("validate", "quick.ir.json", &host, false), 3, message);
    }
    std::fs::write(root.join("trust.toml"), &trust).unwrap();

    let impossible = QUICKSTART.replace("quorum: 1", "quorum: 2");
    std::fs::write(root.join("quick.afl"), &impossible).unwrap();
    let symbolic = success(run_cli(root, &["compile", "quick.afl"]));
    std::fs::write(root.join("quick.ir.json"), symbolic).unwrap();
    let failure = run("compile", "quick.afl", &host, true);
    assert_eq!(failure.status.code(), Some(1));
    let diagnostics: Value = serde_json::from_slice(&failure.stdout).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &diagnostics);
    assert_eq!(diagnostics["diagnostics"][0]["code"], "E0503");
    for verb in ["check", "validate"] {
        for file in ["quick.afl", "quick.ir.json"] {
            let failure = run(verb, file, &host, true);
            assert_eq!(failure.status.code(), Some(1));
            assert_eq!(
                serde_json::from_slice::<Value>(&failure.stdout).unwrap(),
                diagnostics
            );
        }
    }

    // A signed allowlist constrains both the policy file and concrete call arguments.
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    std::fs::write(
        root.join("quick.ir.json"),
        success(run("compile", "quick.afl", &host, false)),
    )
    .unwrap();
    std::fs::write(
        &policy_path,
        policy.replace("example/test-only", "elsewhere/repo"),
    )
    .unwrap();
    for verb in ["check", "compile", "validate"] {
        refuses(
            run(verb, "quick.afl", &host, false),
            3,
            "outside signed workflow repository scope",
        );
    }
    for verb in ["check", "validate"] {
        refuses(
            run(verb, "quick.ir.json", &host, false),
            3,
            "outside signed workflow repository scope",
        );
    }
    std::fs::write(&policy_path, policy).unwrap();

    let observer = r#"afl 1
import "@af/git@1" as git
workflow quick_pr_check {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits {
    max_active_wall: 1m
    max_wall: 1m
  }
  step diff = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", timeout: 1s)
  outputs { diff_ref: diff.diff_ref }
}
"#;
    std::fs::write(root.join("quick.afl"), observer).unwrap();
    let granted: Value =
        serde_json::from_str(&success(run("compile", "quick.afl", &host, false))).unwrap();
    let limited_body = body.replace(
        r#"allowed_attestations = ["observation"]"#,
        "allowed_attestations = []",
    );
    std::fs::write(root.join("trust.toml"), fixture.sign(&limited_body)).unwrap();
    let limited_text = success(run("compile", "quick.afl", &host, false));
    let limited: Value = serde_json::from_str(&limited_text).unwrap();
    let completion = |doc: &Value| {
        doc["ir"]["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["path"] == "diff")
            .unwrap()["operands"]["completion"]
            .clone()
    };
    assert_eq!(completion(&granted), "VerifiedOp");
    assert_eq!(completion(&limited), "Untrusted");
    assert_eq!(granted["ir"]["outputs"][0]["value"]["trust"], "VerifiedOp");
    assert_eq!(limited["ir"]["outputs"][0]["value"]["trust"], "Untrusted");
    std::fs::write(root.join("limited.ir.json"), limited_text).unwrap();
    std::fs::write(
        root.join("granted.ir.json"),
        serde_json::to_vec(&granted).unwrap(),
    )
    .unwrap();
    for verb in ["check", "validate"] {
        success(run(verb, "quick.afl", &host, false));
        success(run(verb, "limited.ir.json", &host, false));
        refuses(
            run(verb, "granted.ir.json", &host, false),
            1,
            "verified identity lowering",
        );
    }
    std::fs::write(root.join("trust.toml"), &trust).unwrap();
    let literal = |repo| observer.replace("repo: in.repo", &format!("repo: \"{repo}\""));
    std::fs::write(root.join("quick.afl"), literal("example/test-only")).unwrap();
    success(run("compile", "quick.afl", &host, false));
    let outside = literal("elsewhere/repo");
    std::fs::write(root.join("quick.afl"), outside).unwrap();
    for verb in ["check", "compile", "validate"] {
        refuses(
            run(verb, "quick.afl", &host, false),
            3,
            "signed workflow scope",
        );
    }
    std::fs::write(
        root.join("granted.ir.json"),
        success(run_cli(root, &["compile", "quick.afl"])),
    )
    .unwrap();
    for verb in ["check", "validate"] {
        refuses(
            run(verb, "granted.ir.json", &host, false),
            3,
            "signed workflow scope",
        );
    }

    // A required slot and the quorum cannot both count the same principal.
    let overlapping = r#"afl 1
workflow quick_pr_check {
  step vote = decide(
    choice: ["approve", "reject"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    require: [policy.maintainers],
    expires: 1h
  )
}
"#;
    std::fs::write(root.join("quick.afl"), overlapping).unwrap();
    let failure = run("check", "quick.afl", &host, true);
    assert_eq!(failure.status.code(), Some(1));
    assert!(out(&failure).contains("cannot be satisfied by distinct principals"));
    assert!(!root.join("state").exists());
    assert!(!root.join("data").exists());
}

// Capture the immutable object IDs from a disposable repository before authoring mocks.
fn git_deletion_evidence(path: &str) -> (String, String, Value) {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Map, json};
    use std::process::Command;

    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", err(&output));
        output.stdout
    };
    let rev = |reference| {
        String::from_utf8(git(&["rev-parse", reference]))
            .unwrap()
            .trim()
            .to_owned()
    };
    git(&["init", "--object-format=sha1", "-b", "main"]);
    let file = repo.path().join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "removed content\n").unwrap();
    git(&["add", "--", path]);
    git(&["commit", "-m", "base"]);
    git(&["switch", "--detach"]);
    git(&["rm", "--", path]);
    git(&["commit", "-m", "sample deletion"]);
    let base = rev("refs/heads/main");
    let head = rev("HEAD");
    let reachable =
        String::from_utf8(git(&["rev-list", "--objects", "--no-object-names", "HEAD"])).unwrap();
    let head_tree = rev("HEAD^{tree}");
    let mut objects = Map::new();
    for oid in reachable.lines().chain(std::iter::once(head_tree.as_str())) {
        let kind = String::from_utf8(git(&["cat-file", "-t", oid])).unwrap();
        let kind = kind.trim();
        let bytes = git(&["cat-file", kind, oid]);
        objects.insert(
            format!("sha1:{oid}"),
            json!({"kind": kind, "data": URL_SAFE_NO_PAD.encode(bytes)}),
        );
    }
    (
        format!("sha1:{base}"),
        format!("sha1:{head}"),
        Value::Object(objects),
    )
}

pub(super) fn signed_policy_binds_each_mutation_to_protected_patterns_and_required_groups(
    run_cli: impl Fn(&Path, &[&str]) -> Output,
) {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixture = TrustFixture::new();
    let ci = ed25519_dalek::SigningKey::from_bytes(&[44; 32]);
    let second_owner = ed25519_dalek::SigningKey::from_bytes(&[55; 32]);
    let body = fixture.body()
        .replace("[owners]", &format!(
            "[principals.\"principal:test-ci\"]\npubkey = \"{}\"\n[principals.\"principal:test-second-owner\"]\npubkey = \"{}\"\n[owners]\nci_owners = [\"principal:test-ci\"]",
            TrustFixture::public(&ci),
            TrustFixture::public(&second_owner),
        ))
        .replace("protected_paths = []", "protected_paths = [\".github/**\"]\nprotected_group = \"ci_owners\"")
        .replace("allowed_ops = [\"fetch_pr\", \"merge\"]", "allowed_ops = [\"fetch_pr\", \"merge\"]\nprotected_paths = [\"build.rs\"]");
    let anchor = fixture.host("", &fixture.admin);
    let anchor_digest = format!("sha256:{}", sha256_hex(anchor.as_bytes()));
    std::fs::write(root.join("anchor.toml"), &anchor).unwrap();
    std::fs::write(
        root.join("policy.toml"),
        "schema = \"afl/policy@9\"\nallowed_repos = ['example/test-only']\n",
    )
    .unwrap();
    let run_with_anchor = |verb: &str, file: &str, anchor_name: &str, anchor_digest: &str| {
        let mut args = vec![
            verb,
            file,
            "--trust",
            "trust.toml",
            "--trust-anchor",
            anchor_name,
            "--trust-anchor-digest",
            anchor_digest,
            "--policy",
            "policy.toml",
        ];
        if verb == "test" {
            args.push("--json");
        }
        run_cli(root, &args)
    };
    let run = |verb, file| run_with_anchor(verb, file, "anchor.toml", &anchor_digest);
    let write = |source: &str, body: &str| {
        std::fs::write(root.join("fixture.afl"), source).unwrap();
        std::fs::write(root.join("trust.toml"), fixture.sign(body)).unwrap();
    };
    let compiled = || {
        let encoded = success(run("compile", "fixture.afl"));
        std::fs::write(root.join("fixture.ir.json"), &encoded).unwrap();
        success(run("check", "fixture.ir.json"));
        let document: Value = serde_json::from_str(&encoded).unwrap();
        valid(&validator("afl-compilation-v8.json"), &document);
        let ir = afl_ir::Ir::parse_identity(&document["ir"].to_string()).unwrap();
        let mut ops = ir.opcodes.into_iter();
        let vote = ops.find(|op| op.op == "decide").unwrap();
        let call = ops.find(|op| op.path == "merged").unwrap();
        assert_eq!(
            call.operands["protected_path_policy"],
            json!({
                "patterns": [".github/**", "build.rs"], "require_group": "ci_owners"
            })
        );
        (call, vote.operands["authority"].clone())
    };
    let simulate = |name: &str,
                    path: &str,
                    evidence: &str,
                    keys: &[(&str, &ed25519_dalek::SigningKey)],
                    status: &str,
                    error: Option<&str>| {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::Signer as _;

        let compilation: Value =
            serde_json::from_slice(&std::fs::read(root.join("fixture.ir.json")).unwrap()).unwrap();
        let decision = compilation["ir"]["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["op"] == "decide")
            .unwrap();
        let frame = decision["path"].as_str().unwrap();
        let repo = "example/test-only";
        let ordinary = "src/lib.rs";
        let (captured_base, head, objects) = git_deletion_evidence(path);
        let base_ref = if evidence == "wrong base ref" {
            "other"
        } else {
            "main"
        };
        let base = if evidence == "substituted valid base" {
            &head
        } else {
            &captured_base
        };
        let capture = json!({
            "schema": "afl/sim-repository-capture@1",
            "repo": if evidence == "wrong captured repository" { "other/repository" } else { repo },
            "base_ref": "refs/heads/main",
            "base_sha": captured_base,
            "head_sha": if evidence == "wrong captured head" { &captured_base } else { &head },
        });
        valid(&validator("afl-sim-repository-capture-v1.json"), &capture);
        let mut anchor_with_capture: toml::Table = toml::from_str(&anchor).unwrap();
        anchor_with_capture.insert(
            "simulation_repositories".into(),
            toml::Value::try_from(vec![capture]).unwrap(),
        );
        let encoded = toml::to_string(&anchor_with_capture).unwrap();
        let capture = if evidence == "missing capture" {
            &anchor
        } else {
            &encoded
        };
        let capture_digest = format!("sha256:{}", sha256_hex(capture.as_bytes()));
        std::fs::write(root.join("captured-anchor.toml"), capture).unwrap();
        let mut diff = json!({
            "schema": "afl/sim-cumulative-diff@2", "repo": repo,
            "base_sha": base, "head_sha": head, "objects": objects,
        });
        match evidence {
            "wrong repository" => diff["repo"] = json!("other/repository"),
            "missing object" => {
                diff["objects"]
                    .as_object_mut()
                    .unwrap()
                    .remove(base)
                    .unwrap();
            }
            "forged base" => diff["objects"][base] = diff["objects"][&head].clone(),
            _ => {}
        }
        // ASCII keys and JSON strings/objects permit independent JCS encoding.
        let digest = |mut value: Value| {
            value.sort_all_objects();
            format!("sha256:{}", sha256_hex(value.to_string().as_bytes()))
        };
        let diff_digest = digest(diff.clone());
        if evidence == "tampered evidence" {
            diff["head_sha"] = json!(base);
        }
        let started_by = "principal:test-requester";
        let start_time = "2026-01-01T00:00:00Z";
        let inputs = json!({"repo":repo,"head_sha":head,"pr_number":1});
        let pin = &compilation["ir"]["ir_digest"];
        let run_digest = digest(json!({
            "domain": "afl/sim-run@1", "pin_digest": pin,
            "scenario": "fixture.afl", "case": name, "started_by": started_by,
            "requested_by": null, "start_time": start_time, "inputs": inputs, "seed": 1,
        }));
        let run_id = format!("run_{}", &run_digest[7..]);
        let frame_key = format!("fk1:{frame}");
        let nonce = digest(json!([run_id, frame_key, frame, "0"]));
        let mut arguments = json!({
            "repo": repo, "base_branch": base_ref, "pr_number": {"$i64":"1"},
            "base_sha": {"$digest":base}, "head_sha": {"$digest":head},
            "diff_digest": {"$digest":diff_digest}, "review_summary": "approved fixture",
        });
        arguments.sort_all_objects();
        let authority = &decision["operands"]["authority"];
        let mut wire = json!({
            "schema": "afl/signed-decision@3",
            "pin_digest": pin,
            "run_id": run_id, "frame_key": frame_key,
            "decide_step_id": frame.rsplit('/').next().unwrap(), "nonce": format!("n_{}", &nonce[7..]),
            "expires_at_ms": {"$i64": "1767312000000"},
            "authority": {
                "quorum": {"group": authority["quorum"]["group"], "k": {"$i64": authority["quorum"]["k"].to_string()}},
                "require_groups": authority["require_groups"], "all_of_groups": authority["all_of_groups"],
                "exclude_principals_digest": digest(json!([started_by])), "allow_self_approval": false,
            },
            "authorized_choices": ["approve"], "choice": "approve",
            "prompt_digest": digest(json!({"prompt": null, "payload_digest": null})),
            "consumer_binding": {"op_id": "@af/git@1.merge@1", "args_jcs": arguments.to_string()},
        });
        if evidence == "wrong pin" {
            wire["pin_digest"] = json!(format!("sha256:{}", "0".repeat(64)));
        }
        if matches!(evidence, "wrong version" | "historical wire") {
            wire["schema"] = json!("afl/signed-decision@2");
        }
        if evidence == "historical wire" {
            wire["authority"] = json!({
                "role": "maintainer",
                "group": authority["quorum"]["group"],
                "quorum_k": {"$i64": authority["quorum"]["k"].to_string()},
                "exclude_principals_digest": digest(json!([started_by])),
            });
        }
        wire.sort_all_objects();
        let bytes = wire.to_string();
        let signatures = keys
            .iter()
            .map(|(signer, key)| {
                let preimage = if evidence == "invalid signature" {
                    "invalid"
                } else {
                    &bytes
                };
                let signature = format!(
                    "ed25519:{}",
                    URL_SAFE_NO_PAD.encode(key.sign(preimage.as_bytes()).to_bytes())
                );
                ((*signer).to_owned(), json!(signature))
            })
            .collect::<serde_json::Map<_, _>>();
        let mut mocks = json!({
            "diff": {
                "title": "Fixture change", "changed_files_summary": ordinary,
                "diff_ref": format!("artifact:{diff_digest}@text/x-patch:42"),
                "base_branch": base_ref, "base_sha": base, "diff_digest": diff_digest,
                "contributors": [started_by], "touches_protected_paths": false,
            },
            "report": {"blockers": 0, "summary": "approved fixture"},
            (frame): {"decision": "approve"},
        });
        if evidence != "missing signature" {
            mocks[frame]["decision_proof"] = json!({
                "schema": "afl/sim-decision-proof@2", "signatures": signatures
            });
        }
        // The mock is loaded before path admission, but dispatch still requires the proof.
        if status == "succeeded" || error == Some("E0401") {
            mocks["merged"] = json!({"commit_sha": head});
        }
        let mut suite = simulated_call_suite("fixture.afl", mocks, json!({"status":status}));
        suite["policy"] =
            json!({"allowed_repos": [repo], "max_dev_rounds": 3, "max_research_experiments": 6});
        let case = &mut suite["cases"][0];
        case["name"] = json!(name);
        case["run_meta"] = json!({"started_by": started_by, "start_time": start_time});
        case["inputs"] = inputs;
        if let Some(error) = error {
            case["expect"]["error_code"] = json!(error);
        }
        if evidence != "missing evidence" {
            case["cumulative_diff_proofs"] = json!({ (diff_digest): diff });
        }
        suite["schema"] = json!("afl/sim-suite@2");
        valid(&validator("afl-sim-suite-v2.json"), &suite);
        std::fs::write(root.join("fixture.afl.sim.json"), suite.to_string()).unwrap();
        if evidence == "unpinned capture" {
            let output = run_with_anchor(
                "test",
                "fixture.afl",
                "captured-anchor.toml",
                &anchor_digest,
            );
            assert_eq!(output.status.code(), Some(3));
            assert!(out(&output).contains("trust anchor digest mismatch"));
            return;
        }
        let output = run_with_anchor(
            "test",
            "fixture.afl",
            "captured-anchor.toml",
            &capture_digest,
        );
        assert!(
            output.status.success(),
            "{name}: {} {}",
            err(&output),
            out(&output)
        );
        let report: Value = serde_json::from_str(&out(&output)).unwrap();
        let case = &report["suites"][0]["cases"][0];
        if matches!(
            evidence,
            "missing capture"
                | "wrong captured repository"
                | "wrong base ref"
                | "substituted valid base"
                | "wrong captured head"
        ) {
            assert_eq!(
                case["detail"],
                "missing or mismatched authenticated repository capture"
            );
        }
        if evidence == "forged base" {
            assert!(
                case["detail"]
                    .as_str()
                    .unwrap()
                    .contains("Git object digest mismatch")
            );
        }
        if evidence == "missing object" {
            assert!(
                case["detail"]
                    .as_str()
                    .unwrap()
                    .contains("missing Git object")
            );
        }

        assert_eq!(
            case["counts"]["remote_mutations"],
            u64::from(status == "succeeded"),
            "{name}"
        );
        assert_eq!(
            case["counts"]["receipts_consumed"],
            u64::from(status == "succeeded"),
            "{name}"
        );
    };
    let owner = ("principal:test-owner", &fixture.owner);
    let ordinary_body = body.replace(
        "minimum_quorum = 1",
        "minimum_quorum = 1\nsole_operator = \"principal:test-owner\"",
    );
    write(QUICKSTART, &ordinary_body);
    let (ordinary, authority) = compiled();
    assert_eq!(authority["quorum"]["k"], 1);
    let verify = afl_ir::trust::check_protected_paths;
    verify(&ordinary, &authority, Some(&["src/lib.rs".into()])).unwrap();
    for path in [".github/workflows/check.yml", "build.rs"] {
        assert!(
            verify(&ordinary, &authority, Some(&[path.into()]))
                .unwrap_err()
                .contains("ci_owners")
        );
    }
    assert!(verify(&ordinary, &authority, None).is_err());
    for (name, path, evidence, status, error) in [
        (
            "ordinary owner approval",
            "src/lib.rs",
            "",
            "succeeded",
            None,
        ),
        (
            "protected deletion",
            ".github/workflows/check.yml",
            "",
            "failed",
            Some("E0401"),
        ),
        (
            "package protected deletion",
            "build.rs",
            "",
            "failed",
            Some("E0401"),
        ),
        (
            "missing evidence",
            "src/lib.rs",
            "missing evidence",
            "failed",
            Some("E0401"),
        ),
        (
            "digest mismatch",
            "src/lib.rs",
            "tampered evidence",
            "failed",
            Some("E0401"),
        ),
        (
            "repository mismatch",
            "src/lib.rs",
            "wrong repository",
            "failed",
            Some("E0401"),
        ),
        (
            "missing Git object",
            "src/lib.rs",
            "missing object",
            "failed",
            Some("E0401"),
        ),
        (
            "re-signed fixture with an unauthenticated base commit",
            ".github/workflows/check.yml",
            "forged base",
            "failed",
            Some("E0401"),
        ),
        (
            "cross-version signature",
            "src/lib.rs",
            "wrong version",
            "failed",
            Some("E0506"),
        ),
        (
            "missing signature",
            "src/lib.rs",
            "missing signature",
            "failed",
            Some("E0506"),
        ),
        (
            "different IR pin",
            "src/lib.rs",
            "wrong pin",
            "failed",
            Some("E0506"),
        ),
        (
            "invalid signature",
            "src/lib.rs",
            "invalid signature",
            "failed",
            Some("E0506"),
        ),
    ] {
        simulate(name, path, evidence, &[owner], status, error);
    }
    for evidence in [
        "missing capture",
        "wrong captured repository",
        "wrong base ref",
        "substituted valid base",
        "wrong captured head",
        "unpinned capture",
    ] {
        simulate(
            evidence,
            ".github/workflows/check.yml",
            evidence,
            &[owner],
            "failed",
            Some("E0401"),
        );
    }
    let mut stripped: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("fixture.ir.json")).unwrap())
            .unwrap();
    let call = stripped["ir"]["opcodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|op| op["path"] == "merged")
        .unwrap();
    call["operands"]
        .as_object_mut()
        .unwrap()
        .remove("protected_path_policy");
    rehash_ir(&mut stripped);
    std::fs::write(root.join("fixture.ir.json"), stripped.to_string()).unwrap();
    refuses(
        run("check", "fixture.ir.json"),
        1,
        "verified identity lowering",
    );

    let protected_body = body
        .replace(
            "maintainers = [\"principal:test-owner\"]",
            "maintainers = [\"principal:test-owner\", \"principal:test-second-owner\"]",
        )
        .replace("minimum_quorum = 1", "minimum_quorum = 2")
        .replace("required_groups = []", "required_groups = [\"ci_owners\"]");
    let protected = QUICKSTART.replace(
        "  step merged = call",
        r#"  step vote = decide(
    choice: ["approve"]
    authorized_choices: ["approve"]
    quorum: 2 of policy.maintainers
    require: [policy.ci_owners]
    exclude: [diff.contributors, run.started_by]
    expires: 24h
    bind: [in.repo, in.pr_number, diff.base_branch, diff.base_sha, in.head_sha, diff.diff_digest, report.summary]
  )
  require vote is "approve" else cancel("declined")
  step merged = call"#,
    ).replace(
        "  ) with approval(policy.maintainers, quorum: 1, exclude: [diff.contributors], expires: 24h)",
        "    endorse_with: vote\n  )",
    );
    write(&protected, &protected_body);
    let (call, authority) = compiled();
    assert_eq!(authority["quorum"]["k"], 2);
    assert_eq!(authority["require_groups"], json!(["ci_owners"]));
    verify(&call, &authority, Some(&["build.rs".into()])).unwrap();

    let second = ("principal:test-second-owner", &second_owner);
    simulate(
        "protected independent approval",
        "build.rs",
        "",
        &[owner, second, ("principal:test-ci", &ci)],
        "succeeded",
        None,
    );
    simulate(
        "protected approval requires fresh version-three signing",
        "build.rs",
        "historical wire",
        &[owner, second, ("principal:test-ci", &ci)],
        "failed",
        Some("E0506"),
    );
    simulate(
        "protected missing CI approval",
        "build.rs",
        "",
        &[owner, second],
        "cancelled",
        None,
    );

    let missing_group = protected.replace("    require: [policy.ci_owners]\n", "");
    write(&missing_group, &protected_body);
    refuses(
        run("compile", "fixture.afl"),
        1,
        "signed workflow quorum policy",
    );

    let weak_quorum = protected.replace("quorum: 2", "quorum: 1");
    write(&weak_quorum, &protected_body);
    refuses(
        run("compile", "fixture.afl"),
        1,
        "signed workflow quorum policy",
    );

    let tag = r#"afl 1
import "@af/git@1" as git
workflow quick_pr_check {
  limits { max_active_wall: 1s, max_wall: 1s }
  step mark = call git.tag@1(repo: "example/test-only", sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", timeout: 10ms)
}
"#;
    let tag_body = fixture
        .body()
        .replace("@af/git@1.merge@1", "@af/git@1.tag@1")
        .replace("\"fetch_pr\", \"merge\"", "\"fetch_pr\", \"tag\"");
    write(tag, &tag_body);
    refuses(
        run("compile", "fixture.afl"),
        1,
        "mutation requires a decision",
    );
}
