use crate::common::{af, err, out, sha256_hex};
use crate::schemas::{valid, validator};
use serde_json::Value;
use std::path::PathBuf;

const QUICKSTART: &str = include_str!("../../../afl-lang/tests/fixtures/quickstart.afl");
const MISSING: &str = include_str!("../../../afl-ir/tests/fixtures/missing-authorized-choices.afl");

#[test]
fn generated_reference_lists_the_offline_commands_and_their_effects() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let help = |args: &[&str]| {
        let output = af().current_dir(dir.path()).args(args).output().unwrap();
        serde_json::from_str::<Value>(&success(output)).unwrap()
    };
    let document = help(&["help", "lang", "--json"]);
    assert_eq!(document, help(&["help", "--json", "lang"]));
    valid(&validator("command-catalog-v1.json"), &document);
    assert_eq!(document["scope"], "af lang");

    let expected = [
        ("af lang", None),
        (
            "af lang init",
            Some(json!([{"state": "files", "when": null}])),
        ),
        ("af lang pkg", None),
        (
            "af lang pkg lock",
            Some(json!([{"state": "files", "when": null}])),
        ),
        ("af lang pkg add", Some(json!([]))),
        ("af lang pkg export", Some(json!([]))),
        ("af lang pkg mirror", Some(json!([]))),
        ("af lang pkg import", Some(json!([]))),
        ("af lang validate", Some(json!([]))),
        ("af lang check", Some(json!([]))),
        ("af lang compile", Some(json!([]))),
        ("af lang test", Some(json!([]))),
        ("af lang dev", Some(json!([]))),
        ("af lang explain", Some(json!([]))),
        ("af lang help", Some(json!([]))),
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        (
            "af lang trust-dev-init",
            Some(json!([{"state": "files", "when": null}])),
        ),
        (
            "af lang auth-challenge",
            Some(json!([{"state": "store", "when": null}])),
        ),
        (
            "af lang pin",
            Some(json!([{"state": "store", "when": null}])),
        ),
        (
            "af lang start",
            Some(json!([{"state": "store", "when": null}])),
        ),
        ("af lang status", Some(json!([]))),
        ("af lang wait", Some(json!([]))),
        (
            "af lang decide",
            Some(json!([{"state": "store", "when": "--choice"}])),
        ),
        (
            "af lang resume",
            Some(json!([{"state": "store", "when": null}])),
        ),
        ("af lang restart", Some(json!([]))),
        (
            "af lang merge",
            Some(json!([{"state": "store", "when": null}, {"state": "remote", "when": null}])),
        ),
        ("af lang run-report", None),
        ("af lang run-report preimage", Some(json!([]))),
        ("af lang run-report attach", Some(json!([]))),
        ("af lang run-report verify", Some(json!([]))),
=======
        ("af lang restart", Some(json!([]))),
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    ];
    let commands = document["commands"].as_array().unwrap();
    assert_eq!(commands.len(), expected.len());
    for (command, (name, writes)) in commands.iter().zip(expected) {
        assert_eq!(command["command"], name);
        assert_eq!(command["runnable"], writes.is_some());
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        let human = if name == "af lang merge" {
            json!([{"need": "approval", "when": null}])
        } else {
            json!([])
        };
        let effects = writes.map_or(Value::Null, |writes| {
            json!({"tokens": "free", "charges_when": null, "writes": writes, "human": human})
        });
=======
        let effects = writes.map_or(
            Value::Null,
            |writes| json!({"tokens": "free", "charges_when": null, "writes": writes, "human": []}),
        );
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        assert_eq!(command["effects"], effects, "{name}");
    }
}

#[test]
fn check_and_compile_quickstart_are_offline() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("quick.afl");
    std::fs::write(&file, QUICKSTART).unwrap();
    // AF state and data paths are writable but initially absent. A pinned
    // release selector would fail if these commands entered self-management.
    let state = dir.path().join("state");
    let data = dir.path().join("data");
    let run = |args: &[&str]| {
        af().current_dir(dir.path())
            .env("AF_VERSION", "unavailable")
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .args(args)
            .output()
            .unwrap()
    };
    let check = run(&["lang", "check", "--json", "quick.afl"]);
    assert!(check.status.success(), "{}", err(&check));
    let reordered = run(&["lang", "check", "quick.afl", "--json"]);
    assert!(reordered.status.success(), "{}", err(&reordered));
    assert_eq!(check.stdout, reordered.stdout);
    let check: Value = serde_json::from_str(&out(&check)).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &check);
    assert_eq!(check["schema"], "afl/diagnostics@1");
    assert_eq!(check["error_count"], 0);
    let compile = run(&["lang", "compile", "quick.afl", "--opt=none", "--json"]);
    assert!(compile.status.success(), "{}", err(&compile));
    let default_output = run(&["lang", "compile", "--opt=none", "quick.afl"]);
    assert!(default_output.status.success(), "{}", err(&default_output));
    assert_eq!(compile.stdout, default_output.stdout);
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    let compile: Value = serde_json::from_str(&out(&compile)).unwrap();
=======
    let fresh = tempfile::tempdir().unwrap();
    std::fs::write(fresh.path().join("quick.ir.json"), &compile.stdout).unwrap();
    let compile: Value = serde_json::from_str(&out(&compile)).unwrap();
    valid(&validator("afl-compilation-v2.json"), &compile);
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    valid(&validator("afl-ir-v1.json"), &compile["ir"]);
    valid(&validator("afl-sourcemap-v1.json"), &compile["source_map"]);
    assert_eq!(compile["ir"]["schema"], "afl/ir@1");
    assert_eq!(
        compile["source_map"]["source_digest"],
        check["source_digest"]
    );
    assert_eq!(compile["source_map"]["schema"], "afl/sourcemap@1");
    assert_eq!(
        compile["ir"]["ir_digest"],
        compile["source_map"]["ir_digest"]
    );
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    assert!(!state.exists());
    assert!(!data.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
=======
    for verb in ["check", "validate"] {
        let portable = run_in_offline_directory(fresh.path(), &[verb, "quick.ir.json", "--json"]);
        let verified: Value = serde_json::from_str(&success(portable)).unwrap();
        assert_eq!(verified, check);
    }
    assert!(!state.exists());
    assert!(!data.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(fresh.path()).unwrap().count(), 1);
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

#[test]
fn check_and_compile_report_the_same_static_diagnostic_and_exit() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tag.afl");
    std::fs::write(&file, MISSING).unwrap();
    let run = |verb| {
        af().args(["lang", verb, "--json"])
            .arg(&file)
            .output()
            .unwrap()
    };
    let check = run("check");
    let compile = run("compile");
    assert_eq!(check.status.code(), Some(1));
    assert_eq!(compile.status.code(), Some(1));
    assert_eq!(out(&check), out(&compile));
    let check: Value = serde_json::from_str(&out(&check)).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &check);
    assert_eq!(check["diagnostics"][0]["code"], "E0506");
}

fn lang(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    af().current_dir(dir)
        .arg("lang")
        .args(args)
        .output()
        .unwrap()
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
fn run_in_offline_directory(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    af().current_dir(dir)
        .env("AF_VERSION", "unavailable")
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .arg("lang")
        .args(args)
        .output()
        .unwrap()
}

>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
fn sim_fixtures() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .join("crates/afl-lang/tests/fixtures")
}

const ISSUE_SUITE: &str =
    include_str!("../../../afl-lang/tests/fixtures/af-dev-issue.afl.sim.json");
const REVIEW_SUITE: &str =
    include_str!("../../../afl-lang/tests/fixtures/review-pipeline.afl.sim.json");
const REVIEW_SOURCE: &str = include_str!("../../../afl-lang/tests/fixtures/review-pipeline.afl");

fn simulate(args: &[&str]) -> std::process::Output {
    af().args(["lang", "test", "--json"])
        .args(args)
        .output()
        .unwrap()
}

fn success(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        err(&output),
        out(&output)
    );
    out(&output)
}

fn refuses(output: std::process::Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{}", out(&output));
    assert!(err(&output).contains(message), "{}", err(&output));
}

#[test]
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
fn publication_report_tooling_runs_offline_and_redacts_parse_errors() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let help = success(lang(root, &["run-report", "--help"]));
    for command in ["preimage", "attach", "verify"] {
        assert!(help.contains(command), "{help}");
    }
    let verify_help = success(lang(root, &["run-report", "verify", "--help"]));
    let merge_help = success(lang(root, &["merge", "--help"]));
    for help in [&verify_help, &merge_help] {
        assert!(help.contains("--head-ref"), "{help}");
        assert!(help.contains("--trust-anchor"), "{help}");
    }
    assert!(merge_help.contains("--merge-login"), "{merge_help}");
    let token = "sensitive-untrusted-input";
    std::fs::write(root.join("payload.json"), token).unwrap();
    let output = lang(root, &["run-report", "preimage", "payload.json"]);
    assert!(!err(&output).contains(token));
    refuses(output, 3, "AFL run report refused");
}

#[test]
=======
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
fn init_preserves_occupied_directory_and_lock_reproduces_offline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("notes.txt"), "keep me").unwrap();
    let init = [
        "init",
        "--json",
        "quick.afl",
        "--from",
        "@af/review/quick_pr_check",
    ];
    let reply: Value = serde_json::from_str(&success(lang(root, &init))).unwrap();
    assert_eq!(
        reply["files"],
        serde_json::json!([
            "quick.afl",
            "./quick.afl.sim.json",
            "./afl.env.example.toml",
            "./afl-policy.example.toml",
            "./afl-trust.example.toml",
            "./afl.lock"
        ])
    );
    assert_eq!(
        std::fs::read_to_string(root.join("quick.afl")).unwrap(),
        QUICKSTART
    );
    success(lang(root, &["validate", "--opt=none", "quick.afl"]));
    let suite: Value =
        serde_json::from_slice(&std::fs::read(root.join("quick.afl.sim.json")).unwrap()).unwrap();
    valid(&validator("afl-sim-suite-v1.json"), &suite);
    assert_eq!(suite["scenario"], "quick.afl");
    let dev: Value =
        serde_json::from_str(&success(lang(root, &["dev", "--json", "quick.afl"]))).unwrap();
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    valid(&validator("afl-sim-test-report-v1.json"), &dev);
    assert_eq!(dev["passed"], 1);
=======
    valid(&validator("afl-sim-test-report-v2.json"), &dev);
    assert_eq!(dev["passed"], 1);
    assert_eq!(dev["cost_mode"], "symbolic_local_mocks");
    assert_eq!(dev["paid_budget_verified"], false);
    let mut false_verification = dev;
    false_verification["paid_budget_verified"] = true.into();
    assert!(!validator("afl-sim-test-report-v2.json").is_valid(&false_verification));
    assert!(success(lang(root, &["test", "quick.afl"])).contains("zero-cost local mocks"));
    refuses(
        lang(root, &["test", "quick.afl", "--require-verified-budget"]),
        3,
        "requires --env with explicit provider ceilings",
    );
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea

    let lock = root.join("afl.lock");
    let original = std::fs::read(&lock).unwrap();
    let document: Value = serde_json::from_slice(&original).unwrap();
    let schema = validator("afl-lock-v1.json");
    valid(&schema, &document);
    let selectors = document["closure"]["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["selector"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        selectors,
        [
            "@af/git@1",
            "@af/github@2",
            "@af/review@1",
            "@std/agent@1",
            "@std/exec@1",
            "@std/notify@1",
            "@std/types@1",
        ]
    );

    let copy = tempfile::tempdir().unwrap();
    std::fs::write(copy.path().join("elsewhere.afl"), QUICKSTART).unwrap();
    let reply: Value = serde_json::from_str(&success(lang(
        copy.path(),
        &["pkg", "lock", "--json", "elsewhere.afl"],
    )))
    .unwrap();
    assert_eq!(
        reply,
        serde_json::json!({"lock": "./afl.lock", "closure_digest": document["closure_digest"]})
    );
    assert_eq!(
        std::fs::read(copy.path().join("afl.lock")).unwrap(),
        original
    );
    let digest = document["closure_digest"].as_str().unwrap().to_owned();
    assert!(
        afl_ir::package::load(
            &root.join("quick.afl"),
            afl_ir::package::LockMode::Pinned(&digest)
        )
        .is_ok()
    );

    let mut tampered = document;
    tampered["unexpected"] = true.into();
    assert!(!schema.is_valid(&tampered));
    std::fs::write(&lock, serde_json::to_vec(&tampered).unwrap()).unwrap();
    for verb in ["check", "compile", "test", "dev"] {
        refuses(lang(root, &[verb, "quick.afl"]), 3, "invalid afl.lock");
    }
    success(lang(root, &["pkg", "lock", "quick.afl"]));
    assert_eq!(std::fs::read(&lock).unwrap(), original);
    std::fs::remove_file(&lock).unwrap();
    assert!(
        afl_ir::package::load(
            &root.join("quick.afl"),
            afl_ir::package::LockMode::Pinned(&digest)
        )
        .is_err()
    );
    std::fs::write(&lock, original).unwrap();

    refuses(
        lang(
            root,
            &["init", "other.afl", "--from", "@af/review/quick_pr_check"],
        ),
        1,
        "destination already exists",
    );
    assert!(!root.join("other.afl").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("notes.txt")).unwrap(),
        "keep me"
    );
    refuses(
        lang(
            root,
            &["check", "quick.afl", "--trust", "afl-trust.example.toml"],
        ),
        3,
        "machine admission policy",
    );

    for (file, schema) in [
        ("afl-policy.example.toml", "afl-policy-v9.json"),
        ("afl.env.example.toml", "afl-env-v1.json"),
    ] {
        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(root.join(file)).unwrap()).unwrap();
        valid(&validator(schema), &serde_json::to_value(parsed).unwrap());
    }
    success(lang(
        root,
        &[
            "check",
            "--env",
            "afl.env.example.toml",
            "quick.afl",
            "--policy",
            "afl-policy.example.toml",
        ],
    ));
}

#[test]
fn package_closure_is_anchored_and_refuses_missing_changed_or_linked_inputs() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("workflow");
    let package = workspace.join("pkg");
    let child = package.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let with_import = format!(
        "afl 1\nimport \"./pkg/package.toml\" as sample\n{}",
        &QUICKSTART[6..]
    );
    std::fs::write(workspace.join("quick.afl"), &with_import).unwrap();
    let bytes = b"fixture artifact";
    let hex = sha256_hex(bytes);
    let manifest = format!(
        r#"
schema = "afl-package/1"
package = "@ext/example@1"
imports = ["./child/package.toml"]

[[targets]]
kind = "rust"
os = "linux"
arch = "aarch64"
libc = "gnu"
bin_cas_sha256 = "sha256:{hex}"
native_deps_cas = []
"#
    );
    let manifest_path = package.join("package.toml");
    std::fs::write(&manifest_path, &manifest).unwrap();
    let child_path = child.join("package.toml");
    let child_manifest = "schema = \"afl-package/1\"\npackage = \"@ext/child@2\"\n";
    std::fs::write(&child_path, child_manifest).unwrap();
    let cas = package.join("cas");
    std::fs::create_dir(&cas).unwrap();
    let artifact = cas.join(&hex);
    std::fs::write(&artifact, bytes).unwrap();

    let check = || lang(root, &["check", "workflow/quick.afl"]);
    let lock = || lang(root, &["pkg", "lock", "workflow/quick.afl"]);
    refuses(check(), 3, "cannot read afl.lock");
    success(lock());
    success(check());
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
    let compiled = success(lang(root, &["compile", "workflow/quick.afl"]));
    let compiled: Value = serde_json::from_str(&compiled).unwrap();
    let schema = validator("afl-compilation-v2.json");
    valid(&schema, &compiled);
    let portable = tempfile::tempdir().unwrap();
    let detached = portable.path().join("quick.ir.json");
    let write_portable =
        |value: &Value| std::fs::write(&detached, serde_json::to_vec(value).unwrap()).unwrap();
    write_portable(&compiled);
    for verb in ["check", "validate"] {
        success(lang(portable.path(), &[verb, "quick.ir.json"]));
    }
    assert_eq!(std::fs::read_dir(portable.path()).unwrap().count(), 1);

    let mut missing = compiled.clone();
    missing["package_files"]
        .as_object_mut()
        .unwrap()
        .remove("pkg/child/package.toml");
    let mut descriptor_changed = compiled.clone();
    descriptor_changed["package_files"]["pkg/child/package.toml"] = "IA==".into();
    let mut artifact_changed = compiled.clone();
    artifact_changed["package_files"][format!("pkg/cas/{hex}")] = "IA==".into();
    let mut extra = compiled.clone();
    extra["package_files"]["pkg/unreferenced.bin"] = "IA==".into();
    let mut open_closure = compiled.clone();
    open_closure["closure"]["packages"][0]
        .as_object_mut()
        .unwrap()
        .remove("path");
    assert!(!schema.is_valid(&open_closure));
    write_portable(&open_closure);
    for verb in ["check", "validate"] {
        refuses(
            lang(portable.path(), &[verb, "quick.ir.json"]),
            1,
            "closed form",
        );
    }
    let mut old = compiled.clone();
    old["schema"] = "afl/compilation@1".into();
    assert!(!schema.is_valid(&old));
    write_portable(&old);
    for verb in ["check", "validate"] {
        refuses(
            lang(portable.path(), &[verb, "quick.ir.json"]),
            1,
            "expected afl/compilation@2",
        );
    }
    for (document, message) in [
        (missing, "missing embedded package file"),
        (descriptor_changed, "descriptor digest mismatch"),
        (artifact_changed, "artifact digest mismatch"),
        (extra, "unexpected file in embedded package closure"),
    ] {
        write_portable(&document);
        for verb in ["check", "validate"] {
            refuses(lang(portable.path(), &[verb, "quick.ir.json"]), 3, message);
        }
    }

>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    let lock_path = workspace.join("afl.lock");
    let original = std::fs::read(&lock_path).unwrap();
    let document: Value = serde_json::from_slice(&original).unwrap();
    valid(&validator("afl-lock-v1.json"), &document);
    let descriptor: toml::Value = toml::from_str(&manifest).unwrap();
    valid(
        &validator("afl-package-v1.json"),
        &serde_json::to_value(descriptor).unwrap(),
    );
    assert_eq!(
        document["closure"]["imports"]["./pkg/package.toml"],
        "@ext/example@1"
    );
    let digest = document["closure_digest"].as_str().unwrap().to_owned();
    let source_path = workspace.join("quick.afl");
    std::fs::write(
        workspace.join("quick.afl.sim.json"),
        include_str!("../../src/lang/quickstart/quick-pr-check.sim.json")
            .replace("quick_pr_check.afl", "quick.afl"),
    )
    .unwrap();
    success(lang(root, &["test", "workflow/quick.afl"]));

    std::fs::write(&source_path, format!("{with_import}\n")).unwrap();
    refuses(check(), 3, "does not match the resolved closure");
    std::fs::write(&source_path, &with_import).unwrap();

    std::fs::write(&child_path, format!("{child_manifest}# changed\n")).unwrap();
    refuses(check(), 3, "does not match the resolved closure");
    for verb in ["compile", "test", "dev"] {
        refuses(
            lang(root, &[verb, "workflow/quick.afl"]),
            3,
            "does not match the resolved closure",
        );
    }
    success(lock());
    success(check());
    assert!(
        afl_ir::package::load(&source_path, afl_ir::package::LockMode::Pinned(&digest)).is_err()
    );
    std::fs::write(&child_path, child_manifest).unwrap();
    std::fs::write(&lock_path, original).unwrap();

    let moved = workspace.join("moved");
    std::fs::rename(&package, &moved).unwrap();
    refuses(check(), 3, "cannot read package");
    symlink(&moved, &package).unwrap();
    refuses(check(), 3, "cannot read package");
    refuses(lock(), 3, "cannot read package");
    std::fs::remove_file(&package).unwrap();
    std::fs::rename(&moved, &package).unwrap();

    std::fs::remove_file(&child_path).unwrap();
    refuses(check(), 3, "cannot read package");
    let external = root.join("external.toml");
    std::fs::write(&external, child_manifest).unwrap();
    symlink(&external, &child_path).unwrap();
    refuses(check(), 3, "cannot read package");
    std::fs::remove_file(&child_path).unwrap();
    std::fs::write(&child_path, child_manifest).unwrap();

    std::fs::write(&artifact, "tampered").unwrap();
    refuses(check(), 3, "artifact digest mismatch");
    refuses(lock(), 3, "artifact digest mismatch");
    std::fs::remove_file(&artifact).unwrap();
    refuses(check(), 3, "cannot read artifact");
    let external = root.join("external.bin");
    std::fs::write(&external, bytes).unwrap();
    symlink(&external, &artifact).unwrap();
    refuses(check(), 3, "cannot read artifact");
    std::fs::remove_file(&artifact).unwrap();
    std::fs::write(&artifact, bytes).unwrap();
    success(check());

    std::fs::write(
        &source_path,
        with_import.replace("./pkg/package.toml", "./pkg/../pkg/package.toml"),
    )
    .unwrap();
    refuses(lock(), 3, "invalid relative path");

    let stable = workspace.join("packages/child/2");
    std::fs::create_dir_all(&stable).unwrap();
    let stable = stable.join("afl-package.toml");
    std::fs::write(&stable, child_manifest).unwrap();
    std::fs::write(
        &source_path,
        with_import.replace("./pkg/package.toml", "@ext/child@2"),
    )
    .unwrap();
    success(lock());
    success(check());
    std::fs::write(&stable, child_manifest.replace("child@2", "child@1")).unwrap();
    refuses(lock(), 3, "expected `@ext/child@2`");
}

#[test]
fn policy_starter_accepts_bounded_caps_and_rejects_authority_injections() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bounded = r#"afl 1
workflow bounds {
  policy {
    max_dev_rounds: Int<1..3>
    max_research_experiments: Int<1..6>
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
    max_retries: Int<2..5>
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
  }
}
"#;
    std::fs::write(root.join("bounds.afl"), bounded).unwrap();
    let policy_file = root.join("policy.toml");
    let check = || lang(root, &["check", "--policy", "policy.toml", "bounds.afl"]);
    let policy = |dev, research| {
        format!(
            "schema = \"afl/policy@9\"\nmax_dev_rounds = {dev}\nmax_research_experiments = {research}\n"
        )
    };
    for (dev, research) in [(1, 1), (2, 5), (3, 6)] {
        std::fs::write(&policy_file, policy(dev, research)).unwrap();
        success(check());
    }
    for (dev, research, key) in [
        (4, 6, "max_dev_rounds"),
        (3, 12, "max_research_experiments"),
    ] {
        std::fs::write(&policy_file, policy(dev, research)).unwrap();
        refuses(check(), 3, key);
    }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    std::fs::write(
        root.join("dev.afl"),
        include_str!("../../../afl-lang/tests/fixtures/af-dev-issue.afl"),
    )
    .unwrap();
    std::fs::write(
        root.join("research.afl"),
        include_str!("../../../afl-lang/tests/fixtures/autoresearch.afl"),
    )
    .unwrap();
    let dev = || lang(root, &["check", "dev.afl", "--policy", "policy.toml"]);
    let research = || lang(root, &["check", "research.afl", "--policy", "policy.toml"]);
    std::fs::write(&policy_file, policy(3, 6)).unwrap();
    success(dev());
    refuses(research(), 1, "E0901");
    std::fs::write(&policy_file, policy(4, 6)).unwrap();
    refuses(dev(), 3, "max_dev_rounds");
    std::fs::write(&policy_file, policy(3, 12)).unwrap();
    refuses(research(), 3, "max_research_experiments");
=======
    std::fs::write(root.join("bounds.afl"), bounded.replace("1..3", "1..10")).unwrap();
    let wide = success(lang(root, &["compile", "bounds.afl"]));
    std::fs::write(root.join("wide.ir.json"), wide).unwrap();
    let schema = validator("afl-policy-v9.json");
    let schema_accepts = |document: &str| {
        let parsed: toml::Value = toml::from_str(document).unwrap();
        schema.is_valid(&serde_json::to_value(parsed).unwrap())
    };
    let wide_policy = |key| policy(4, 6) + key;
    for key in [
        "max_retries = 2",
        "max_retries = 5",
        "org_ns = 'org:acme'\nallowed_repos = ['example/repo']",
    ] {
        let document = wide_policy(key);
        assert!(schema_accepts(&document));
        std::fs::write(&policy_file, document).unwrap();
        for file in ["bounds.afl", "wide.ir.json"] {
            success(lang(root, &["validate", file, "--policy", "policy.toml"]));
        }
    }
    for (key, shape_valid, message) in [
        ("max_retries = 6", true, "max_retries must be in 2..=5"),
        ("unknown_key = 3", true, "unknown field `unknown_key`"),
        ("max_retries = 2.5", false, "invalid configuration"),
        ("allowed_repos = 2", false, "invalid configuration"),
    ] {
        let document = wide_policy(key);
        assert_eq!(schema_accepts(&document), shape_valid);
        std::fs::write(&policy_file, document).unwrap();
        for file in ["bounds.afl", "wide.ir.json"] {
            refuses(
                lang(root, &["check", file, "--policy", "policy.toml"]),
                3,
                message,
            );
        }
    }
    let document = policy(4, 6);
    assert!(schema_accepts(&document));
    std::fs::write(&policy_file, document).unwrap();
    std::fs::write(root.join("bounds.afl"), bounded).unwrap();
    let narrow = success(lang(root, &["compile", "bounds.afl"]));
    std::fs::write(root.join("narrow.ir.json"), narrow).unwrap();
    for file in ["bounds.afl", "narrow.ir.json"] {
        refuses(
            lang(root, &["validate", file, "--policy", "policy.toml"]),
            3,
            "policy.max_dev_rounds must be in 1..=3",
        );
    }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea

    std::fs::write(root.join("bounds.afl"), bounded.replace("1..3", "1..2")).unwrap();
    std::fs::write(&policy_file, policy(3, 6)).unwrap();
    refuses(check(), 3, "policy.max_dev_rounds must be in 1..=2");

    std::fs::write(
        &policy_file,
        policy(3, 6) + "[owners]\nmaintainers = ['self']\n",
    )
    .unwrap();
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    refuses(check(), 3, "unknown field");
=======
    refuses(check(), 3, "invalid configuration");
}

#[test]
fn policy_v9_starter_and_reference_workflows_use_declared_integers() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let starter = include_str!("../../src/lang/quickstart/afl-policy.example.toml");
    let policy = |text: &str| {
        let parsed: toml::Value = toml::from_str(text).unwrap();
        serde_json::to_value(parsed).unwrap()
    };
    let schema = validator("afl-policy-v9.json");
    let starter_wire = policy(starter);
    valid(&schema, &starter_wire);
    assert_eq!(
        starter_wire,
        json!({
            "schema": "afl/policy@9",
            "allowed_repos": ["afactory/af", "afactory/docs", "acme/af-engine"],
            "allowed_metrics": ["p99_dispatch_us", "p99_latency_ms", "throughput_rps"],
            "etl_sources": ["s3://lake/raw/events/", "s3://acme-datalake/raw/"],
            "trusted_issue_authors": ["principal:owner@afactory.example"],
            "org_ns": "org:acme",
            "max_dev_rounds": 3,
            "max_research_experiments": 6
        })
    );
    let dev = include_str!("../../../afl-lang/tests/fixtures/af-dev-issue.afl");
    let research = include_str!("../../../afl-lang/tests/fixtures/autoresearch.afl");
    let research_policy = research.split_once("  policy {\n").unwrap().1;
    let research_policy = research_policy.split_once("  }").unwrap().0;
    assert_eq!(
        research_policy.trim(),
        "max_research_experiments: Int<1..6>"
    );
    for (file, source) in [
        ("dev.afl", dev),
        ("research.afl", research),
        // The full research blueprint uses post-RC1 constructs. Compile its
        // exact declaration separately to exercise portable policy admission.
        (
            "research-policy.afl",
            &format!("afl 1\nworkflow research_policy {{\n  policy {{\n{research_policy}  }}\n}}"),
        ),
        ("quick.afl", QUICKSTART),
    ] {
        std::fs::write(root.join(file), source).unwrap();
    }
    for (source, ir) in [
        ("dev.afl", "dev.ir.json"),
        ("research-policy.afl", "research-policy.ir.json"),
        ("quick.afl", "quick.ir.json"),
    ] {
        std::fs::write(root.join(ir), success(lang(root, &["compile", source]))).unwrap();
    }
    let check = |file, document: &str| {
        std::fs::write(root.join("policy.toml"), document).unwrap();
        lang(root, &["validate", file, "--policy", "policy.toml"])
    };
    for file in ["quick.afl", "quick.ir.json"] {
        success(check(file, starter));
        let retired = starter.replace("afl/policy@9", "afl/policy@8");
        assert!(!schema.is_valid(&policy(&retired)));
        refuses(
            check(file, &retired),
            3,
            "expected policy schema afl/policy@9",
        );
    }

    let per_workflow = |remove: &str| {
        starter
            .lines()
            .filter(|line| !line.starts_with(remove))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let dev_policy = per_workflow("max_research_experiments");
    let research_policy = per_workflow("max_dev_rounds");
    for file in ["dev.afl", "dev.ir.json"] {
        success(check(file, &dev_policy));
        refuses(
            check(file, starter),
            3,
            "unknown field `max_research_experiments`",
        );
        let over_limit = dev_policy.replace("max_dev_rounds = 3", "max_dev_rounds = 4");
        valid(&schema, &policy(&over_limit));
        refuses(
            check(file, &over_limit),
            3,
            "policy.max_dev_rounds must be in 1..=3",
        );
    }
    for file in [
        "research.afl",
        "research-policy.afl",
        "research-policy.ir.json",
    ] {
        let supported = check(file, &research_policy);
        if file == "research.afl" {
            refuses(supported, 1, "E0901");
        } else {
            success(supported);
        }
        refuses(check(file, starter), 3, "unknown field `max_dev_rounds`");
        let over_limit = research_policy.replace(
            "max_research_experiments = 6",
            "max_research_experiments = 12",
        );
        valid(&schema, &policy(&over_limit));
        refuses(
            check(file, &over_limit),
            3,
            "policy.max_research_experiments must be in 1..=6",
        );
    }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

#[test]
fn normative_simulation_suites_are_reproducible_and_reconcile_once() {
    let schema = validator("afl-sim-suite-v1.json");
    for fixture in [ISSUE_SUITE, REVIEW_SUITE] {
        valid(&schema, &serde_json::from_str(fixture).unwrap());
    }
    let fixtures = sim_fixtures();
    let issue = fixtures.join("af-dev-issue.afl.sim.json");
    // A source argument discovers its neighboring suite.
    let review = fixtures.join("review-pipeline.afl");
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("no-store");
    std::fs::write(&store, "").unwrap();
    let run = |seeds| {
        af().current_dir(dir.path())
            .env("XDG_STATE_HOME", &store)
            .env("AF_VERSION", "unavailable")
            .args(["lang", "test", "--faults"])
            .args([&issue, &review])
            .args(["--seed", seeds, "--json"])
            .output()
            .unwrap()
    };
    let first = run("1..100");
    assert!(first.status.success(), "{}\n{}", err(&first), out(&first));
    let repeated_seed = run("2..2");
    let second = run("2..2");
    assert!(repeated_seed.status.success(), "{}", err(&repeated_seed));
    assert!(second.status.success(), "{}", err(&second));
    assert_eq!(repeated_seed.stdout, second.stdout);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let report: Value = serde_json::from_slice(&first.stdout).unwrap();
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    valid(&validator("afl-sim-test-report-v1.json"), &report);
    assert_eq!(report["passed"], 1700);
    assert_eq!(report["failed"], 0);
    let mut reconciliations = 0;
=======
    valid(&validator("afl-sim-test-report-v2.json"), &report);
    assert_eq!(report["passed"], 1700);
    assert_eq!(report["failed"], 0);
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    let bounds: Value =
        serde_json::from_str(include_str!("../fixtures/afl-sim-report-assertions.json")).unwrap();
    for (suite, name) in report["suites"]
        .as_array()
        .unwrap()
        .iter()
        .zip(["af-dev-issue", "review-pipeline"])
    {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
        let mut reconciliations = 0;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        for case in suite["cases"].as_array().unwrap() {
            let expected = &bounds[name][case["name"].as_str().unwrap()];
            for count in [
                "effect_calls",
                "remote_mutations",
                "receipts_consumed",
                "agent_attempts",
            ] {
                assert_eq!(
                    case["counts"][count], expected[count],
                    "{name} {}",
                    case["name"]
                );
            }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
            for clock in ["boot_ms", "active_ms"] {
                assert!(
                    case[clock].as_u64().unwrap()
                        <= expected[format!("max_{clock}")].as_u64().unwrap(),
=======
            // The original bounds cover the workflow outside fault recovery.
            // Both publication operations inherit a 2m call and reconciliation timeout.
            let recoveries = case["counts"]["fault_reconciliations"].as_u64().unwrap();
            let reconciliation_ms = recoveries * 120_000;
            for clock in ["boot_ms", "active_ms"] {
                assert!(
                    case[clock]
                        .as_u64()
                        .unwrap()
                        .checked_sub(reconciliation_ms)
                        .is_some_and(
                            |base| base <= expected[format!("max_{clock}")].as_u64().unwrap()
                        ),
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
                    "{name} {}",
                    case["name"]
                );
            }
            let events = case["events"].as_array().unwrap();
            assert!(events.windows(2).all(|e| {
                e[0]["boot_ms"].as_u64() <= e[1]["boot_ms"].as_u64()
                    && e[0]["sequence"].as_u64().unwrap() + 1 == e[1]["sequence"].as_u64().unwrap()
            }));
            let count = |name: &str| events.iter().filter(|e| e["kind"] == name).count() as u64;
            let remote = u64::from(case["status"] == "succeeded");
            assert_eq!(case["counts"]["remote_mutations"], remote);
            assert_eq!(case["counts"]["receipts_consumed"], remote);
            assert_eq!(count("remote_committed"), remote);
            assert_eq!(count("completion_lost"), count("remote_reconciled"));
            assert_eq!(
                case["counts"]["fault_reconciliations"],
                count("remote_reconciled")
            );
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
            reconciliations += count("remote_reconciled");
        }
    }
    assert!(reconciliations > 0);
=======
            if recoveries > 0 {
                assert_eq!(recoveries, 1);
                let find = |kind: &str| events.iter().find(|event| event["kind"] == kind).unwrap();
                let committed = find("remote_committed");
                let lost = find("completion_lost");
                let started = find("reconcile_started");
                let recovered = find("remote_reconciled");
                for pair in [(committed, lost), (lost, started), (started, recovered)] {
                    assert!(pair.0["sequence"].as_u64() < pair.1["sequence"].as_u64());
                    assert_eq!(pair.0["step"], pair.1["step"]);
                }
                assert_eq!(
                    recovered["boot_ms"].as_u64().unwrap() - started["boot_ms"].as_u64().unwrap(),
                    120_000
                );
            }
            reconciliations += count("remote_reconciled");
        }
        // The published review suite has one successful case on each merge arm.
        // Seeds 1..100 lose 52 ordinary and 47 protected merge acknowledgments.
        assert_eq!(
            reconciliations,
            if name == "af-dev-issue" { 193 } else { 99 }
        );
    }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

struct SuiteCopy {
    dir: tempfile::TempDir,
    suite: Value,
}

impl SuiteCopy {
    fn review_case(index: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut suite: Value = serde_json::from_str(REVIEW_SUITE).unwrap();
        suite["cases"] = serde_json::json!([suite["cases"][index]]);
        std::fs::write(dir.path().join("review-pipeline.afl"), REVIEW_SOURCE).unwrap();
        Self { dir, suite }
    }

    fn run(&self, exit: i32) -> Value {
        let file = self.dir.path().join("review-pipeline.afl.sim.json");
        std::fs::write(&file, serde_json::to_vec(&self.suite).unwrap()).unwrap();
        let output = simulate(&[file.to_str().unwrap()]);
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{}\n{}",
            err(&output),
            out(&output)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[test]
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
fn compiled_review_merges_reserve_reconciliation_in_gate6() {
    let dir = tempfile::tempdir().unwrap();
    let compile = |source: &str| {
        std::fs::write(dir.path().join("review.afl"), source).unwrap();
        let artifact: Value = serde_json::from_str(&success(lang(
            dir.path(),
            &["compile", "review.afl", "--json"],
        )))
        .unwrap();
        valid(&validator("afl-compilation-v2.json"), &artifact);
        artifact
    };
    let bound = |artifact: &Value, reconcile_ms| {
        let opcodes = artifact["ir"]["opcodes"].as_array().unwrap();
        let find = |path: &str| opcodes.iter().find(|op| op["path"] == path).unwrap();
        for path in ["merge_pub/$arm0/merged_protected", "merge_pub/$arm1/merged"] {
            let op = find(path);
            assert_eq!(op["operands"]["operation"], "@af/git@1.merge@1");
            assert_eq!(
                op["operands"]["timing"],
                serde_json::json!({
                    "timeout_ms": 120_000, "retries": 2, "reconcile_timeout_ms": reconcile_ms,
                    "cancel_grace_ms": 0, "retry_backoff_ms": 0,
                })
            );
        }
        find("$limits")["operands"]["bound"]["active_ms"]
            .as_u64()
            .unwrap()
    };
    let default = bound(&compile(REVIEW_SOURCE), 120_000);
    let explicit = REVIEW_SOURCE.replace(
        "        endorse_with:",
        "        reconcile_timeout: 5s\n        endorse_with:",
    );
    let explicit_bound = bound(&compile(&explicit), 5_000);
    assert_eq!(default - explicit_bound, (2 + 1) * (120_000 - 5_000));
}

#[test]
fn simulation_reconciles_before_retrying_timed_out_mutations() {
    let issue_source = include_str!("../../../afl-lang/tests/fixtures/af-dev-issue.afl");
    for (name, source, fixture, index, frame, base, retries, absent_seed, late_seed) in [
        (
            "af-dev-issue",
            issue_source,
            ISSUE_SUITE,
            0,
            "pr_pub/opened_pr",
            0,
            1,
            "1..1",
            "8..8",
        ),
        (
            "review-pipeline",
            REVIEW_SOURCE,
            REVIEW_SUITE,
            0,
            "merge_pub/merged",
            1200,
            2,
            "1..1",
            "5..5",
        ),
        (
            "review-pipeline",
            REVIEW_SOURCE,
            REVIEW_SUITE,
            5,
            "merge_pub/merged_protected",
            900,
            2,
            "2..2",
            "1..1",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = source.replace(
            "        endorse_with:",
            "        timeout: 10ms\n        reconcile_timeout: 5ms\n        cancel_grace: 2ms\n        retry_backoff: 3ms\n        endorse_with:",
        );
        std::fs::write(dir.path().join(format!("{name}.afl")), source).unwrap();
        let file = dir.path().join(format!("{name}.afl.sim.json"));
        let mut suite: Value = serde_json::from_str(fixture).unwrap();
        suite["cases"] = serde_json::json!([suite["cases"][index]]);
        let case = &suite["cases"][0];
        let success = case["expect"].clone();
        let response = case["mocks"][frame].clone();

        let run = |mock: Value, expect: Value, faults, seed, exit| {
            let mut suite = suite.clone();
            suite["cases"][0]["mocks"][frame] = mock;
            suite["cases"][0]["expect"] = expect;
            std::fs::write(&file, serde_json::to_vec(&suite).unwrap()).unwrap();
            let mut args = vec!["--seed", seed, file.to_str().unwrap()];
            if faults {
                args.push("--faults");
            }
            let output = simulate(&args);
            assert_eq!(
                output.status.code(),
                Some(exit),
                "{}\n{}",
                err(&output),
                out(&output)
            );
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            report["suites"][0]["cases"][0].clone()
        };
        let oracle = |case: &Value, commits, elapsed, expected_events: &[(&str, u64)]| {
            assert_eq!(case["boot_ms"], base + elapsed, "{frame}");
            assert_eq!(case["active_ms"], base + elapsed, "{frame}");
            assert_eq!(case["counts"]["remote_mutations"], commits, "{frame}");
            assert_eq!(case["counts"]["receipts_consumed"], 1, "{frame}");
            let events: Vec<_> = case["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["step"] == frame)
                .map(|event| {
                    (
                        event["kind"].as_str().unwrap(),
                        event["boot_ms"].as_u64().unwrap() - base,
                    )
                })
                .collect();
            assert_eq!(events, expected_events, "{frame}");
        };

        let mut absent_events = vec![("receipt_consumed", 0)];
        for attempt in 0..=retries {
            let at = attempt * 20;
            absent_events.extend([
                ("call_started", at),
                ("call_timed_out", at + 10),
                ("reconcile_started", at + 12),
                ("remote_absent", at + 17),
            ]);
            if attempt < retries {
                absent_events.push(("retry_backoff", at + 17));
            }
        }
        let timeout = serde_json::json!({"status": "failed", "error_code": "E0702"});
        for (faults, seed) in [(false, late_seed), (true, absent_seed)] {
            let absent = run(
                serde_json::json!({"latency_ms": 14}),
                timeout.clone(),
                faults,
                seed,
                0,
            );
            oracle(&absent, 0, retries * 20 + 17, &absent_events);
        }

        let mut delayed = response;
        delayed["latency_ms"] = 14.into();
        let recovered = run(delayed, success.clone(), true, late_seed, 0);
        let committed = [
            ("receipt_consumed", 0),
            ("call_started", 0),
            ("call_timed_out", 10),
            ("reconcile_started", 12),
            ("remote_committed", 14),
            ("remote_reconciled", 17),
        ];
        oracle(&recovered, 1, 17, &committed);
        let malformed = run(
            serde_json::json!({"latency_ms": 14}),
            serde_json::json!({"status": "failed", "error_code": "E0803"}),
            true,
            late_seed,
            2,
        );
        assert_eq!(malformed["error_code"], "E0803");
        assert_eq!(malformed["counts"]["remote_mutations"], 1);
        assert_eq!(malformed["boot_ms"], base + 17);

        // The commit could occur beyond both watchdogs. No response or retry is available.
        let pending = serde_json::json!({"latency_ms": 40});
        let wrong = run(pending.clone(), success, true, late_seed, 2);
        assert!(wrong["failures"].as_array().unwrap().iter().any(|failure| {
            failure["code"] == "E0804" && failure["message"] == "expect.outputs did not match"
        }));
        let ambiguous = run(
            pending,
            serde_json::json!({"status": "escalated"}),
            true,
            late_seed,
            0,
        );
        assert_eq!(ambiguous["detail"], format!("{frame}: AmbiguousEffect"));
        oracle(
            &ambiguous,
            0,
            19,
            &[
                ("receipt_consumed", 0),
                ("call_started", 0),
                ("call_timed_out", 10),
                ("reconcile_started", 12),
                ("reconcile_timed_out", 17),
                ("remote_ambiguous", 19),
            ],
        );
    }
}

#[test]
fn simulation_never_retries_a_timed_out_non_reconcilable_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("timeout.afl.sim.json");
    let source = r#"afl 1
import "@af/git@1" as git
workflow timeout {
  limits { max_active_wall: 50ms, max_wall: 50ms }
  step tag = call CALL
}"#;
    for (call, faults, seed, status, code, calls, elapsed) in [
        ("git.tag@1", false, "4..4", "escalated", None, 1, 12),
        ("git.tag@1", true, "1..1", "escalated", None, 1, 12),
        ("git.tag@1", true, "4..4", "escalated", None, 1, 12),
        (
            "git.fetch_pr@1",
            true,
            "4..4",
            "failed",
            Some("E0702"),
            2,
            27,
        ),
    ] {
        let sha = r#""aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa""#;
        let args = if call == "git.tag@1" {
            format!("sha: {sha}")
        } else {
            format!("pr_number: 1, head_sha: {sha}")
        };
        let source = source.replace(
            "CALL",
            &format!(r#"{call}(repo: "trusted/repo", {args}, timeout: 10ms, retries: 1, cancel_grace: 2ms, retry_backoff: 3ms)"#),
        );
        std::fs::write(dir.path().join("timeout.afl"), source).unwrap();
        let mut suite = serde_json::json!({
            "schema": "afl/sim-suite@1", "scenario": "timeout.afl", "mocks_mode": "strict",
            "policy": {}, "trust": {"owners": {}},
            "cases": [{
                "name": "late connector", "inputs": {},
                "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                "mocks": {"tag": {"latency_ms": 40}},
                "expect": {"status": status}
            }]
        });
        if let Some(code) = code {
            suite["cases"][0]["expect"]["error_code"] = code.into();
        }
        std::fs::write(&file, serde_json::to_vec(&suite).unwrap()).unwrap();
        let mut args = vec!["--seed", seed, file.to_str().unwrap()];
        if faults {
            args.push("--faults");
        }
        let report: Value = serde_json::from_str(&success(simulate(&args))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        if status == "escalated" {
            assert_eq!(case["detail"], "tag: AmbiguousEffect");
        }
        assert_eq!(case["counts"]["effect_calls"], calls);
        assert_eq!(case["counts"]["remote_mutations"], 0);
        assert_eq!(case["boot_ms"], elapsed);
        assert_eq!(case["active_ms"], elapsed);
        let events: Vec<_> = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["kind"].as_str().unwrap())
            .collect();
        if code.is_none() {
            assert_eq!(events, ["call_started", "call_timed_out"]);
        } else {
            assert_eq!(
                events,
                [
                    "call_started",
                    "call_timed_out",
                    "retry_backoff",
                    "call_started",
                    "call_timed_out"
                ]
            );
        }
    }
}

#[test]
fn optional_deadline_never_discards_a_dispatched_mutation() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    // Seed 1 permits a late commit for panel/tag; seed 2 cancels it.
    for (mutating, timeout, latency, faults, seed, terminal, commits, events) in [
        (
            true,
            10,
            40,
            false,
            "1..1",
            "escalated",
            0,
            vec![("call_started", 0), ("call_timed_out", 10)],
        ),
        (
            true,
            10,
            40,
            true,
            "1..1",
            "escalated",
            1,
            vec![("call_started", 0), ("call_timed_out", 10)],
        ),
        (
            true,
            50,
            40,
            true,
            "2..2",
            "escalated",
            0,
            vec![("call_started", 0), ("call_timed_out", 20)],
        ),
        (
            true,
            50,
            40,
            true,
            "1..1",
            "escalated",
            1,
            vec![("call_started", 0), ("call_timed_out", 20)],
        ),
        (
            false,
            10,
            40,
            true,
            "1..1",
            "succeeded",
            1,
            vec![("call_started", 0), ("optional_absent", 10)],
        ),
        (
            true,
            10,
            5,
            true,
            "1..1",
            "succeeded",
            2,
            vec![
                ("call_started", 0),
                ("remote_committed", 5),
                ("call_completed", 5),
            ],
        ),
    ] {
        let operation = if mutating {
            format!(
                r#"git.tag@1(repo: "test/local", sha: "{sha}", timeout: {timeout}ms, cancel_grace: 35ms)"#
            )
        } else {
            format!(
                r#"git.fetch_pr@1(repo: "test/local", pr_number: 1, head_sha: "{sha}", timeout: {timeout}ms)"#
            )
        };
        std::fs::write(
            root.join("optional.afl"),
            format!(
                r#"afl 1
import "@af/git@1" as git
workflow optional_deadline {{
  limits {{ max_active_wall: 150ms, max_wall: 150ms }}
  step panel = parallel(max_concurrency: 1, fail_fast: false) {{
    tag: optional(grace: 20ms) call {operation}
  }}
  step downstream = call git.tag@1(repo: "test/local", sha: "{sha}", timeout: 10ms)
}}
"#
            ),
        )
        .unwrap();
        let mut mocks = json!({"panel/tag": {"latency_ms": latency}});
        let completes = terminal == "succeeded";
        let commit_sha = format!("sha1:{sha}");
        if completes {
            mocks["downstream"] = json!({"commit_sha": commit_sha});
        }
        if mutating && completes {
            mocks["panel/tag"]["commit_sha"] = json!(commit_sha);
        }
        let suite = json!({
            "schema": "afl/sim-suite@1", "scenario": "optional.afl", "mocks_mode": "strict",
            "policy": {}, "trust": {"owners": {}},
            "cases": [{
                "name": "optional deadline", "inputs": {},
                "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                "mocks": mocks, "expect": {"status": terminal}
            }]
        });
        std::fs::write(root.join("optional.afl.sim.json"), suite.to_string()).unwrap();
        let mut args = vec!["test", "optional.afl", "--json", "--seed", seed];
        if faults {
            args.push("--faults");
        }
        let report: Value = serde_json::from_str(&success(lang(root, &args))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["remote_mutations"], commits);
        assert_eq!(
            case["counts"]["effect_calls"],
            if completes { 2 } else { 1 }
        );
        assert_eq!(case["counts"]["fault_reconciliations"], 0);
        let events_in_case = case["events"].as_array().unwrap();
        let arm_events: Vec<_> = events_in_case
            .iter()
            .filter(|event| event["step"] == "panel/tag")
            .map(|event| {
                (
                    event["kind"].as_str().unwrap(),
                    event["boot_ms"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(arm_events, events);
        assert_eq!(
            events_in_case
                .iter()
                .any(|event| event["step"] == "downstream"),
            completes
        );
        if !completes {
            assert_eq!(case["detail"], "panel/tag: AmbiguousEffect");
            assert_eq!(case["boot_ms"], timeout.min(20) + 35);
        }
    }
}

#[test]
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
fn simulation_fails_a_mutated_oracle_and_rejects_unexpected_inputs() {
    let mut copy = SuiteCopy::review_case(0);
    copy.suite["cases"][0]["expect"]["status"] = "cancelled".into();
    let report = copy.run(2);
    assert_eq!(report["suites"][0]["cases"][0]["status"], "succeeded");
    assert_eq!(
        report["suites"][0]["cases"][0]["failures"][0]["code"],
        "E0804"
    );

    let mut copy = SuiteCopy::review_case(0);
    copy.suite["cases"][0]["mocks"]["snap"]["expect_input"] =
        serde_json::json!({"pr_number": 999_999});
    let report = copy.run(2);
    assert_eq!(
        report["suites"][0]["cases"][0]["failures"][0]["code"],
        "E0805"
    );
    assert_eq!(report["suites"][0]["cases"][0]["counts"]["effect_calls"], 0);
}

#[test]
fn protected_simulation_blueprint_requires_distinct_signers() {
    let mut copy = SuiteCopy::review_case(5);
    let case = &mut copy.suite["cases"][0];
    let mocks = case["mocks"].as_object_mut().unwrap();
    let approval = &mut mocks.get_mut("merge_pub/approve_protected_merge").unwrap()["signers"];
    let signer = approval[0].clone();
    *approval = serde_json::json!([signer, signer, signer, signer]);
    mocks.remove("merge_pub/merged_protected").unwrap();
    case["expect"] = serde_json::json!({
        "status": "cancelled", "reason": "decide_expired_short_quorum",
    });
    let report = copy.run(0);
    assert_eq!(report["suites"][0]["cases"][0]["status"], "cancelled");
    assert_eq!(report["suites"][0]["cases"][0]["valid_quorum_count"], 1);
    for (field, count) in [
        ("remote_mutations", 0),
        ("receipts_consumed", 0),
        ("effect_calls", 9),
    ] {
        assert_eq!(report["suites"][0]["cases"][0]["counts"][field], count);
    }
}

#[test]
fn simulation_rejects_nonclosed_assertions_and_invalid_or_unreached_mocks() {
    let mut copy = SuiteCopy::review_case(0);
    copy.suite["cases"][0]["expect"]["effect_calls"] = 0.into();
    assert!(!validator("afl-sim-suite-v1.json").is_valid(&copy.suite));
    let report = copy.run(2);
    assert!(
        report["suites"][0]["error"]
            .as_str()
            .unwrap()
            .contains("unknown field")
    );

    for (path, expected) in [
        ("snap/../other", "E0802"),
        ("merge_pub/merged_protected", "E0802"),
    ] {
        let mut copy = SuiteCopy::review_case(0);
        copy.suite["cases"][0]["mocks"][path] = serde_json::json!({});
        let report = copy.run(2);
        assert_eq!(
            report["suites"][0]["cases"][0]["failures"][0]["code"],
            expected
        );
    }

    let mut copy = SuiteCopy::review_case(0);
    copy.suite["cases"][0]["mocks"]
        .as_object_mut()
        .unwrap()
        .remove("snap");
    let report = copy.run(2);
    assert_eq!(
        report["suites"][0]["cases"][0]["failures"][0]["code"],
        "E0803"
    );
    assert_eq!(report["suites"][0]["cases"][0]["counts"]["effect_calls"], 0);
}

#[test]
fn simulation_checks_concrete_policy_caps_before_running() {
    let mut copy = SuiteCopy::review_case(0);
    copy.suite["policy"]["max_dev_rounds"] = 99.into();
    let source = REVIEW_SOURCE.replace(
        "workflow diverse_code_review_and_merge {",
        "workflow diverse_code_review_and_merge {\n  policy { max_dev_rounds: Int<1..3> }",
    );
    assert_ne!(source, REVIEW_SOURCE);
    std::fs::write(copy.dir.path().join("review-pipeline.afl"), source).unwrap();
    let report = copy.run(3);
    assert!(
        report["suites"][0]["error"]
            .as_str()
            .unwrap()
            .contains("policy.max_dev_rounds must be in 1..=3")
    );
    assert_eq!(report["suites"][0]["cases"], serde_json::json!([]));
}

#[test]
fn simulation_reports_denied_choices_and_binding_mismatches() {
    for (choice, digest, event, status, error) in [
        ("reject", None, "decision_denied", "cancelled", None),
        (
            "merge",
            Some("sha256:0000000000000000000000000000000000000000000000000000000000000000"),
            "decision_binding_mismatch",
            "failed",
            Some("E0506"),
        ),
    ] {
        let mut copy = SuiteCopy::review_case(0);
        let case = &mut copy.suite["cases"][0];
        let mocks = case["mocks"].as_object_mut().unwrap();
        let decision = mocks.get_mut("merge_pub/approve_merge").unwrap();
        decision["decision"] = choice.into();
        if let Some(digest) = digest {
            decision["bound_payload_digest"] = digest.into();
        }
        mocks.remove("merge_pub/merged").unwrap();
        case["expect"] = serde_json::json!({
            "status": status, "events_observed": [event],
        });
        if let Some(error) = error {
            case["expect"]["error_code"] = error.into();
        }
        let report = copy.run(0);
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["status"], status);
        assert_eq!(case["error_code"].as_str(), error);
        for (field, count) in [
            ("remote_mutations", 0),
            ("receipts_consumed", 0),
            ("effect_calls", 9),
        ] {
            assert_eq!(case["counts"][field], count);
        }
    }
}

#[test]
fn simulation_preserves_static_error_exit_and_rejects_reversed_seeds() {
    let copy = SuiteCopy::review_case(0);
    std::fs::write(copy.dir.path().join("review-pipeline.afl"), MISSING).unwrap();
    let report = copy.run(1);
    assert!(
        report["suites"][0]["error"]
            .as_str()
            .unwrap()
            .contains("E0506")
    );
    let report = simulate(&["--faults", "--seed", "4..1", "ignored.afl.sim.json"]);
    assert_eq!(report.status.code(), Some(2));
    assert!(err(&report).contains("inclusive seed range"));
}

#[test]
fn check_and_validate_accept_identity_ir_and_refuse_tampered_or_open_documents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    let compilation: Value =
        serde_json::from_str(&success(lang(root, &["compile", "quick.afl"]))).unwrap();
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    let mut ir = compilation["ir"].clone();
=======
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    let path = root.join("quick.ir.json");
    let check_ir = |verb| {
        let result = lang(root, &[verb, "--opt=none", "quick.ir.json", "--json"]);
        let document: Value = serde_json::from_slice(&result.stdout).unwrap();
        valid(&validator("afl-diagnostics-v1.json"), &document);
        (result.status.code(), document)
    };
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    std::fs::write(&path, serde_json::to_vec_pretty(&ir).unwrap()).unwrap();
    assert_eq!(check_ir("check"), check_ir("validate"));
    assert_eq!(check_ir("check").0, Some(0));

    ir["extra"] = true.into();
    std::fs::write(&path, serde_json::to_vec(&ir).unwrap()).unwrap();
    let (exit, diagnostics) = check_ir("check");
    assert_eq!(exit, Some(1));
    assert!(
        diagnostics["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("unknown field")
    );
    ir.as_object_mut().unwrap().remove("extra");
    ir["workflow_id"] = "tampered".into();
    std::fs::write(&path, serde_json::to_vec(&ir).unwrap()).unwrap();
    let (exit, diagnostics) = check_ir("validate");
    assert_eq!(exit, Some(1));
    assert!(
        diagnostics["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("IR digest")
    );
=======
    let write = |value: &Value| std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    let refused_by_both = |message: &str| {
        let (exit, diagnostics) = check_ir("check");
        assert_eq!(check_ir("validate"), (exit, diagnostics.clone()));
        assert_eq!(exit, Some(1));
        assert!(
            diagnostics["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(message),
            "{diagnostics}"
        );
    };
    write(&compilation);
    assert_eq!(check_ir("check"), check_ir("validate"));
    assert_eq!(check_ir("check").0, Some(0));

    let duplicate = serde_json::to_string(&compilation).unwrap().replacen(
        r#""op":"call""#,
        r#""op":"let","op":"call""#,
        1,
    );
    std::fs::write(&path, duplicate).unwrap();
    refused_by_both("duplicate JSON member");

    let mut invalid = compilation.clone();
    invalid["ir"]["extra"] = true.into();
    write(&invalid);
    refused_by_both("unknown field");

    let mut invalid = compilation.clone();
    invalid["ir"]["workflow_id"] = "tampered".into();
    write(&invalid);
    refused_by_both("IR digest");

    let mut invalid = compilation.clone();
    invalid["source"] = "afl 1".into();
    write(&invalid);
    refused_by_both("embedded AFL source");

    let mut invalid = compilation.clone();
    invalid.as_object_mut().unwrap().remove("source");
    write(&invalid);
    refused_by_both("missing field `source`");

    let mut invalid = compilation.clone();
    invalid["source_map"]["spans"]["diff"]["byte_end"] = 0.into();
    write(&invalid);
    refused_by_both("verified source spans");

    // Identity integrity and matching source-map digests do not prove static validity.
    for path in ["diff", "merged", "$limits"] {
        let mut invalid = compilation.clone();
        let opcode = invalid["ir"]["opcodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|op| op["path"] == path)
            .unwrap();
        opcode["operands"] = serde_json::json!({});
        rehash_ir(&mut invalid);
        write(&invalid);
        refused_by_both("verified identity lowering");
    }
    let mut invalid = compilation.clone();
    invalid["ir"]["edges"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"from": "missing", "to": "diff"}));
    rehash_ir(&mut invalid);
    write(&invalid);
    refused_by_both("verified identity lowering");

    let mut invalid = compilation;
    invalid["closure_digest"] = format!("sha256:{}", "1".repeat(64)).into();
    write(&invalid);
    refuses(lang(root, &["check", "quick.ir.json"]), 3, "closure digest");
}

fn rehash_ir(artifact: &mut Value) {
    let mut ir: afl_ir::Ir = serde_json::from_value(artifact["ir"].clone()).unwrap();
    ir.ir_digest.clear();
    ir.ir_digest = format!("sha256:{}", sha256_hex(&serde_json::to_vec(&ir).unwrap()));
    artifact["source_map"]["ir_digest"] = ir.ir_digest.clone().into();
    artifact["ir"] = serde_json::to_value(ir).unwrap();
}

struct TrustFixture {
    root: ed25519_dalek::SigningKey,
    admin: ed25519_dalek::SigningKey,
    owner: ed25519_dalek::SigningKey,
}

impl TrustFixture {
    fn new() -> Self {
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

    fn host(&self, revoked: &str, admin: &ed25519_dalek::SigningKey) -> String {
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

    fn body(&self) -> String {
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

    fn sign(&self, body: &str) -> String {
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
            workflow["sole_operator"] = Value::Null;
            workflow["protected_group"] = Value::Null;
            workflow["all_of_groups"] = serde_json::json!([]);
        }
        for package in wire["packages"].as_object_mut().unwrap().values_mut() {
            package["max_output_trust"] = Value::Null;
            package["protected_paths"] = serde_json::json!([]);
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

#[test]
fn offline_compilation_authenticates_trust_and_applies_signed_ceilings() {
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
        lang(root, &["check", "quick.afl", "--trust", "trust.toml"]),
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
        run_in_offline_directory(root, &args)
    };

    // Compile symbolically as well as with authenticated trust.
    let compiled = success(run("compile", "quick.afl", &host, false));
    assert_eq!(compiled, success(lang(root, &["compile", "quick.afl"])));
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
    let symbolic = success(lang(root, &["compile", "quick.afl"]));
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
        success(lang(root, &["compile", "quick.afl"])),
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
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

#[test]
fn offline_help_explain_and_deferred_commands_follow_closed_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let usage = success(lang(root, &["--help"]));
    assert!(usage.contains("Usage: af lang"), "{usage}");
    assert!(
        usage.contains("Show the AFL catalog or a language construct"),
        "{usage}"
    );
    let help = validator("afl-help-v1.json");
    let catalog: Value = serde_json::from_str(&success(lang(root, &["help", "--json"]))).unwrap();
    valid(&help, &catalog);
    assert_eq!(catalog["default_opt_mode"], "none");
    for (command, stage) in [
        ("af lang pkg export", "stage_5"),
        ("af lang restart", "stage_7"),
    ] {
        let entry = catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["command"] == command)
            .unwrap();
        assert_eq!(entry["availability"], stage);
        assert_eq!(entry["unsupported_error_code"], "E0901");
    }
    let text = success(lang(root, &["help"]));
    for gate in 1..=7 {
        assert!(text.contains(&format!("Gate {gate}")));
    }
    let hook: Value =
        serde_json::from_str(&success(lang(root, &["help", "--json", "hook"]))).unwrap();
    valid(&help, &hook);
    let timeout = hook["enum_variants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|variant| variant["value"] == "on_timeout")
        .unwrap();
    assert_eq!(timeout["availability"], "stage_5");
    let settled: Value =
        serde_json::from_str(&success(lang(root, &["help", ".settled", "--json"]))).unwrap();
    valid(&help, &settled);
    assert_eq!(settled["aliases"][0]["availability"], "stage_5");
    assert_eq!(settled["aliases"][0]["unsupported_error_code"], "E0901");
    let explain: Value =
        serde_json::from_str(&success(lang(root, &["explain", "E0506", "--json"]))).unwrap();
    valid(&validator("afl-explain-v1.json"), &explain);
    assert_eq!(explain["code"], "E0506");
    assert!(
        explain["minimal_counterexample"]
            .as_str()
            .unwrap()
            .contains("in.target_sha")
    );
    for args in [
        &["validate", "--fit", "missing.afl", "--json"][..],
        &["validate", "missing.afl", "--bundle-only", "--json"],
        &["validate", "--write", "missing.afl", "--json"],
        &["compile", "--opt=default", "missing.afl", "--json"],
        &["pkg", "export", "missing", "--json"],
        &["restart", "run", "--pin", "new", "--from", "step", "--json"],
    ] {
        let output = lang(root, args);
        assert_eq!(output.status.code(), Some(1), "{}", err(&output));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        valid(&validator("afl-diagnostics-v1.json"), &document);
        assert_eq!(document["diagnostics"][0]["code"], "E0901");
    }
    assert_eq!(
        lang(root, &["check", "--write", "missing.afl"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn decision_binding_fix_checks_exact_bytes_and_recompiles_through_cli() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut source =
        include_str!("../../../afl-ir/tests/fixtures/missing-consumer-binding.afl").to_owned();
    let snippet = source
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("step approve = ") || line.starts_with("step go = "))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        sha256_hex(snippet.as_bytes()),
        "a049e9c642fbd3950c2864fc850015962dd7c26541a499b75e711ebff67f5826",
    );
    assert_eq!(&snippet[114..123], "[in.repo]");
    assert_eq!(&snippet[122..123], "]");
    let path = root.join("tag.afl");
    std::fs::write(&path, &source).unwrap();
    let output = lang(root, &["validate", "tag.afl", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &document);
    let diagnostic = &document["diagnostics"][0];
    assert_eq!(diagnostic["code"], "E0506");
    assert_eq!(
        diagnostic["message"],
        "Decision `approve` omits consumer argument `in.target_sha` passed to `git.tag@1` from `bind`"
    );
    let decision_start = source.find("step approve").unwrap();
    let span = &diagnostic["primary_span"];
    assert_eq!(span["byte_start"], decision_start + 114);
    assert_eq!(span["byte_end"], decision_start + 123);
    assert_eq!(span["col"], 117);
    let fix = &diagnostic["fixes"][0];
    assert_eq!(fix["applicability"], "machine_applicable");
    assert_eq!(
        fix["requires_source_digest"],
        format!("sha256:{}", sha256_hex(source.as_bytes()))
    );
    assert_eq!(
        diagnostic["next_actions"][0]["cmd"],
        serde_json::json!(["af", "lang", "explain", "E0506", "--json"])
    );
    let edit = &fix["edits"][0];
    let start = edit["byte_start"].as_u64().unwrap() as usize;
    let end = edit["byte_end"].as_u64().unwrap() as usize;
    assert_eq!(&source[start..end], "]");
    assert_eq!(edit["replacement"], ", in.target_sha]");
    source.replace_range(start..end, edit["replacement"].as_str().unwrap());
    std::fs::write(path, source).unwrap();
    success(lang(root, &["compile", "--json", "tag.afl"]));
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
#[test]
fn installed_cli_requires_pin_inputs_and_rejects_bad_authority_before_state_setup() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        af().current_dir(dir.path())
            .env("AF_VERSION", "unavailable")
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .args(["lang"])
            .args(args)
            .output()
            .unwrap()
    };
    std::fs::write(
        dir.path().join("workflow.afl"),
        "afl 1\nworkflow example { outputs { n: 1 } }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("env.toml"),
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("trust.toml"), "schema = \"afl-trust/1\"\n").unwrap();
    success(run(&["compile", "workflow.afl", "--json"]));
    success(run(&["pkg", "lock", "workflow.afl", "--json"]));
    let missing = run(&["pin", "workflow.afl", "--env", "env.toml"]);
    assert!(!missing.status.success());
    assert!(err(&missing).contains("--trust"));
    let rejected = run(&[
        "pin",
        "workflow.afl",
        "--env",
        "env.toml",
        "--trust",
        "trust.toml",
        "--json",
    ]);
    assert_eq!(rejected.status.code(), Some(3), "{}", err(&rejected));
    let malformed = run(&["start", "../outside", "--inputs", "inputs.json", "--json"]);
    assert_eq!(malformed.status.code(), Some(3));
    assert!(!dir.path().join("state").exists());
    let help = success(run(&["decide", "--help"]));
    for flag in ["--step", "--inspect", "--show-diff", "--choice"] {
        assert!(help.contains(flag));
    }
}

#[test]
fn production_binary_keeps_host_admission_outside_the_test_override() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let command = |args: &[&str]| af().current_dir(root).args(args).output().unwrap();
    let help = success(command(&["lang", "--help"]));
    for verb in ["pkg", "trust-dev-init", "pin", "start", "decide", "resume"] {
        assert!(help.contains(verb), "{verb}: {help}");
    }

    std::fs::write(root.join("workflow.afl"), QUICKSTART).unwrap();
    std::fs::write(
        root.join("env.toml"),
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100\n",
    )
    .unwrap();
    success(command(&["lang", "pkg", "lock", "workflow.afl"]));
    assert!(root.join("afl.lock").is_file());
    let init = [
        "lang",
        "trust-dev-init",
        "--unsafe-local-dev",
        "--out",
        "trust.toml",
    ];
    success(command(&init));
    let original = std::fs::read(root.join("trust.toml")).unwrap();
    assert!(!command(&init).status.success());
    assert_eq!(std::fs::read(root.join("trust.toml")).unwrap(), original);

    let pin = [
        "lang",
        "pin",
        "workflow.afl",
        "--env",
        "env.toml",
        "--trust",
        "trust.toml",
        "--allow-unsafe-local-trust",
        "--json",
    ];
    let baseline = af()
        .current_dir(root)
        .env_remove("AF_TEST_AFL_HOST_FILE")
        .args(pin)
        .output()
        .unwrap();
    let overridden = af()
        .current_dir(root)
        .env("AF_TEST_AFL_HOST_FILE", root.join("missing-host.toml"))
        .args(pin)
        .output()
        .unwrap();
    assert_eq!(overridden.status.code(), baseline.status.code());
    assert_eq!(out(&overridden), out(&baseline));
    assert_eq!(err(&overridden), err(&baseline));
    if !std::path::Path::new("/etc/af/host-admission.toml").exists() {
        assert_eq!(baseline.status.code(), Some(3), "{}", out(&baseline));
        assert!(out(&baseline).contains("unsafe local trust requires host admission"));
    }
}
=======
fn simulated_call_suite(scenario: &str, mocks: Value, expect: Value) -> Value {
    serde_json::json!({
        "schema": "afl/sim-suite@1",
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

const OFFLINE_ENV: &str = r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 1
"#;

fn provider_pin(id: &str, price: &str) -> String {
    format!(
        r#"
[providers.{id}]
backend = "offline-fixture"
endpoint = "offline-fixture"
model = "offline-fixture"
reasoning_effort = "offline-fixture"
max_attempt_cost_usd = {price}
budget_enforcement = "hard"
credential_ref = "offline-fixture"
"#
    )
}

#[test]
fn simulation_reserves_each_paid_retry_against_the_exact_cost_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("single.afl"),
        r#"afl 1
workflow paid_retry {
  limits {
    max_active_wall: 1s
    max_wall: 1s
    max_cost_usd: 5
  }
  agent worker {
    provider: env.synthetic
    timeout: 10ms
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    max_tokens: 100
    on_overflow: fail
  }
  step paid_call = agent.run(agent: worker, context: ctx, retries: 2, retry_backoff: 3ms)
}
"#,
    )
    .unwrap();
    for (price, cents, with_env, timeout) in [
        ("2.50", Some(250), true, false),
        ("2.50", Some(250), true, true),
        ("2.49e0", Some(249), true, false),
        ("2.51", Some(251), true, false),
        ("1.01", Some(101), true, false),
        ("2.50", None, true, false),
        ("2.50", Some(0), false, false),
    ] {
        // Independent integer-cent model of dispatch, settlement and held timeouts.
        let (mut available, mut spent, mut outstanding, mut sends) = (500, 0, 0, 0);
        if let Some(cents) = cents {
            while sends < 3 && available >= cents {
                available -= cents;
                sends += 1;
                if timeout {
                    outstanding += cents;
                } else {
                    spent += cents;
                }
            }
        }
        assert_eq!(available + spent + outstanding, 500);
        let expect = if sends < 3 { "E0701" } else { "retry_fixture" };
        let mock = if timeout {
            serde_json::json!({"latency_ms": 20})
        } else {
            serde_json::json!({"latency_ms": 1, "error": "retry_fixture"})
        };
        let suite = simulated_call_suite(
            "single.afl",
            serde_json::json!({"paid_call": mock}),
            serde_json::json!({"status": "failed", "error_code": expect}),
        );
        std::fs::write(root.join("single.afl.sim.json"), suite.to_string()).unwrap();
        let mut env = OFFLINE_ENV.to_owned();
        if cents.is_some() {
            env.push_str(&provider_pin("synthetic", price));
        }
        std::fs::write(root.join("sim.env.toml"), env).unwrap();
        let mut args = vec!["test", "single.afl", "--json"];
        if with_env {
            args.extend(["--env", "sim.env.toml"]);
        }
        let report: Value = serde_json::from_str(&success(lang(root, &args))).unwrap();
        valid(&validator("afl-sim-test-report-v2.json"), &report);
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["effect_calls"], sends);
        assert_eq!(case["counts"]["agent_attempts"], sends);
        assert_eq!(case["counts"]["remote_mutations"], 0);
        assert_eq!(case["error_code"], expect);
        let decimal = |cents| {
            format!("{}.{:02}", cents / 100, cents % 100)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned()
        };
        assert_eq!(case["cost"]["settled_ceiling_usd"], decimal(spent));
        assert_eq!(
            case["cost"]["outstanding_ceiling_usd"],
            decimal(outstanding)
        );
        assert_eq!(case["cost"]["paid_budget_verified"], false);
        assert_eq!(report["paid_budget_verified"], false);
        if sends < 3 {
            let detail = case["detail"].as_str().unwrap();
            if cents.is_some() {
                assert_eq!(detail, "max_cost_usd exceeded");
            } else {
                assert_eq!(
                    detail,
                    "missing max_attempt_cost_usd for provider synthetic"
                );
            }
        }
    }
}

#[test]
fn simulation_verifies_a_shared_priced_budget_only_with_explicit_pins() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("shared.afl"),
        r#"afl 1
workflow shared_budget {
  limits { max_active_wall: 1s, max_wall: 1s, max_cost_usd: 5 }
  agent alpha {
    provider: env.alpha
    timeout: 10ms
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent beta {
    provider: env.beta
    timeout: 10ms
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    max_tokens: 100
    on_overflow: fail
  }
  step read_one = agent.run(agent: alpha, context: ctx)
  step read_two = agent.run(agent: beta, context: ctx)
}
"#,
    )
    .unwrap();
    for (beta, settled, expected_refusal) in [
        (Some("2.74"), "4.99", None),
        (Some("2.75"), "5", None),
        (Some("2.76"), "2.25", Some("max_cost_usd exceeded")),
        (
            Some("2.750000000000000001"),
            "2.25",
            Some("max_cost_usd exceeded"),
        ),
        (
            None,
            "2.25",
            Some("missing max_attempt_cost_usd for provider beta"),
        ),
    ] {
        let mut environment = OFFLINE_ENV.to_owned();
        environment.push_str(&provider_pin("alpha", "2.25"));
        if let Some(beta) = beta {
            environment.push_str(&provider_pin("beta", beta));
        }
        std::fs::write(root.join("shared.env.toml"), environment).unwrap();
        let response = json!({"blockers": 0, "summary": "local fixture"});
        let verified = expected_refusal.is_none();
        let (mocks, expect, starts) = if verified {
            (
                json!({"read_one": response, "read_two": response}),
                json!({"status": "succeeded"}),
                vec!["read_one", "read_two"],
            )
        } else {
            (
                json!({"read_one": response, "read_two": {}}),
                json!({"status": "failed", "error_code": "E0701"}),
                vec!["read_one"],
            )
        };
        let suite = simulated_call_suite("shared.afl", mocks, expect);
        std::fs::write(root.join("shared.afl.sim.json"), suite.to_string()).unwrap();
        let args = ["test", "shared.afl", "--env", "shared.env.toml", "--json"];
        let report: Value = serde_json::from_str(&success(lang(root, &args))).unwrap();
        valid(&validator("afl-sim-test-report-v2.json"), &report);
        assert_eq!(report["schema"], "afl/sim-test-report@2");
        assert_eq!(report["cost_mode"], "pinned_ceilings");
        assert_eq!(report["paid_budget_verified"], verified);
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["agent_attempts"], starts.len());
        assert_eq!(case["counts"]["remote_mutations"], 0);
        let started: Vec<_> = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["kind"] == "call_started")
            .map(|event| event["step"].as_str().unwrap())
            .collect();
        assert_eq!(started, starts);
        assert_eq!(
            case["cost"],
            json!({
                "paid_budget_verified": verified,
                "settled_ceiling_usd": settled,
                "outstanding_ceiling_usd": "0"
            })
        );
        assert_eq!(case["detail"].as_str(), expected_refusal);
        let strict = lang(
            root,
            &[args.as_slice(), &["--require-verified-budget"]].concat(),
        );
        assert_eq!(strict.status.code(), Some(if verified { 0 } else { 3 }));
        assert_eq!(
            serde_json::from_slice::<Value>(&strict.stdout).unwrap(),
            report
        );
    }

    let mut zero = OFFLINE_ENV.to_owned();
    zero.push_str(&provider_pin("alpha", "0.0"));
    std::fs::write(root.join("shared.env.toml"), zero).unwrap();
    refuses(
        lang(root, &["test", "shared.afl", "--env", "shared.env.toml"]),
        3,
        "invalid provider binding `alpha`",
    );
}
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
