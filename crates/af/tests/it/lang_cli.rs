use crate::common::{af, err, out, sha256_hex};
use crate::schemas::{valid, validator};
use serde_json::Value;
use std::path::PathBuf;

const QUICKSTART: &str = include_str!("../../../afl-lang/tests/fixtures/quickstart.afl");
const MISSING: &str = include_str!("../../../afl-ir/tests/fixtures/missing-authorized-choices.afl");

#[test]
fn frozen_workflows_reach_the_public_stage_one_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let diagnostics = validator("afl-diagnostics-v1.json");
    let compilation = validator("afl-compilation-v4.json");
    for (name, source, supported) in [
        (
            "af-dev-issue",
            include_str!("../../../afl-lang/tests/fixtures/af-dev-issue.afl"),
            true,
        ),
        ("review-pipeline", REVIEW_SOURCE, true),
        (
            "autoresearch",
            include_str!("../../../afl-lang/tests/fixtures/autoresearch.afl"),
            false,
        ),
        (
            "parquet-etl",
            include_str!("../../../afl-lang/tests/fixtures/parquet-etl.afl"),
            false,
        ),
        (
            "podcast-episode",
            include_str!("../../../afl-lang/tests/fixtures/podcast-episode.afl"),
            false,
        ),
    ] {
        let file = format!("{name}.afl");
        std::fs::write(dir.path().join(&file), source).unwrap();
        let mut expected_diagnostics = None;
        for verb in ["check", "validate", "compile"] {
            let output = lang(dir.path(), &[verb, &file, "--json"]);
            let context = format!("{verb} {name}");
            assert_eq!(
                output.status.code(),
                Some(i32::from(!supported)),
                "{context}: {} {}",
                err(&output),
                out(&output)
            );
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            if supported && verb == "compile" {
                valid(&compilation, &document);
                continue;
            }
            valid(&diagnostics, &document);
            if supported {
                assert_eq!(document["diagnostics"], serde_json::json!([]), "{context}");
            } else {
                assert_eq!(document["diagnostics"][0]["code"], "E0901", "{context}");
            }
            assert_eq!(
                *expected_diagnostics.get_or_insert_with(|| document.clone()),
                document,
                "{context}"
            );
        }
    }
}

#[test]
fn stage_one_deferral_preserves_lock_and_environment_admission() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@ext/sample@1" as sample
workflow stage_one {
  hook later on_timeout() for stage_one { let x = 1 }
}
"#;
    let file = root.join("stage.afl");
    let lock = root.join("afl.lock");
    let env = root.join("env.toml");
    let verbs = ["check", "validate", "compile"];
    let verify = |verb, extra: &[&str]| {
        let mut args = vec![verb, "stage.afl", "--json"];
        args.extend_from_slice(extra);
        lang(root, &args)
    };
    let deferred = |output: std::process::Output| {
        assert_eq!(output.status.code(), Some(1), "{}", out(&output));
        let diagnostics: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(diagnostics["schema"], "afl/diagnostics@1");
        assert_eq!(diagnostics["diagnostics"][0]["code"], "E0901");
        diagnostics
    };
    let refused = |output: std::process::Output, message: &str| {
        assert_eq!(output.status.code(), Some(3), "{}", out(&output));
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(error["schema"], "af/error@2");
        assert!(out(&output).contains(message), "{}", out(&output));
    };

    std::fs::write(
        &file,
        "afl 1\nimport \"@ext/sample@1\" as sample\nworkflow stage_one {}\n",
    )
    .unwrap();
    for verb in verbs {
        refused(verify(verb, &[]), "packages/sample/1/afl-package.toml");
    }

    std::fs::write(&file, source).unwrap();
    std::fs::write(&env, "schema = \"unknown\"\n[runtime]\nmax_slew_ppm = 1\n").unwrap();
    let expected = deferred(verify("check", &[]));
    for verb in verbs {
        assert_eq!(deferred(verify(verb, &[])), expected);
        refused(
            verify(verb, &["--env", "env.toml"]),
            "expected environment schema afl-env/1",
        );
    }

    let descriptor = root.join("packages/sample/1");
    std::fs::create_dir_all(&descriptor).unwrap();
    std::fs::write(
        descriptor.join("afl-package.toml"),
        "schema = \"afl-package/1\"\npackage = \"@ext/sample@1\"\n",
    )
    .unwrap();
    success(lang(root, &["pkg", "lock", "stage.afl"]));
    for verb in verbs {
        assert_eq!(deferred(verify(verb, &[])), expected);
        refused(
            verify(verb, &["--env", "env.toml"]),
            "expected environment schema afl-env/1",
        );
    }

    std::fs::write(&file, format!("{source}\n// changed since locking\n")).unwrap();
    for verb in verbs {
        refused(
            verify(verb, &[]),
            "afl.lock does not match the resolved closure",
        );
    }
    std::fs::write(lock, "{}").unwrap();
    for verb in verbs {
        refused(verify(verb, &[]), "invalid afl.lock");
    }
}

#[test]
fn frozen_arrow_maps_still_validate_under_the_v1_suite_schema() {
    // These are both nonempty bytestore_fixtures maps projected unchanged from
    // parquet-etl.afl.sim.json at 1c524b83fc49ad6826712cbfd7ca17035003292a.
    let maps: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/afl-parquet-bytestore-fixtures.json"
    ))
    .unwrap();
    assert_eq!(maps.len(), 2);
    let schema = validator("afl-sim-suite-v1.json");
    for map in maps {
        assert_eq!(map.as_object().unwrap().len(), 3);
        let mut suite = simulated_call_suite(
            "parquet-etl.afl",
            serde_json::json!({}),
            serde_json::json!({"status": "succeeded"}),
        );
        suite["cases"][0]["bytestore_fixtures"] = map;
        valid(&schema, &suite);
        afl_sim::Suite::parse(&suite.to_string()).unwrap();
    }
}

#[test]
fn repository_proofs_require_the_v2_suite_in_schema_and_reader() {
    use serde_json::json;

    let v1 = validator("afl-sim-suite-v1.json");
    let v2 = validator("afl-sim-suite-v2.json");
    let mut suite = simulated_call_suite("fixture.afl", json!({}), json!({"status": "succeeded"}));
    valid(&v1, &suite);
    assert!(!v2.is_valid(&suite));
    afl_sim::Suite::parse(&suite.to_string()).unwrap();

    for proofs in [json!({}), Value::Null] {
        suite["cases"][0]["cumulative_diff_proofs"] = proofs;
        assert!(!v1.is_valid(&suite));
        assert!(afl_sim::Suite::parse(&suite.to_string()).is_err());
    }
    suite["schema"] = json!("afl/sim-suite@2");
    assert!(!v2.is_valid(&suite));
    assert!(afl_sim::Suite::parse(&suite.to_string()).is_err());
    suite["cases"][0]["cumulative_diff_proofs"] = json!({});
    valid(&v2, &suite);
    afl_sim::Suite::parse(&suite.to_string()).unwrap();

    suite["schema"] = json!("afl/sim-suite@3");
    assert!(!v1.is_valid(&suite));
    assert!(!v2.is_valid(&suite));
    assert!(afl_sim::Suite::parse(&suite.to_string()).is_err());
    suite["schema"] = json!("afl/sim-suite@2");

    suite["cases"][0]["cumulative_diff_proofs"] = json!({
        (format!("sha256:{}", "a".repeat(64))): {"schema": "afl/sim-cumulative-diff@1"}
    });
    assert!(!v2.is_valid(&suite));
    assert!(afl_sim::Suite::parse(&suite.to_string()).is_err());
    suite["cases"][0]["cumulative_diff_proofs"] = json!({});
    suite["cases"][0]["unexpected"] = json!(true);
    assert!(!v2.is_valid(&suite));
    assert!(afl_sim::Suite::parse(&suite.to_string()).is_err());
}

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
            "af lang open-pr",
            Some(json!([{"state": "store", "when": null}, {"state": "remote", "when": null}])),
        ),
        (
            "af lang merge",
            Some(json!([{"state": "store", "when": null}, {"state": "remote", "when": null}])),
        ),
        ("af lang run-report", None),
        ("af lang run-report preimage", Some(json!([]))),
        ("af lang run-report attach", Some(json!([]))),
        ("af lang run-report verify", Some(json!([]))),
    ];
    let commands = document["commands"].as_array().unwrap();
    assert_eq!(commands.len(), expected.len());
    for (command, (name, writes)) in commands.iter().zip(expected) {
        assert_eq!(command["command"], name);
        assert_eq!(command["runnable"], writes.is_some());
        let human = if matches!(name, "af lang open-pr" | "af lang merge") {
            json!([{"need": "approval", "when": null}])
        } else {
            json!([])
        };
        let effects = writes.map_or(Value::Null, |writes| {
            json!({"tokens": "free", "charges_when": null, "writes": writes, "human": human})
        });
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
    let fresh = tempfile::tempdir().unwrap();
    std::fs::write(fresh.path().join("quick.ir.json"), &compile.stdout).unwrap();
    let compile: Value = serde_json::from_str(&out(&compile)).unwrap();
    valid(&validator("afl-compilation-v4.json"), &compile);
    valid(&validator("afl-ir-v3.json"), &compile["ir"]);
    valid(&validator("afl-sourcemap-v1.json"), &compile["source_map"]);
    assert_eq!(compile["ir"]["schema"], "afl/ir@3");
    assert_eq!(
        compile["source_map"]["source_digest"],
        check["source_digest"]
    );
    assert_eq!(compile["source_map"]["schema"], "afl/sourcemap@1");
    assert_eq!(
        compile["ir"]["ir_digest"],
        compile["source_map"]["ir_digest"]
    );
    for verb in ["check", "validate"] {
        let portable = run_in_offline_directory(fresh.path(), &[verb, "quick.ir.json", "--json"]);
        let verified: Value = serde_json::from_str(&success(portable)).unwrap();
        assert_eq!(verified, check);
    }
    assert!(!state.exists());
    assert!(!data.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(fresh.path()).unwrap().count(), 1);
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
    for verb in ["check", "validate", "compile"] {
        let output = lang(root, &[verb, "workflow/quick.afl", "--json"]);
        assert_eq!(output.status.code(), Some(3), "{verb}: {}", out(&output));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["schema"], "af/error@2");
        assert!(
            out(&output).contains("pkg/package.toml"),
            "{verb}: {}",
            out(&output)
        );
    }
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
    let compiled = success(lang(root, &["compile", "workflow/quick.afl"]));
    let compiled: Value = serde_json::from_str(&compiled).unwrap();
    let schema = validator("afl-compilation-v4.json");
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
    for legacy in [
        "afl/compilation@1",
        "afl/compilation@2",
        "afl/compilation@3",
    ] {
        let mut old = compiled.clone();
        old["schema"] = legacy.into();
        assert!(!schema.is_valid(&old));
        write_portable(&old);
        for verb in ["check", "validate"] {
            refuses(
                lang(portable.path(), &[verb, "quick.ir.json"]),
                1,
                "expected afl/compilation@4",
            );
        }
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
    max_retries: Int<2..5>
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

    std::fs::write(root.join("bounds.afl"), bounded.replace("1..3", "1..2")).unwrap();
    std::fs::write(&policy_file, policy(3, 6)).unwrap();
    refuses(check(), 3, "policy.max_dev_rounds must be in 1..=2");

    std::fs::write(
        &policy_file,
        policy(3, 6) + "[owners]\nmaintainers = ['self']\n",
    )
    .unwrap();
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
    valid(&validator("afl-sim-test-report-v2.json"), &report);
    assert_eq!(report["passed"], 1700);
    assert_eq!(report["failed"], 0);
    let bounds: Value =
        serde_json::from_str(include_str!("../fixtures/afl-sim-report-assertions.json")).unwrap();
    for (suite, (name, expected_passes)) in report["suites"]
        .as_array()
        .unwrap()
        .iter()
        .zip([("af-dev-issue", 1_000), ("review-pipeline", 700)])
    {
        let mut reconciliations = 0;
        let cases = suite["cases"].as_array().unwrap();
        assert_eq!(cases.len(), expected_passes, "{name}");
        assert!(cases.iter().all(|case| case["passed"] == true), "{name}");
        for case in cases {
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
fn compiled_review_merges_reserve_reconciliation_in_gate6() {
    let dir = tempfile::tempdir().unwrap();
    let compile = |source: &str| {
        std::fs::write(dir.path().join("review.afl"), source).unwrap();
        let artifact: Value = serde_json::from_str(&success(lang(
            dir.path(),
            &["compile", "review.afl", "--json"],
        )))
        .unwrap();
        valid(&validator("afl-compilation-v4.json"), &artifact);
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
    for (mutating, timeout, latency, missing, faults, seed, terminal, commits, events) in [
        (
            true,
            10,
            40,
            false,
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
            false,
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
            false,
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
            false,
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
            false,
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
            false,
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
        (
            true,
            10,
            5,
            true,
            false,
            "1..1",
            "escalated",
            1,
            vec![
                ("call_started", 0),
                ("remote_committed", 5),
                ("completion_lost", 5),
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
        if missing {
            mocks["panel/tag"]["present"] = json!(false);
        }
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
            assert_eq!(
                case["boot_ms"],
                if missing {
                    latency
                } else {
                    timeout.min(20) + 35
                }
            );
        }
    }
}

#[test]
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
fn compiled_on_tick_monitor_round_trips_offline() {
    compiled_monitor_round_trips_offline("on_tick", "");
}

#[test]
fn compiled_on_diff_monitor_round_trips_offline() {
    compiled_monitor_round_trips_offline("on_diff", "max_polls: 2");
}

fn compiled_monitor_round_trips_offline(mode: &str, polls: &str) {
    let source = format!(
        r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
workflow watch_issue {{
  inputs {{ repo: git.RepoSlug within policy.allowed_repos }}
  limits {{ max_active_wall: 20s, max_wall: 60s }}
  monitor issue {{
    watch: github.fetch_issue@2(repo: in.repo, issue_number: 1, timeout: 2s)
    mode: {mode}
    every: 1s
    {polls}
    max_events: 1
    until: ev.title == "closed"
  }}
  outputs {{ complete: true }}
}}
"#
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("monitor.afl"), source).unwrap();
    let encoded = success(run_in_offline_directory(
        dir.path(),
        &["compile", "monitor.afl"],
    ));
    let mut compilation: Value = serde_json::from_str(&encoded).unwrap();
    valid(&validator("afl-ir-v3.json"), &compilation["ir"]);
    let monitor_index = compilation["ir"]["opcodes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|op| op["op"] == "monitor" && op["path"] == "issue")
        .expect("compiler-emitted monitor opcode");
    assert_eq!(
        compilation["ir"]["opcodes"][monitor_index]["operands"]["mode"],
        mode
    );

    let detached = tempfile::tempdir().unwrap();
    let path = detached.path().join("monitor.ir.json");
    std::fs::write(&path, encoded).unwrap();
    let inspect = |verb| {
        let output =
            run_in_offline_directory(detached.path(), &[verb, "monitor.ir.json", "--json"]);
        let diagnostics: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), diagnostics)
    };
    let checked = inspect("check");
    assert_eq!(inspect("validate"), checked);
    assert_eq!(checked.0, Some(0), "{}", checked.1);
    assert_eq!(checked.1["error_count"], 0);

    let ir = &compilation["ir"];
    let parsed = afl_ir::Ir::parse_identity(&ir.to_string()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), *ir);

    compilation["ir"]["opcodes"][monitor_index]["op"] = "unknown_monitor".into();
    rehash_ir(&mut compilation);
    std::fs::write(&path, compilation.to_string()).unwrap();
    let rejected = inspect("check");
    assert_eq!(inspect("validate"), rejected);
    assert_eq!(rejected.0, Some(1), "{}", rejected.1);
    assert_eq!(
        rejected.1["diagnostics"][0]["message"],
        "invalid RC1 opcode"
    );
}

#[test]
fn check_and_validate_accept_identity_ir_and_refuse_tampered_or_open_documents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    let compilation: Value =
        serde_json::from_str(&success(lang(root, &["compile", "quick.afl"]))).unwrap();
    let path = root.join("quick.ir.json");
    let check_ir = |verb| {
        let result = lang(root, &[verb, "--opt=none", "quick.ir.json", "--json"]);
        let document: Value = serde_json::from_slice(&result.stdout).unwrap();
        valid(&validator("afl-diagnostics-v1.json"), &document);
        (result.status.code(), document)
    };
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

#[test]
fn archive_verifies_original_decision_bytes_and_both_pinned_wire_versions() {
    use afl_ir::{
        decision_archive,
        trust::{TrustAnchor, VerifiedTrust},
    };

    let fixture = TrustFixture::new();
    let host: toml::Table = toml::from_str(&fixture.host("", &fixture.admin)).unwrap();
    let anchor: TrustAnchor = host["anchor"].clone().try_into().unwrap();
    let body = fixture.body();
    let trust =
        VerifiedTrust::verify(&fixture.sign(&body), &anchor, &Default::default(), 0).unwrap();
    let archive = |pin_digest, pin: &[u8], preimage: &[u8], signature| {
        decision_archive::verify_signature(
            &trust,
            pin_digest,
            pin,
            preimage,
            "principal:test-owner",
            signature,
        )
    };
    let v2_pin = include_bytes!("../../../afl-ir/tests/fixtures/decision-archive-v2-pin.json");
    let v3_pin = include_bytes!("../../../afl-ir/tests/fixtures/decision-archive-v3-pin.json");
    let v2 = include_bytes!("../../../afl-ir/tests/fixtures/decision-archive-v2.jcs.json");
    let v3 = include_bytes!("../../../afl-ir/tests/fixtures/decision-archive-v3.jcs.json");
    let v2_sig = include_str!("../../../afl-ir/tests/fixtures/decision-archive-v2.sig");
    let v3_sig = include_str!("../../../afl-ir/tests/fixtures/decision-archive-v3.sig");
    let v2_pin_digest = "sha256:99d6edfc99fbcd9406aaf7356fa34a5920444dedb57272ef454ef12296f5c697";
    let v3_pin_digest = "sha256:96bfb7993eecfc83874e05f142fb396a0dfc4486687907a828e09b8c00cc230d";
    for (pin_digest, pin, preimage, signature, receipt_digest) in [
        (
            v2_pin_digest,
            v2_pin.as_slice(),
            v2.as_slice(),
            v2_sig,
            "7a325befb4ddc80386a38ecc726be4881570d2554faa94c50ea9bc076bf4185c",
        ),
        (
            v3_pin_digest,
            v3_pin.as_slice(),
            v3.as_slice(),
            v3_sig,
            "686372ccc13a9e64f4d692950c95e22d008266a5a77787535ad2ef29f2f2dee0",
        ),
    ] {
        valid(
            &validator("afl-offline-decision-pin-v1.json"),
            &serde_json::from_slice(pin).unwrap(),
        );
        assert_eq!(sha256_hex(preimage), receipt_digest);
        archive(pin_digest, pin, preimage, signature).unwrap();

        let mut noncanonical = preimage.to_vec();
        noncanonical.push(b' ');
        assert_eq!(
            archive(pin_digest, pin, &noncanonical, signature).unwrap_err(),
            "archived decision bytes are not canonical",
        );
    }
    for result in [
        archive(v2_pin_digest, v2_pin, v3, v3_sig),
        archive(v3_pin_digest, v3_pin, v2, v2_sig),
    ] {
        assert_eq!(
            result.unwrap_err(),
            "archived decision version differs from original Pin"
        );
    }
    assert_eq!(
        archive(v3_pin_digest, v2_pin, v2, v2_sig).unwrap_err(),
        "original decision Pin digest mismatch",
    );
    assert_eq!(
        archive(v2_pin_digest, v2_pin, v2, v3_sig).unwrap_err(),
        "invalid trust signature",
    );
}

#[test]
fn archive_verifies_original_public_writer_decision() {
    use afl_ir::{
        decision_archive::verify_signature,
        trust::{TrustAnchor, VerifiedTrust},
    };
    use std::collections::BTreeSet;

    let fixture: Value = serde_json::from_str(include_str!(
        "../../../afl-ir/tests/fixtures/decision-archive-public-writer.json"
    ))
    .unwrap();
    let archive = &fixture["archive"];
    let pin_digest = "sha256:1add6edfd49d7e3f7fab8cc42851d1e87bc9d1bd984a20b2218ec2306d0ea0b1";
    let pin = archive["pin"].as_str().unwrap().as_bytes();
    let preimage = archive["preimage"].as_str().unwrap().as_bytes();
    let signer = archive["signer"].as_str().unwrap();
    let trust_document = archive["trust"].as_str().unwrap();
    let anchor: TrustAnchor = serde_json::from_value(archive["anchor"].clone()).unwrap();
    let trust = VerifiedTrust::verify(trust_document, &anchor, &Default::default(), 0).unwrap();

    assert_eq!(archive["digest"], pin_digest);
    assert_eq!(format!("sha256:{}", sha256_hex(pin)), pin_digest);
    assert_eq!(
        sha256_hex(preimage),
        "ad2324f7f2008d9031049f00a242805fa244d2e4c65fc40b7ecad031131c8415"
    );
    assert_eq!(archive["decision_outcome"], "succeeded");
    assert_eq!(archive["run_id"], "run-8c25d55e77519e6ea30d5e198443bf78");
    let decision: Value = serde_json::from_slice(preimage).unwrap();
    assert_eq!(decision["run_id"], archive["run_id"]);
    assert_eq!(decision["schema"], "afl/signed-decision@3");
    assert_eq!(signer, "principal:fixture-approver");

    let document: toml::Table = toml::from_str(trust_document).unwrap();
    let principals = &document["principals"];
    let role_keys = BTreeSet::from([
        anchor.roots.keys["root"].as_str(),
        anchor.policy_admins.keys["policy"].as_str(),
        principals["principal:fixture-starter"]["pubkey"]
            .as_str()
            .unwrap(),
        principals[signer]["pubkey"].as_str().unwrap(),
    ]);
    assert_eq!(role_keys.len(), 4);

    assert_eq!(
        verify_signature(
            &trust,
            pin_digest,
            pin,
            preimage,
            signer,
            archive["signature"].as_str().unwrap(),
        ),
        Ok(())
    );
}

#[test]
fn archive_checks_v3_public_pin_wire_format_under_test_trust() {
    use afl_ir::{
        binding::{DecisionAuthority, SignedDecision},
        decision_archive::verify_signature,
        trust::{TrustAnchor, VerifiedTrust},
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::Signer as _;

    let fixture = TrustFixture::new();
    let host: toml::Table = toml::from_str(&fixture.host("", &fixture.admin)).unwrap();
    let anchor: TrustAnchor = host["anchor"].clone().try_into().unwrap();
    let trust_document = fixture.sign(&fixture.body());
    let trust = VerifiedTrust::verify(&trust_document, &anchor, &Default::default(), 0).unwrap();

    let pin =
        include_bytes!("../../../afl-ir/tests/fixtures/decision-archive-public-pin-fixture.json");
    let pin_digest = "sha256:bbb06cd2b6181493e1265b116f0106901854a121924f320f90783eb1e3f276f4";
    assert_eq!(format!("sha256:{}", sha256_hex(pin)), pin_digest);
    let choices = serde_json::json!(["open_pr"]);
    let group_set = serde_json::json!(["ci_owners"]);
    let preimage = SignedDecision {
        pin_digest,
        run_id: "run_public_pin_fixture",
        frame_key: "fk1:approve",
        decide_step_id: "approve",
        nonce: "n_fixture",
        expires_at_ms: 1_796_472_000_000,
        authority: DecisionAuthority {
            group: "maintainers",
            quorum: 1,
            require_groups: &group_set,
            all_of_groups: &serde_json::json!([]),
            exclude: &Default::default(),
            allow_self_approval: false,
        },
        authorized_choices: &choices,
        choice: "open_pr",
        prompt_digest: &format!("sha256:{}", sha256_hex(b"Approve?")),
        op_id: "@af/git@1.open_pr@1",
        args_jcs: "{}",
    }
    .canonical_v3()
    .unwrap();
    let sign = |data: &[u8]| {
        format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(fixture.owner.sign(data).to_bytes())
        )
    };
    let signature = sign(preimage.as_bytes());
    let archive = |trust: &VerifiedTrust, digest: &str, pin: &[u8]| {
        verify_signature(
            trust,
            digest,
            pin,
            preimage.as_bytes(),
            "principal:test-owner",
            &signature,
        )
    };
    archive(&trust, pin_digest, pin).unwrap();

    let observed =
        include_bytes!("../../../afl-ir/tests/fixtures/decision-archive-public-pin-observed.json");
    let observed_digest = "sha256:3cb55fdc7ca5328e4c2700fd0957f24fd50ec3f5d1bd02bd147afcda0d8c7775";
    assert_eq!(format!("sha256:{}", sha256_hex(observed)), observed_digest);
    assert_eq!(
        archive(&trust, observed_digest, observed).unwrap_err(),
        "archive trust differs from original Pin"
    );

    // Even an equivalent, independently authenticated TOML document changes
    // the exact trust document identity bound by the constructed Pin.
    let equivalent_trust =
        VerifiedTrust::verify(&(trust_document + "\n"), &anchor, &Default::default(), 0).unwrap();
    assert_eq!(
        archive(&equivalent_trust, pin_digest, pin).unwrap_err(),
        "archive trust differs from original Pin"
    );

    let mut reencoded = pin.to_vec();
    reencoded.push(b' ');
    assert_eq!(
        archive(&trust, pin_digest, &reencoded).unwrap_err(),
        "original decision Pin digest mismatch"
    );
    let reencoded_digest = format!("sha256:{}", sha256_hex(&reencoded));
    assert_eq!(
        archive(&trust, &reencoded_digest, &reencoded).unwrap_err(),
        "archived decision refers to a different Pin"
    );

    let mut edited: Value = serde_json::from_slice(pin).unwrap();
    let different_body = format!("sha256:{}", "0".repeat(64));
    let original_body = std::mem::replace(
        &mut edited["trust_digest"],
        serde_json::json!(different_body),
    );
    let different_pin = serde_json::to_vec(&edited).unwrap();
    assert_eq!(
        archive(
            &trust,
            &format!("sha256:{}", sha256_hex(&different_pin)),
            &different_pin,
        )
        .unwrap_err(),
        "archive trust differs from original Pin"
    );
    edited["trust_digest"] = original_body;
    edited["decision_schema"] = serde_json::json!("afl/signed-decision@3");
    let pin_with_version = serde_json::to_vec(&edited).unwrap();
    assert!(
        archive(
            &trust,
            &format!("sha256:{}", sha256_hex(&pin_with_version)),
            &pin_with_version,
        )
        .unwrap_err()
        .starts_with("invalid original decision Pin:")
    );

    let mut v2: Value = serde_json::from_slice(include_bytes!(
        "../../../afl-ir/tests/fixtures/decision-archive-v2.jcs.json"
    ))
    .unwrap();
    v2["pin_digest"] = serde_json::json!(pin_digest);
    let v2 = af_store::canonicalize(&v2).unwrap();
    assert_eq!(
        verify_signature(
            &trust,
            pin_digest,
            pin,
            &v2,
            "principal:test-owner",
            &sign(&v2),
        )
        .unwrap_err(),
        "archived decision version differs from original Pin"
    );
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

#[test]
fn simulation_admits_offline_policy_values_and_refuses_conflicts() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("policy.afl"),
        r#"afl 1
import "@std/types@1" as std
workflow policy_values {
  policy { max_retries: Int<1..4> }
  inputs { source: std.Url within policy.etl_sources }
  outputs { retries: policy.max_retries, allowed: in.source within policy.etl_sources }
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("policy.toml"),
        r#"schema = "afl/policy@9"
max_retries = 3
etl_sources = ["https://data.example/etl/"]
allowed_repos = ["example/test-only", "example/other"]
"#,
    )
    .unwrap();
    let mut suite = simulated_call_suite(
        "policy.afl",
        json!({}),
        json!({"status": "succeeded", "outputs": {"retries": 3, "allowed": true}}),
    );
    suite["cases"][0]["inputs"]["source"] = json!("https://data.example/etl/results");
    let run = |suite: &Value| {
        std::fs::write(root.join("policy.afl.sim.json"), suite.to_string()).unwrap();
        lang(
            root,
            &["test", "policy.afl", "--policy", "policy.toml", "--json"],
        )
    };
    let report_schema = validator("afl-sim-test-report-v2.json");
    for policy in [
        json!({}),
        json!({
            "max_retries": 3,
            "etl_sources": ["https://data.example/etl/"],
            "allowed_repos": ["example/test-only"],
            "allowed_recipients": ["principal:tester"]
        }),
    ] {
        suite["policy"] = policy;
        let report: Value = serde_json::from_str(&success(run(&suite))).unwrap();
        valid(&report_schema, &report);
        assert_eq!(report["passed"], 1);
        assert_eq!(
            report["suites"][0]["cases"][0]["outputs"],
            json!({"retries": 3, "allowed": true})
        );
    }
    for (policy, message) in [
        (
            json!({"max_retries": 2}),
            "E0801: suite policy.max_retries conflicts with --policy",
        ),
        (
            json!({"etl_sources": []}),
            "E0801: suite policy.etl_sources conflicts with --policy",
        ),
        (
            json!({"allowed_repos": ["example/outside"]}),
            "simulated repository outside offline policy allowlist",
        ),
    ] {
        suite["policy"] = policy;
        let output = run(&suite);
        assert_eq!(output.status.code(), Some(3), "{}", out(&output));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        valid(&report_schema, &report);
        assert_eq!(report["suites"][0]["error"], message);
        assert_eq!(report["suites"][0]["cases"], json!([]));
    }
}

#[test]
fn environment_reader_and_schema_agree_on_pool_and_extension_constraints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("env.afl"), "afl 1\nworkflow environment {}\n").unwrap();
    let suite = simulated_call_suite(
        "env.afl",
        serde_json::json!({}),
        serde_json::json!({"status": "succeeded"}),
    );
    std::fs::write(root.join("env.afl.sim.json"), suite.to_string()).unwrap();
    let environment = r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 4294967295
[pools.fixture]
os_targets = ["linux", "macos", "windows"]
worker_fingerprint = "fixture"
max_lanes = 4294967295
max_shm_bytes = 18446744073709551615
placement_labels = ["local"]
[extensions.fixture]
cas_root_rel = "store/.cache/.../content"
target_override = "fixture"
"#;
    let schema = validator("afl-env-v1.json");
    let check = |document: &str, error: Option<&str>| {
        let projected: Value = toml::from_str(document).unwrap();
        assert_eq!(schema.is_valid(&projected), error.is_none(), "{document}");
        std::fs::write(root.join("env.toml"), document).unwrap();
        for verb in ["check", "test"] {
            let output = lang(root, &[verb, "env.afl", "--env", "env.toml"]);
            if let Some(error) = error {
                refuses(output, 3, error);
            } else {
                success(output);
            }
        }
    };
    check(environment, None);
    check(OFFLINE_ENV, None);
    for key in ["max_slew_ppm", "max_lanes"] {
        for value in ["-1", "4294967296"] {
            let document =
                environment.replace(&format!("{key} = 4294967295"), &format!("{key} = {value}"));
            check(&document, Some("invalid configuration"));
        }
    }
    for (from, to, error) in [
        (
            "max_shm_bytes = 18446744073709551615",
            "max_shm_bytes = -1",
            "invalid configuration",
        ),
        (
            "worker_fingerprint = \"fixture\"",
            "worker_fingerprint = \"\"",
            "invalid pool binding",
        ),
        (
            "placement_labels = [\"local\"]",
            "placement_labels = [\"\"]",
            "invalid pool binding",
        ),
        (
            "target_override = \"fixture\"",
            "target_override = \"\"",
            "invalid target override",
        ),
    ] {
        check(&environment.replace(from, to), Some(error));
    }
    for root in [
        "",
        "/store",
        "store/",
        "store//data",
        ".",
        "store/../data",
        "store/.",
        "C:store",
        r"store\\data",
        r"store\u0000data",
    ] {
        let document = environment.replace("store/.cache/.../content", root);
        check(&document, Some("invalid relative CAS root"));
    }
    let overflow = "18446744073709551616";
    let mut projected: Value = toml::from_str(environment).unwrap();
    projected["pools"]["fixture"]["max_shm_bytes"] = serde_json::from_str(overflow).unwrap();
    assert!(!schema.is_valid(&projected));
    std::fs::write(
        root.join("env.toml"),
        environment.replace("18446744073709551615", overflow),
    )
    .unwrap();
    for verb in ["check", "test"] {
        refuses(
            lang(root, &[verb, "env.afl", "--env", "env.toml"]),
            3,
            "invalid configuration",
        );
    }
}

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

#[test]
fn pure_workflow_without_limits_compiles_and_simulates() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = "afl 1\nworkflow pure {\n  let forty = 40\n  outputs { result: forty + 2 }\n}\n";
    std::fs::write(root.join("pure.afl"), source).unwrap();
    let compiled: Value =
        serde_json::from_str(&success(lang(root, &["compile", "pure.afl"]))).unwrap();
    valid(&validator("afl-compilation-v4.json"), &compiled);
    assert!(
        compiled["ir"]["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|op| op["op"] != "limits")
    );
    let suite = simulated_call_suite(
        "pure.afl",
        json!({}),
        json!({"status": "succeeded", "outputs": {"result": 42}}),
    );
    std::fs::write(root.join("pure.afl.sim.json"), suite.to_string()).unwrap();
    let report: Value =
        serde_json::from_str(&success(lang(root, &["test", "pure.afl", "--json"]))).unwrap();
    valid(&validator("afl-sim-test-report-v2.json"), &report);
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(case["outputs"], json!({"result": 42}));
    assert_eq!(case["active_ms"], 0);
    assert_eq!(case["boot_ms"], 0);
    assert_eq!(case["counts"]["effect_calls"], 0);
}

#[test]
fn public_hook_entries_and_diagnostic_examples_compile_as_advertised() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let compile = |source: &str| {
        std::fs::write(root.join("guide.afl"), source).unwrap();
        lang(root, &["compile", "guide.afl", "--json"])
    };
    let check_diagnostic = |output: std::process::Output, code| {
        assert_eq!(output.status.code(), Some(1), "{}", out(&output));
        let diag: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(diag["diagnostics"][0]["code"], code, "{diag}");
    };
    let help: Value =
        serde_json::from_str(&success(lang(root, &["help", "hook", "--json"]))).unwrap();
    let variants = help["enum_variants"].as_array().unwrap();
    let events: Vec<_> = variants.iter().filter(|v| v["field"] == "event").collect();
    assert_eq!(events.len(), 8);
    for entry in events {
        let event = entry["value"].as_str().unwrap();
        let deferred = matches!(event, "on_exhaust" | "on_drain" | "on_timeout");
        assert_eq!(
            entry["availability"],
            if deferred { "stage_5" } else { "rc1" }
        );
        let filters: Vec<_> = variants
            .iter()
            .filter(|variant| variant["field"] == event)
            .collect();
        assert_eq!(
            filters.len(),
            if event == "on_budget_threshold" { 2 } else { 3 }
        );
        for filter in filters {
            assert_eq!(filter["availability"], entry["availability"]);
            assert_eq!(
                filter["unsupported_error_code"],
                entry["unsupported_error_code"]
            );
            let expression = match filter["value"].as_str().unwrap() {
                "none" => "",
                "target" => "target: vote",
                "expression" if event == "on_budget_threshold" => "percent >= 90",
                "expression" => "true",
                value => panic!("unexpected hook filter {value}"),
            };
            let source = format!(
                r#"afl 1
workflow guide {{
  limits {{ max_active_wall: 10ms, max_wall: 20ms, max_cost_usd: 1 }}
  hook h {event}({expression}) for guide {{ let x = 1 }}
  step vote = decide(choice: ["ok"], authorized_choices: ["ok"], quorum: 1 of policy.owners, expires: 1ms)
}}
"#
            );
            let output = compile(&source);
            if deferred {
                assert_eq!(entry["unsupported_error_code"], "E0901");
                check_diagnostic(output, "E0901");
            } else {
                success(output);
            }
        }
    }
    for code in ["E0305", "E0702"] {
        let explanation: Value =
            serde_json::from_str(&success(lang(root, &["explain", code, "--json"]))).unwrap();
        check_diagnostic(
            compile(explanation["minimal_counterexample"].as_str().unwrap()),
            code,
        );
    }
}

#[test]
fn simulation_selects_the_highest_priority_result_across_all_cleanups() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow cleanup_order {
  inputs { application_failed: Bool = false }
  limits { max_active_wall: 30ms, max_wall: 30ms }
  cleanup(on: always) {
    step older = call notify.send@1(recipient: policy.owners, message: "older", timeout: 10ms)
  }
  cleanup(on: always) {
    step newer = call notify.send@1(recipient: policy.owners, message: "newer", timeout: 10ms)
  }
  step main = call notify.send@1(recipient: policy.owners, message: "main", timeout: 10ms)
  require !in.application_failed else escalate("application error")
}
"#;
    let mock = |code: Option<&str>| match code {
        Some(code) => json!({"error": code, "latency_ms": 1}),
        None => json!({"latency_ms": 1}),
    };
    std::fs::write(root.join("cleanup.afl"), source).unwrap();
    for (main, newer, older, expected_error) in [
        (
            Some("E0804"),
            Some("transient"),
            None,
            Some(("E0804", "main")),
        ),
        (None, Some("transient"), None, Some(("transient", "newer"))),
        (
            None,
            Some("transient"),
            Some("E0804"),
            Some(("E0804", "older")),
        ),
        (
            Some("transient"),
            Some("E0804"),
            None,
            Some(("E0804", "newer")),
        ),
        (None, Some("E0804"), Some("E0803"), Some(("E0804", "newer"))),
        (Some("E0804"), Some("E0803"), None, Some(("E0804", "main"))),
        (None, Some("transient"), None, None),
    ] {
        let (expect, detail) = match expected_error {
            Some((code, winner)) => (
                json!({"status": "failed", "error_code": code}),
                format!("{winner}: mock returned an error"),
            ),
            None => (json!({"status": "escalated"}), "application error".into()),
        };
        let mut suite = simulated_call_suite(
            "cleanup.afl",
            json!({"main": mock(main), "newer": mock(newer), "older": mock(older)}),
            expect,
        );
        suite["cases"][0]["inputs"]["application_failed"] = json!(expected_error.is_none());
        suite["trust"]["owners"]["owners"] = json!(["principal:fixture"]);
        std::fs::write(root.join("cleanup.afl.sim.json"), suite.to_string()).unwrap();
        let report: Value =
            serde_json::from_str(&success(lang(root, &["test", "cleanup.afl", "--json"]))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["detail"], detail);
        assert_eq!(case["counts"]["effect_calls"], 3);
        let calls: Vec<_> = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["kind"] == "call_started")
            .map(|event| event["step"].as_str().unwrap())
            .collect();
        assert_eq!(calls, ["main", "newer", "older"]);
    }
}

#[test]
fn optional_error_hook_deadline_preserves_a_terminal_result() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow hook_deadline {
  limits { max_active_wall: 40ms, max_wall: 40ms }
  hook catch on_error(target: send) for hook_deadline {
    step alert = call notify.send@1(recipient: policy.owners, message: "alert", timeout: 10ms)
  }
  step panel = parallel(max_concurrency: 1, fail_fast: false) {
    send: optional(grace: 5ms) call notify.send@1(recipient: policy.owners, message: "work", timeout: 10ms)
  }
  outputs { sent: panel.send }
}
"#;
    std::fs::write(root.join("hook.afl"), source).unwrap();
    for (code, mut expect) in [
        ("E0804", json!({"status": "failed", "error_code": "E0804"})),
        (
            "transient",
            json!({"status": "succeeded", "outputs": {"sent": null}}),
        ),
    ] {
        expect["events_observed"] = json!(["optional_absent"]);
        let mut suite = simulated_call_suite(
            "hook.afl",
            json!({
                "panel/send": {"error": code, "latency_ms": 2},
                "catch/alert": {"latency_ms": 8}
            }),
            expect,
        );
        suite["trust"]["owners"]["owners"] = json!(["principal:fixture"]);
        std::fs::write(root.join("hook.afl.sim.json"), suite.to_string()).unwrap();
        let report: Value =
            serde_json::from_str(&success(lang(root, &["test", "hook.afl", "--json"]))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["boot_ms"], 5);
        assert_eq!(case["counts"]["effect_calls"], 2);
        if code == "E0804" {
            assert_eq!(case["detail"], "panel/send: mock returned an error");
        }
    }
}

#[test]
fn workflow_hooks_run_non_reentrantly_and_charge_repeated_occurrences() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow hooks {
  limits { max_active_wall: 24ms, max_wall: 24ms }
  hook before on_step_start(target: observer) for hooks {
    step note = call notify.send@1(recipient: policy.owners, message: "start", timeout: 2ms)
  }
  hook after on_step_complete(target: observer) for hooks {
    step note = call notify.send@1(recipient: policy.owners, message: "done", timeout: 2ms)
  }
  hook error on_error(target: observer) for hooks {
    step note = call notify.send@1(recipient: policy.owners, message: "error", timeout: 2ms)
  }
  step looped = revise(initial: { x: 0 }, max_iterations: 2, on_exhaust: emit_state) state {
    step observer = call notify.send@1(recipient: policy.owners, message: "work", timeout: 2ms)
    continue { x: 0 }
  }
}
"#;
    let source_path = root.join("hooks.afl");
    std::fs::write(&source_path, source.replace("24ms", "10ms")).unwrap();
    refuses(lang(root, &["compile", "hooks.afl"]), 1, "E0701");
    std::fs::write(&source_path, source).unwrap();
    let compiled: Value =
        serde_json::from_str(&success(lang(root, &["compile", "hooks.afl"]))).unwrap();
    let limits = compiled["ir"]["opcodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["path"] == "$limits")
        .unwrap();
    assert_eq!(limits["operands"]["bound"]["active_ms"], 22);

    let mut suite = simulated_call_suite(
        "hooks.afl",
        json!({
            "before/note": {"latency_ms": 1},
            "looped@0/observer": {"latency_ms": 1, "error": "non_retryable"},
            "error/note": {"latency_ms": 1}
        }),
        json!({"status": "failed", "error_code": "non_retryable"}),
    );
    suite["trust"]["owners"]["owners"] = json!(["principal:fixture"]);
    let mut complete = suite["cases"][0].clone();
    complete["name"] = json!("two successful iterations");
    complete["mocks"] = json!({
        "before/note": {"latency_ms": 1},
        "looped@*/observer": {"latency_ms": 1},
        "after/note": {"latency_ms": 1}
    });
    complete["expect"] = json!({"status": "succeeded"});
    suite["cases"].as_array_mut().unwrap().push(complete);
    std::fs::write(root.join("hooks.afl.sim.json"), suite.to_string()).unwrap();
    let report: Value =
        serde_json::from_str(&success(lang(root, &["test", "hooks.afl", "--json"]))).unwrap();
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(case["counts"]["effect_calls"], 3);
    assert_eq!(case["active_ms"], 3);
    let complete = &report["suites"][0]["cases"][1];
    assert_eq!(complete["counts"]["effect_calls"], 6);
    assert_eq!(complete["active_ms"], 6);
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

#[test]
fn signed_policy_binds_each_mutation_to_protected_patterns_and_required_groups() {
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
        lang(root, &args)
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
        valid(&validator("afl-compilation-v4.json"), &document);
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

#[test]
fn optional_missing_mutation_response_cannot_erase_dispatch_or_receipt() {
    use serde_json::json;

    let mut copy = SuiteCopy::review_case(0);
    let source = REVIEW_SOURCE.replacen(
        "      step merged = call git.merge@1(",
        "      step publication = parallel(max_concurrency: 1) {\n        merged: optional(grace: 10ms) call git.merge@1(",
        1,
    ).replace(
        "        endorse_with: approve_merge\n      )\n      emit merged",
        "        endorse_with: approve_merge\n        )\n      }\n      emit publication.merged",
    ).replace(
        "      step merged_protected = call git.merge@1(",
        "      step publication = parallel(max_concurrency: 1) {\n        merged: optional(grace: 10ms) call git.merge@1(",
    ).replace(
        "        endorse_with: approve_protected_merge\n      )\n      emit merged_protected",
        "        endorse_with: approve_protected_merge\n        )\n      }\n      emit publication.merged",
    ).replace("merge_pub.commit_sha", "merge_pub");
    std::fs::write(copy.dir.path().join("review-pipeline.afl"), source).unwrap();

    let frame = "merge_pub/publication/merged";
    let mocks = copy.suite["cases"][0]["mocks"].as_object_mut().unwrap();
    assert!(mocks.remove("merge_pub/merged").is_some());
    for (mock, status, commits, consumes, events) in [
        (
            json!({"present": false}),
            "succeeded",
            0,
            0,
            vec!["optional_absent"],
        ),
        (
            json!({"present": false, "latency_ms": 11}),
            "succeeded",
            0,
            1,
            vec![
                "receipt_consumed",
                "call_started",
                "call_timed_out",
                "reconcile_started",
                "remote_absent",
                "optional_absent",
            ],
        ),
        (
            json!({"present": false, "latency_ms": 1}),
            "escalated",
            1,
            1,
            vec![
                "receipt_consumed",
                "call_started",
                "remote_committed",
                "completion_lost",
                "reconcile_started",
                "remote_ambiguous",
            ],
        ),
    ] {
        copy.suite["cases"][0]["mocks"][frame] = mock;
        copy.suite["cases"][0]["expect"] = json!({"status": status});
        let report = copy.run(0);
        valid(&validator("afl-sim-test-report-v2.json"), &report);
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["remote_mutations"], commits);
        assert_eq!(case["counts"]["receipts_consumed"], consumes);
        let observed: Vec<_> = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["step"] == frame)
            .map(|event| event["kind"].as_str().unwrap())
            .collect();
        assert_eq!(observed, events);
    }
}

#[test]
fn budget_threshold_hook_fires_once_for_a_matching_paid_budget() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("budget.afl"), r#"afl 1
import "@std/notify@1" as notify
workflow budget {
  limits { max_active_wall: 40ms, max_wall: 40ms, max_cost_usd: 10 }
  hook spend on_budget_threshold(percent >= 80) for budget {
    step notify_owner = call notify.send@1(recipient: policy.owners, message: "paid budget threshold", timeout: 3ms)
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
  step first = agent.run(agent: worker, context: ctx)
  step second = agent.run(agent: worker, context: ctx)
  step third = agent.run(agent: worker, context: ctx)
}
"#).unwrap();
    std::fs::write(
        root.join("env.toml"),
        format!("{OFFLINE_ENV}{}", provider_pin("synthetic", "3")),
    )
    .unwrap();
    let reply = json!({"blockers": 0, "summary": "match"});
    let mut suite = simulated_call_suite(
        "budget.afl",
        json!({
            "first": reply, "second": reply, "third": reply,
            "spend/notify_owner": {"latency_ms": 1}
        }),
        json!({"status": "succeeded"}),
    );
    suite["trust"]["owners"]["owners"] = json!(["principal:fixture"]);
    std::fs::write(root.join("budget.afl.sim.json"), suite.to_string()).unwrap();
    let report: Value = serde_json::from_str(&success(lang(
        root,
        &[
            "test",
            "budget.afl",
            "--json",
            "--env",
            "env.toml",
            "--require-verified-budget",
        ],
    )))
    .unwrap();
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(case["counts"]["effect_calls"], 4);
    assert_eq!(case["counts"]["agent_attempts"], 3);
    assert_eq!(case["active_ms"], 1);
}

#[test]
fn budget_events_cover_zero_fractional_and_maximum_costs() {
    use serde_json::json;
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (name, ceiling, price, filter, attempts, fires, settled) in [
        ("initialization", "10", None, "percent == 0", 0, 0, "0"),
        ("zero local cost", "10", None, "percent == 0", 2, 1, "0"),
        (
            "below one percent",
            "10",
            Some("0.01"),
            "percent == 0",
            2,
            1,
            "0.02",
        ),
        ("nonmatching zero", "10", None, "percent > 0", 2, 0, "0"),
        (
            "4e18",
            "4000000000000000000",
            Some("4e18"),
            "percent == 100",
            1,
            1,
            "4000000000000000000",
        ),
        (
            "max less one unit",
            "9223372036854775807",
            Some("9223372036854775806.999999999999999999"),
            "percent == 99",
            1,
            1,
            "9223372036854775806.999999999999999999",
        ),
        (
            "max at ceiling",
            "9223372036854775807",
            Some("9223372036854775807"),
            "percent == 100",
            1,
            1,
            "9223372036854775807",
        ),
    ] {
        let mut source = format!(
            r#"afl 1
import "@std/notify@1" as notify
workflow budget {{
  limits {{ max_active_wall: 23ms, max_wall: 23ms, max_cost_usd: {ceiling} }}
  hook spend on_budget_threshold({filter}) for budget {{
    step note = call notify.send@1(recipient: policy.owners, message: "threshold", timeout: 3ms)
  }}
  agent worker {{
    provider: env.synthetic
    timeout: 10ms
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx {{ max_tokens: 100, on_overflow: fail }}
"#
        );
        let mut mocks = json!({});
        for attempt in 0..attempts {
            writeln!(
                source,
                "  step attempt_{attempt} = agent.run(agent: worker, context: ctx)"
            )
            .unwrap();
            mocks[format!("attempt_{attempt}")] = json!({"blockers": 0, "summary": "fixture"});
        }
        source.push_str(
            "}
",
        );
        if fires == 1 {
            mocks["spend/note"] = json!({"latency_ms": 1});
        }
        std::fs::write(root.join("budget.afl"), source).unwrap();
        let compilation: Value =
            serde_json::from_str(&success(lang(root, &["compile", "budget.afl"]))).unwrap();
        let limits = compilation["ir"]["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["op"] == "limits")
            .unwrap();
        assert_eq!(
            limits["operands"]["bound"]["active_ms"],
            10 * attempts + 3,
            "{name}"
        );
        let mut suite = simulated_call_suite("budget.afl", mocks, json!({"status": "succeeded"}));
        suite["trust"]["owners"]["owners"] = json!(["principal:fixture"]);
        std::fs::write(root.join("budget.afl.sim.json"), suite.to_string()).unwrap();
        let mut args = vec!["test", "budget.afl", "--json"];
        if let Some(price) = price {
            std::fs::write(
                root.join("env.toml"),
                format!("{OFFLINE_ENV}{}", provider_pin("synthetic", price)),
            )
            .unwrap();
            args.extend(["--env", "env.toml", "--require-verified-budget"]);
        }
        let report: Value = serde_json::from_str(&success(lang(root, &args))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["agent_attempts"], attempts, "{name}");
        assert_eq!(case["counts"]["effect_calls"], attempts + fires, "{name}");
        assert_eq!(case["cost"]["settled_ceiling_usd"], settled, "{name}");
        assert_eq!(case["cost"]["outstanding_ceiling_usd"], "0", "{name}");
        assert_eq!(case["active_ms"], fires, "{name}");
        let events = case["events"].as_array().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["step"] == "spend/note" && event["kind"] == "call_completed")
                .count(),
            fires as usize,
            "{name}"
        );
        if fires == 1 {
            let first = events
                .iter()
                .position(|event| event["step"] == "attempt_0" && event["kind"] == "call_started")
                .unwrap();
            let hook = events
                .iter()
                .position(|event| event["step"] == "spend/note")
                .unwrap();
            assert!(first < hook, "{name}");
        }
    }
}

fn compile_and_simulate_values(source: &str, inputs: Value, expected: Value) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("values.afl"), source).unwrap();
    let compilation: Value =
        serde_json::from_str(&success(lang(root, &["compile", "values.afl"]))).unwrap();
    valid(&validator("afl-compilation-v4.json"), &compilation);

    let mut suite = simulated_call_suite(
        "values.afl",
        serde_json::json!({}),
        serde_json::json!({"status": "succeeded", "outputs": expected}),
    );
    suite["cases"][0]["inputs"] = inputs;
    std::fs::write(root.join("values.afl.sim.json"), suite.to_string()).unwrap();
    let report: Value =
        serde_json::from_str(&success(lang(root, &["test", "values.afl", "--json"]))).unwrap();
    valid(&validator("afl-sim-test-report-v2.json"), &report);
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(case["outputs"], expected);
    assert_eq!(case["counts"]["effect_calls"], 0);
    assert_eq!(case["boot_ms"], 0);
}

#[test]
fn pure_branch_returns_selected_value() {
    use serde_json::json;
    compile_and_simulate_values(
        r#"afl 1
workflow example {
  let v = branch true {
    true => { emit 2 }
    else => { emit 3 }
  }
  outputs { result: v }
}
"#,
        json!({}),
        json!({"result": 2}),
    );
}

#[test]
fn nested_pure_match_and_branch_preserve_let_and_pattern_bindings() {
    use serde_json::json;
    compile_and_simulate_values(
        r#"afl 1
workflow nested {
  let result = match some(2) {
    some(item) => {
      let inner = branch false {
        true => { emit 0 }
        else => { emit item + 3 }
      }
      emit inner * 2
    }
    none => { emit 0 }
  }
  outputs { result: result }
}
"#,
        json!({}),
        json!({"result": 10}),
    );
}

#[test]
fn pure_arms_require_let_initializers_before_emit() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for dispatch in [
        "branch true { true => { emit 7 } else => { emit 0 } }",
        "match some(7) { some(n) => { emit n }, none => { emit 0 } }",
    ] {
        let source = format!(
            r#"afl 1
workflow nested {{
  let result = branch true {{
    true => {{
      {dispatch}
      emit 7
    }}
    else => {{ emit 0 }}
  }}
  outputs {{ result: result }}
}}
"#
        );
        std::fs::write(root.join("values.afl"), &source).unwrap();
        let suite = simulated_call_suite("values.afl", json!({}), json!({"status":"succeeded"}));
        std::fs::write(root.join("values.afl.sim.json"), suite.to_string()).unwrap();
        for verb in ["compile", "test"] {
            refuses(lang(root, &[verb, "values.afl"]), 1, "E0101");
        }
        let valid = source
            .replace(dispatch, &format!("let inner = {dispatch}"))
            .replace("      emit 7", "      emit inner");
        compile_and_simulate_values(&valid, json!({}), json!({"result": 7}));
    }
}

#[test]
fn statement_dispatches_still_run_in_workflow_blocks() {
    compile_and_simulate_values(
        r#"afl 1
workflow normal_statements {
  branch true {
    true => { let n = 1 }
    else => { let n = 2 }
  }
  match some(3) {
    some(n) => { let checked = n + 1 }
    none => { let checked = 0 }
  }
  outputs { result: 7 }
}
"#,
        serde_json::json!({}),
        serde_json::json!({"result": 7}),
    );
}

#[test]
fn subflow_argument_returns_explicit_typed_value() {
    use serde_json::json;
    compile_and_simulate_values(
        r#"afl 1
subflow identity(x: Text) -> Text {
  emit x
}
workflow example {
  step value = call identity(x: "typed")
  outputs { result: value }
}
"#,
        json!({}),
        json!({"result": "typed"}),
    );
}

#[test]
fn nested_subflow_binds_default_at_compiled_reference() {
    use serde_json::json;
    compile_and_simulate_values(
        r#"afl 1
subflow identity(x: Text = "default") -> Text {
  emit x
}
subflow wrapper(y: Text = "outer") -> Text {
  step implicit = call identity()
  step explicit = call identity(x: y)
  emit implicit + explicit
}
workflow nested {
  step value = call wrapper()
  outputs { result: value }
}
"#,
        json!({}),
        json!({"result": "defaultouter"}),
    );
}

#[test]
fn git_sha_defaults_and_inputs_use_canonical_object_ids() {
    use serde_json::json;

    let bare = "0000111122223333444455556666777788889999";
    let sha1 = format!("sha1:{bare}");
    let sha256 = format!("sha256:{}", "a".repeat(64));
    for (literal, input, expected) in [
        (bare, None, sha1.as_str()),
        (sha1.as_str(), None, sha1.as_str()),
        (sha256.as_str(), Some(sha1.as_str()), sha1.as_str()),
        (sha1.as_str(), Some(sha256.as_str()), sha256.as_str()),
    ] {
        let source = format!(
            r#"afl 1
import "@af/git@1" as git
workflow ids {{
  inputs {{ sha: git.Sha = "{literal}" }}
  outputs {{ result: in.sha }}
}}
"#
        );
        compile_and_simulate_values(
            &source,
            input.map_or_else(|| json!({}), |sha| json!({"sha": sha})),
            json!({"result": expected}),
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = |default: &str| {
        format!(
            r#"afl 1
import "@af/git@1" as git
workflow ids {{
  inputs {{ sha: git.Sha = "{default}" }}
  outputs {{ result: in.sha }}
}}
"#
        )
    };
    for invalid in [
        "sha1:abcd".to_owned(),
        format!("sha256:{bare}"),
        format!("sha1:{}", "A".repeat(40)),
    ] {
        std::fs::write(root.join("ids.afl"), source(&invalid)).unwrap();
        refuses(lang(root, &["compile", "ids.afl"]), 1, "E0201");
    }
    std::fs::write(root.join("ids.afl"), source(&sha1)).unwrap();
    let mut suite = simulated_call_suite("ids.afl", json!({}), json!({"status":"failed"}));
    suite["cases"][0]["inputs"] = json!({"sha": bare});
    std::fs::write(root.join("ids.afl.sim.json"), suite.to_string()).unwrap();
    let output = lang(root, &["test", "ids.afl", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(out(&output).contains("invalid value for sha"));
}

#[test]
fn source_integer_extrema_round_trip_and_neighbors_are_rejected() {
    use serde_json::json;

    compile_and_simulate_values(
        r#"afl 1
workflow bounds {
  outputs { min: -9223372036854775808, max: 9223372036854775807 }
}
"#,
        json!({}),
        json!({"min": i64::MIN, "max": i64::MAX}),
    );
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for literal in [
        "-9223372036854775809",
        "9223372036854775808",
        "-(-9223372036854775808)",
    ] {
        std::fs::write(
            root.join("bounds.afl"),
            format!("afl 1\nworkflow bounds {{ outputs {{ result: {literal} }} }}\n"),
        )
        .unwrap();
        refuses(lang(root, &["compile", "bounds.afl"]), 1, "E0201");
    }
}

#[test]
fn within_coerces_scalar_and_subset_without_erasing_union_tags() {
    use serde_json::json;

    let source = r#"afl 1
workflow membership {
  inputs {
    ident: Identifier
    texts: List<Text>
    idents: List<Identifier>
    allowed: List<Text | Identifier>
  }
  outputs {
    text: "same" within in.allowed
    ident: in.ident within in.allowed
    texts: in.texts within in.allowed
    idents: in.idents within in.allowed
    empty: [] within in.allowed
  }
}
"#;
    for (arm, text) in [("Text", true), ("Identifier", false)] {
        compile_and_simulate_values(
            source,
            json!({
                "ident": "same", "texts": ["same"], "idents": ["same"],
                "allowed": [{"type": {"kind": "scalar", "value": arm}, "value": "same"}]
            }),
            json!({"text": text, "ident": !text, "texts": text, "idents": !text, "empty": true}),
        );
    }
}

#[test]
fn url_input_refinement_and_expression_share_uri_containment() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("urls.afl"),
        r#"afl 1
import "@std/types@1" as std
workflow urls {
  inputs { source: std.Url within policy.etl_sources }
  outputs { within_source: in.source within policy.etl_sources }
}
"#,
    )
    .unwrap();
    let output = lang(root, &["compile", "urls.afl", "--json"]);
    let compilation: Value = serde_json::from_str(&success(output)).unwrap();
    valid(&validator("afl-compilation-v4.json"), &compilation);
    for (url, allowed) in [
        ("https://data.example/etl/daily/file.parquet", true),
        ("https://other.example/etl/file.parquet", false),
        ("https://data.example:444/etl/file.parquet", false),
        ("https://data.example/etl-other/file.parquet", false),
        ("https://data.example/etl/%2e%2e/file.parquet", false),
    ] {
        let expect = if allowed {
            json!({"status": "succeeded", "outputs": {"within_source": true}})
        } else {
            json!({"status": "failed", "error_code": "E0401"})
        };
        let mut suite = simulated_call_suite("urls.afl", json!({}), expect);
        suite["policy"]["etl_sources"] = json!(["https://data.example/etl/"]);
        suite["cases"][0]["inputs"]["source"] = json!(url);
        std::fs::write(root.join("urls.afl.sim.json"), suite.to_string()).unwrap();
        success(lang(root, &["test", "urls.afl", "--json"]));
    }
}

#[test]
fn one_tib_literal_compiles_to_bytes() {
    use serde_json::json;
    compile_and_simulate_values(
        r#"afl 1
workflow example {
  outputs { result: 1TiB }
}
"#,
        json!({}),
        json!({"result": 1_099_511_627_776_i64}),
    );
}

#[test]
fn size_input_accepts_integer_bytes_and_checks_size_literals() {
    use serde_json::json;
    let source = r#"afl 1
workflow example {
  inputs { amount: Size }
  outputs { result: in.amount }
}
"#;
    compile_and_simulate_values(source, json!({"amount": 1024}), json!({"result": 1024}));
    compile_and_simulate_values(
        r#"afl 1
workflow sizes {
  outputs { result: [1KiB, 1MiB, 1GiB, 1TiB] }
}
"#,
        json!({}),
        json!({"result": [1_i64 << 10, 1_i64 << 20, 1_i64 << 30, 1_i64 << 40]}),
    );
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("bytes.afl"), source).unwrap();
    for amount in [json!(-1), json!(1.5), json!("1024")] {
        let mut suite = simulated_call_suite("bytes.afl", json!({}), json!({"status": "failed"}));
        suite["cases"][0]["inputs"]["amount"] = amount;
        std::fs::write(root.join("bytes.afl.sim.json"), suite.to_string()).unwrap();
        let output = lang(root, &["test", "bytes.afl", "--json"]);
        assert_eq!(output.status.code(), Some(2));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            report["suites"][0]["cases"][0]["failures"][0]["message"],
            "invalid value for amount"
        );
    }
    std::fs::write(
        root.join("overflow.afl"),
        "afl 1\nworkflow overflow { outputs { result: 8388608TiB } }\n",
    )
    .unwrap();
    refuses(lang(root, &["compile", "overflow.afl"]), 1, "E0201");
}

#[test]
fn union_arguments_preserve_same_spelling_across_cli_and_subflows() {
    use serde_json::json;
    let tag = |ty, value| json!({"type": {"kind": "scalar", "value": ty}, "value": value});
    compile_and_simulate_values(
        r#"afl 1
subflow principal_or_text(x: Principal | Text) -> Principal | Text {
  emit x
}
subflow identifier_or_text(x: Identifier | Text) -> Identifier | Text {
  emit x
}
workflow unions {
  inputs { identifier: Identifier | Text }
  step principal = call principal_or_text(x: run.started_by)
  step as_text = call principal_or_text(x: "principal:tester")
  step tagged_id = call identifier_or_text(x: in.identifier)
  step id_text = call identifier_or_text(x: "same")
  outputs { principal: principal, as_text: as_text, id: tagged_id, id_text: id_text }
}
"#,
        json!({"identifier": tag("Identifier", "same")}),
        json!({
            "principal": tag("Principal", "principal:tester"),
            "as_text": tag("Text", "principal:tester"),
            "id": tag("Identifier", "same"),
            "id_text": tag("Text", "same")
        }),
    );
    compile_and_simulate_values(
        "afl 1\nworkflow legacy { inputs { x: Identifier | Text }\n outputs { result: in.x } }\n",
        json!({"x": "same"}),
        json!({"result": tag("Text", "same")}),
    );
}

#[test]
fn union_equality_and_literal_patterns_keep_concrete_arm_identity() {
    use serde_json::json;
    let source = r#"afl 1
workflow compare_union {
  inputs {
    x: Identifier | Text
    ident: Identifier
    other: Identifier | Text
  }
  let literal = match in.x {
    "same" => { emit true }
    _ => { emit false }
  }
  outputs {
    text: in.x == "same"
    ident: in.ident == in.x
    distinct: in.x != in.other
    literal: literal
    record: { item: in.x } == { item: "same" }
  }
}
"#;
    let tagged = |ty| json!({"type":{"kind":"scalar","value":ty},"value":"same"});
    for (x, other, is_text, distinct) in [
        (json!("same"), tagged("Text"), true, false),
        (json!("same"), tagged("Identifier"), true, true),
        (tagged("Identifier"), tagged("Text"), false, true),
        (tagged("Identifier"), tagged("Identifier"), false, false),
    ] {
        compile_and_simulate_values(
            source,
            json!({"x":x,"ident":"same","other":other}),
            json!({"text":is_text,"ident":!is_text,"distinct":distinct,"literal":is_text,"record":is_text}),
        );
    }
}

#[test]
fn parallel_approval_and_nested_arm_share_deadline_without_erasing_commits() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let source = format!(
        r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
subflow nested() -> Bool {{
  limits {{ max_active_wall: 50ms, max_wall: 100ms }}
  hook catch on_error(target: prior) for parallel_approval {{
    step alert = call notify.send@1(recipient: policy.owners, message: "prior failed", timeout: 3ms)
  }}
  step prior = call git.tag@1(repo: "example/test-only", sha: "{sha}", timeout: 10ms) with approval(policy.owners, quorum: 1, expires: 30ms)
  step after = call notify.send@1(recipient: policy.owners, message: "after", timeout: 20ms)
  emit true
}}
workflow parallel_approval {{
  limits {{ max_active_wall: 200ms, max_wall: 300ms }}
  step panel = parallel(max_concurrency: 2) {{
    approved: optional(grace: 10ms) call git.tag@1(repo: "example/test-only", sha: "{sha}", timeout: 20ms) with approval(policy.owners, quorum: 1, expires: 30ms)
    child: optional(grace: 10ms) call nested()
  }}
  outputs {{ child: panel.child }}
}}
"#,
    );
    std::fs::write(root.join("parallel.afl"), source).unwrap();
    success(lang(root, &["compile", "parallel.afl"]));
    for (choice, latency, status, consumes, commits, prior_latency, handler) in [
        ("approve", 3, "succeeded", 2, 2, 4, false),
        ("reject", 3, "cancelled", 1, 1, 4, false),
        ("approve", 15, "succeeded", 1, 1, 4, false),
        ("approve", 15, "escalated", 1, 1, 4, true),
        ("approve", 15, "escalated", 1, 1, 10, false),
        ("approve", 15, "recovered", 1, 0, 4, true),
    ] {
        let mut mocks = json!({
            "panel/approved/approval": {"decision": choice, "signers": ["principal:owner"], "latency_ms": latency},
            "panel/child/prior/approval": {"decision": "approve", "signers": ["principal:owner"]},
            "panel/child/prior": {"commit_sha": format!("sha1:{sha}"), "latency_ms": 4},
            "panel/child/after": {"latency_ms": 7}
        });
        if consumes == 2 {
            mocks["panel/approved"] = json!({"commit_sha": format!("sha1:{sha}"), "latency_ms": 1});
        }
        if status == "escalated" {
            mocks["panel/child/prior"] = json!({"present": false, "latency_ms": prior_latency});
        } else if status == "recovered" {
            mocks["panel/child/prior"] =
                json!({"error":"non_retryable", "latency_ms": prior_latency});
        }
        if matches!(status, "escalated" | "recovered") {
            mocks.as_object_mut().unwrap().remove("panel/child/after");
        }
        if handler {
            mocks["panel/child/catch/alert"] = json!({"latency_ms": 1});
        }
        let expected_status = if status == "recovered" {
            "succeeded"
        } else {
            status
        };
        let mut suite =
            simulated_call_suite("parallel.afl", mocks, json!({"status": expected_status}));
        suite["trust"]["owners"]["owners"] = json!(["principal:owner"]);
        std::fs::write(root.join("parallel.afl.sim.json"), suite.to_string()).unwrap();
        let report: Value =
            serde_json::from_str(&success(lang(root, &["test", "parallel.afl", "--json"])))
                .unwrap();
        valid(&validator("afl-sim-test-report-v2.json"), &report);
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["receipts_consumed"], consumes);
        assert_eq!(case["counts"]["remote_mutations"], commits);
        assert_eq!(case["boot_ms"], 10);
        assert_eq!(
            case["active_ms"],
            if matches!(status, "escalated" | "recovered") {
                prior_latency + u64::from(handler)
            } else {
                10
            }
        );
        if expected_status == "succeeded" {
            assert_eq!(case["outputs"], json!({"child": null}));
        }
        let events = case["events"].as_array().unwrap();
        assert_eq!(
            events.iter().any(|event| {
                event["step"] == "panel/child/after"
                    && event["kind"] == "optional_absent"
                    && event["boot_ms"] == 10
            }),
            !matches!(status, "escalated" | "recovered")
        );
        assert_eq!(
            events
                .iter()
                .any(|event| event["step"] == "panel/child/catch/alert"
                    && event["kind"] == "call_completed"),
            handler
        );
        if status == "recovered" {
            assert!(events.iter().any(
                |event| event["step"] == "panel/child/prior" && event["kind"] == "call_failed"
            ));
        }
        if status == "escalated" {
            assert_eq!(case["detail"], "panel/child/prior: AmbiguousEffect");
        }
        assert_eq!(
            events.iter().any(|event| {
                event["step"] == "panel/approved" && event["kind"] == "call_started"
            }),
            consumes == 2
        );
    }
}

#[test]
fn bounded_loop_rechecks_control_at_every_reachable_back_edge() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    for (iterations, selector, expected) in [
        (2, "state.keep", Some(2)),
        (2, "in.keep", None),
        (1, "in.keep", Some(1)),
        (0, "in.keep", Some(0)),
    ] {
        let source = format!(
            r#"afl 1
import "@af/git@1" as git
workflow loop_trust {{
  inputs {{ keep: Bool }}
  limits {{ max_active_wall: 100ms, max_wall: 100ms }}
  step looped = revise(initial: {{ keep: true }}, max_iterations: {iterations}, on_exhaust: emit_state) state {{
    step tag = call git.tag@1(repo: "example/test-only", sha: "{sha}", timeout: 1ms)
    branch {selector} {{
      true => {{ continue {{ keep: true }} }}
      else => {{ break {{ keep: false }} }}
    }}
  }}
  outputs {{ result: looped.keep }}
}}
"#,
        );
        std::fs::write(root.join("loop.afl"), source).unwrap();
        let compile = lang(root, &["compile", "loop.afl"]);
        let Some(commits) = expected else {
            refuses(compile, 1, "E0401");
            continue;
        };
        let compilation: Value = serde_json::from_str(&success(compile)).unwrap();
        let ops = compilation["ir"]["opcodes"].as_array().unwrap();
        assert_eq!(
            ops.iter().filter(|op| op["path"] == "looped/tag").count(),
            1
        );
        let mocks = if commits > 0 {
            json!({"looped@*/tag": {"commit_sha": format!("sha1:{sha}"), "latency_ms": 1}})
        } else {
            json!({})
        };
        let mut suite = simulated_call_suite(
            "loop.afl",
            mocks,
            json!({"status": "succeeded", "outputs": {"result": true}}),
        );
        suite["cases"][0]["inputs"]["keep"] = json!(true);
        std::fs::write(root.join("loop.afl.sim.json"), suite.to_string()).unwrap();
        let report: Value =
            serde_json::from_str(&success(lang(root, &["test", "loop.afl", "--json"]))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["counts"]["remote_mutations"], commits);
    }
}

#[test]
fn revise_exhaustion_distinguishes_actions_from_failures() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
workflow exhaustion {
  inputs { early: Bool, reason: Text }
  step revised = revise(initial: { n: 0 }, max_iterations: 2, on_exhaust: ACTION) state {
    branch in.early {
      true => { break { n: 7 } }
      else => { continue { n: state.n + 1 } }
    }
  }
  outputs { result: revised.n }
}
"#;
    for (action, status, detail) in [
        ("emit_state", "succeeded", None),
        ("cancel", "cancelled", Some("revise exhausted")),
        ("escalate", "escalated", Some("revise exhausted")),
        ("cancel(in.reason)", "cancelled", Some("fixture reason")),
        ("escalate(in.reason)", "escalated", Some("fixture reason")),
    ] {
        std::fs::write(root.join("revise.afl"), source.replace("ACTION", action)).unwrap();
        let compilation: Value =
            serde_json::from_str(&success(lang(root, &["compile", "revise.afl"]))).unwrap();
        valid(&validator("afl-compilation-v4.json"), &compilation);
        for early in [false, true] {
            let (status, outputs, detail) = if early {
                ("succeeded", json!({"result": 7}), None)
            } else if status == "succeeded" {
                (status, json!({"result": 2}), None)
            } else {
                (status, json!({}), detail)
            };
            let mut suite = simulated_call_suite(
                "revise.afl",
                json!({}),
                json!({"status": status, "outputs": outputs}),
            );
            suite["cases"][0]["inputs"] = json!({"early": early, "reason": "fixture reason"});
            std::fs::write(root.join("revise.afl.sim.json"), suite.to_string()).unwrap();
            let report: Value =
                serde_json::from_str(&success(lang(root, &["test", "revise.afl", "--json"])))
                    .unwrap();
            let case = &report["suites"][0]["cases"][0];
            assert_eq!(case["status"], status, "{action}");
            assert_eq!(case["detail"], json!(detail), "{action}");
            assert_eq!(case["outputs"], outputs, "{action}");
        }
    }
    std::fs::write(root.join("revise.afl"), source.replace("ACTION", "retry")).unwrap();
    refuses(lang(root, &["compile", "revise.afl"]), 1, "E0305");
    let bare_require = source
        .replace("ACTION", "emit_state")
        .replace("  outputs", "  require in.early else cancel\n  outputs");
    std::fs::write(root.join("revise.afl"), bare_require).unwrap();
    let output = lang(root, &["compile", "revise.afl", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    assert!(out(&output).contains("expected '('"), "{}", out(&output));
}

#[test]
fn for_each_without_yield_runs_steps_and_returns_empty_list() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow optional_yield {
  inputs { items: List<Text> }
  limits { max_wall: 20ms, max_active_wall: 20ms }
  step actions = for_each item in in.items with (max_items: 2) {
    step ping = call notify.send@1(recipient: policy.owners, message: item, timeout: 10ms)
  }
  step mapped = for_each item in in.items with (max_items: 2) {
    yield item
  }
  step counted = for item in in.items acc count: Int = 0 with (max_items: 2) {
    emit count + 1
  }
  outputs { actions: actions, mapped: mapped, counted: counted }
}
"#;
    std::fs::write(root.join("items.afl"), source).unwrap();
    let compilation: Value =
        serde_json::from_str(&success(lang(root, &["compile", "items.afl"]))).unwrap();
    valid(&validator("afl-compilation-v4.json"), &compilation);
    assert_eq!(
        compilation["ir"]["outputs"][0]["value"]["ty"],
        json!({"kind": "list", "value": {"kind": "empty"}})
    );
    for (items, mocks, count) in [
        (json!([]), json!({}), 0),
        (
            json!(["second", "first"]),
            json!({
                "actions@0#second/ping": {"latency_ms": 3, "expect_input": {"message": "second"}},
                "actions@1#first/ping": {"latency_ms": 4, "expect_input": {"message": "first"}}
            }),
            2,
        ),
    ] {
        let outputs = json!({"actions": [], "mapped": items, "counted": count});
        let mut suite = simulated_call_suite(
            "items.afl",
            mocks,
            json!({"status": "succeeded", "outputs": outputs}),
        );
        suite["trust"]["owners"]["owners"] = json!(["principal:tester"]);
        suite["cases"][0]["inputs"] = json!({"items": items});
        std::fs::write(root.join("items.afl.sim.json"), suite.to_string()).unwrap();
        let report: Value =
            serde_json::from_str(&success(lang(root, &["test", "items.afl", "--json"]))).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["outputs"], outputs);
        assert_eq!(case["counts"]["effect_calls"], count);
        assert_eq!(case["boot_ms"], if count == 0 { 0 } else { 7 });
    }
}

#[test]
fn for_each_parallel_honors_capacity_and_joins_before_followup() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (capacity, starts, finishes, join) in [
        (1, [0, 8, 11], [8, 11, 15], 15),
        (2, [0, 0, 3], [8, 3, 7], 8),
    ] {
        let source = format!(
            r#"afl 1
import "@std/notify@1" as notify
workflow bounded_parallel {{
  limits {{ max_wall: 40ms, max_active_wall: 40ms }}
  let items = ["slow", "fast", "third"]
  step actions = for_each item in items with (max_items: 3, parallel: {capacity}) {{
    step ping = call notify.send@1(recipient: policy.owners, message: item, timeout: 10ms)
    yield item
  }}
  step done = call notify.send@1(recipient: policy.owners, message: "done", timeout: 10ms)
  outputs {{ ordered: actions }}
}}
"#,
        );
        std::fs::write(root.join("parallel.afl"), source.replace("40ms", "39ms")).unwrap();
        refuses(lang(root, &["compile", "parallel.afl"]), 1, "E0701");
        std::fs::write(root.join("parallel.afl"), source).unwrap();
        let outputs = json!({"ordered": ["slow", "fast", "third"]});
        let mut suite = simulated_call_suite(
            "parallel.afl",
            json!({
                "actions@0#slow/ping": {"latency_ms": 8},
                "actions@1#fast/ping": {"latency_ms": 3},
                "actions@2#third/ping": {"latency_ms": 4},
                "done": {"latency_ms": 2}
            }),
            json!({"status": "succeeded", "outputs": outputs}),
        );
        suite["trust"]["owners"]["owners"] = json!(["principal:tester"]);
        std::fs::write(root.join("parallel.afl.sim.json"), suite.to_string()).unwrap();
        let args = ["test", "parallel.afl", "--json", "--seed", "3..3"];
        let raw = success(lang(root, &args));
        assert_eq!(raw, success(lang(root, &args)));
        let report: Value = serde_json::from_str(&raw).unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["outputs"], outputs);
        assert_eq!(case["counts"]["effect_calls"], 4);
        assert_eq!(case["boot_ms"], join + 2);
        assert_eq!(case["active_ms"], join + 2);
        let events = case["events"].as_array().unwrap();
        let event_time = |step: &str, kind: &str| {
            events
                .iter()
                .find(|event| event["step"] == step && event["kind"] == kind)
                .unwrap()["boot_ms"]
                .as_u64()
                .unwrap()
        };
        for (index, item) in ["slow", "fast", "third"].iter().enumerate() {
            let step = format!("actions@{index}#{item}/ping");
            assert_eq!(event_time(&step, "call_started"), starts[index]);
            assert_eq!(event_time(&step, "call_completed"), finishes[index]);
        }
        assert_eq!(event_time("done", "call_started"), join);
        assert_eq!(event_time("done", "call_completed"), join + 2);
    }
}

#[test]
fn for_each_sibling_completes_before_an_earlier_item_fails() {
    for_each_failure_trace(
        &["first", "second"],
        8,
        3,
        &[
            ("actions@0#first/ping", "call_started", 0),
            ("actions@1#second/ping", "call_started", 0),
            ("actions@1#second/ping", "call_completed", 3),
            ("actions@0#first/ping", "call_failed", 8),
        ],
    );
}

#[test]
fn for_each_failure_joins_in_flight_sibling_and_skips_queued_item() {
    for_each_failure_trace(
        &["first", "second", "queued"],
        3,
        8,
        &[
            ("actions@0#first/ping", "call_started", 0),
            ("actions@1#second/ping", "call_started", 0),
            ("actions@0#first/ping", "call_failed", 3),
            ("actions@1#second/ping", "call_completed", 8),
        ],
    );
    for_each_failure_trace(
        &["first", "second", "queued"],
        8,
        8,
        &[
            ("actions@0#first/ping", "call_started", 0),
            ("actions@1#second/ping", "call_started", 0),
            ("actions@0#first/ping", "call_failed", 8),
            ("actions@1#second/ping", "call_completed", 8),
        ],
    );
}

type CallEvent<'a> = (&'a str, &'a str, u64);

fn call_events(case: &Value) -> Vec<CallEvent<'_>> {
    case["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            (
                event["step"].as_str().unwrap(),
                event["kind"].as_str().unwrap(),
                event["boot_ms"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn for_each_failure_trace(items: &[&str], failure: u64, sibling: u64, trace: &[CallEvent<'_>]) {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow item_failure {
  inputs { items: List<Text> }
  limits { max_wall: 60ms, max_active_wall: 60ms }
  step actions = for_each item in in.items with (max_items: 3, parallel: 2) {
    cleanup(on: always) {
      step done = call notify.send@1(recipient: policy.owners, message: item, timeout: 10ms)
    }
    step ping = call notify.send@1(recipient: policy.owners, message: item, timeout: 10ms)
    yield item
  }
  outputs { ordered: actions }
}
"#;
    std::fs::write(root.join("failure.afl"), source).unwrap();
    let mut suite = simulated_call_suite(
        "failure.afl",
        json!({
            "actions@0#first/ping": {"latency_ms": failure, "error": "non_retryable"},
            "actions@1#second/ping": {"latency_ms": sibling},
            "actions@0#first/done": {"latency_ms": 1, "expect_input": {"message": "first"}},
            "actions@1#second/done": {"latency_ms": 1, "expect_input": {"message": "second"}}
        }),
        json!({"status": "failed", "error_code": "non_retryable"}),
    );
    suite["cases"][0]["inputs"]["items"] = json!(items);
    suite["trust"]["owners"]["owners"] = json!(["principal:tester"]);
    std::fs::write(root.join("failure.afl.sim.json"), suite.to_string()).unwrap();
    let args = ["test", "failure.afl", "--json", "--seed", "3..3"];
    let report: Value = serde_json::from_str(&success(lang(root, &args))).unwrap();
    valid(&validator("afl-sim-test-report-v2.json"), &report);
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(
        case["detail"],
        "actions@0#first/ping: mock returned an error"
    );
    assert_eq!(case["outputs"], json!({}));
    assert_eq!(case["failures"], json!([]));
    assert_eq!(case["counts"]["effect_calls"], 4);
    assert_eq!(case["boot_ms"], 10);
    assert_eq!(case["active_ms"], 10);
    let mut expected = trace.to_vec();
    expected.extend([
        ("actions@1#second/done", "call_started", 8),
        ("actions@1#second/done", "call_completed", 9),
        ("actions@0#first/done", "call_started", 9),
        ("actions@0#first/done", "call_completed", 10),
    ]);
    assert_eq!(call_events(case), expected);
}

#[test]
fn for_each_budget_hook_fires_when_the_later_item_settles_first() {
    for_each_budget_trace(
        [8, 3],
        "actions@1#second/charged",
        "actions@0#first/charged",
    );
}

#[test]
fn for_each_budget_hook_fires_when_the_earlier_item_settles_first_or_ties() {
    for_each_budget_trace(
        [3, 8],
        "actions@0#first/charged",
        "actions@1#second/charged",
    );
    for_each_budget_trace(
        [3, 3],
        "actions@0#first/charged",
        "actions@1#second/charged",
    );
}

fn for_each_budget_trace(latencies: [u64; 2], first: &str, second: &str) {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow paid_items {
  limits { max_wall: 21ms, max_active_wall: 21ms, max_cost_usd: 6 }
  hook spend on_budget_threshold(percent >= 40) for paid_items {
    step log = call notify.send@1(recipient: policy.owners, message: "threshold", timeout: 1ms)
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
  let items = ["first", "second"]
  step actions = for_each item in items with (max_items: 2, parallel: 2) {
    step charged = agent.run(agent: worker, context: ctx)
    yield item
  }
  outputs { ordered: actions }
}
"#;
    std::fs::write(root.join("paid.afl"), source).unwrap();
    std::fs::write(
        root.join("env.toml"),
        format!("{OFFLINE_ENV}{}", provider_pin("synthetic", "3")),
    )
    .unwrap();
    let mut suite = simulated_call_suite(
        "paid.afl",
        json!({
            "actions@0#first/charged": {"blockers": 0, "summary": "fixture", "latency_ms": latencies[0]},
            "actions@1#second/charged": {"blockers": 0, "summary": "fixture", "latency_ms": latencies[1]},
            "spend/log": {"latency_ms": 1}
        }),
        json!({"status": "succeeded", "outputs": {"ordered": ["first", "second"]}}),
    );
    suite["trust"]["owners"]["owners"] = json!(["principal:tester"]);
    std::fs::write(root.join("paid.afl.sim.json"), suite.to_string()).unwrap();
    let args = [
        "test",
        "paid.afl",
        "--json",
        "--env",
        "env.toml",
        "--require-verified-budget",
    ];
    let output = success(lang(root, &args));
    assert_eq!(output, success(lang(root, &args)));
    let report: Value = serde_json::from_str(&output).unwrap();
    valid(&validator("afl-sim-test-report-v2.json"), &report);
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(
        case["cost"],
        json!({
            "paid_budget_verified": true,
            "settled_ceiling_usd": "6",
            "outstanding_ceiling_usd": "0"
        })
    );
    assert_eq!(case["counts"]["agent_attempts"], 2);
    assert_eq!(case["counts"]["effect_calls"], 3);
    let mut expected = vec![
        ("actions@0#first/charged", "call_started", 0),
        ("actions@1#second/charged", "call_started", 0),
        ("spend/log", "call_started", 3),
        ("spend/log", "call_completed", 4),
        (first, "call_completed", 4),
        (second, "call_completed", latencies[0].max(latencies[1])),
    ];
    // The tied sibling finishes while the threshold hook is still in flight.
    if latencies[0] == latencies[1] {
        expected[3..].rotate_right(1);
    }
    assert_eq!(call_events(case), expected);
    assert_eq!(case["boot_ms"], latencies[0].max(latencies[1]).max(4));
}

#[test]
fn decision_requested_hook_spends_its_bound_each_iteration() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow decision_hooks {
  limits { max_active_wall: 10ms, max_wall: 20ms }
  hook requested on_decision_requested(target: vote) for decision_hooks {
    step ping = call notify.send@1(recipient: policy.owners, message: "requested", timeout: 2ms)
  }
  step looped = revise(initial: { x: 0 }, max_iterations: 2, on_exhaust: emit_state) state {
    step vote = decide(choice: ["approve"], authorized_choices: ["approve"], quorum: 1 of policy.owners, expires: 3ms)
    continue { x: 0 }
  }
}
"#;
    let path = root.join("decisions.afl");
    std::fs::write(&path, source.replace("10ms", "2ms")).unwrap();
    refuses(lang(root, &["compile", "decisions.afl"]), 1, "E0701");
    std::fs::write(&path, source).unwrap();
    let compilation: Value =
        serde_json::from_str(&success(lang(root, &["compile", "decisions.afl"]))).unwrap();
    let limits = compilation["ir"]["opcodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["path"] == "$limits")
        .unwrap();
    assert!(limits["operands"]["bound"]["active_ms"].as_u64().unwrap() >= 4);
    let mut suite = simulated_call_suite(
        "decisions.afl",
        json!({
            "requested/ping": {"latency_ms": 2},
            "looped@*/vote": {"decision": "approve", "signers": ["principal:owner"]}
        }),
        json!({"status": "succeeded"}),
    );
    suite["trust"]["owners"]["owners"] = json!(["principal:owner"]);
    std::fs::write(root.join("decisions.afl.sim.json"), suite.to_string()).unwrap();
    let report: Value =
        serde_json::from_str(&success(lang(root, &["test", "decisions.afl", "--json"]))).unwrap();
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(case["counts"]["effect_calls"], 2);
    assert_eq!(case["active_ms"], 4);
}

#[test]
fn item_loop_continuation_and_accumulator_have_separate_trust() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let source = format!(
        r#"afl 1
import "@af/git@1" as git
workflow item_loops {{
  inputs {{ other: Int, keep: Bool }}
  limits {{ max_active_wall: 100ms, max_wall: 100ms }}
  let items = [1, 2]
  step mapped = for_each item in items with (max_items: 2) {{
    step tag = call git.tag@1(repo: "example/test-only", sha: "{sha}", timeout: 1ms)
    yield item
  }}
  step summed = for item in items acc sum: Int = 0 with (max_items: 2) {{
    require sum >= 0 else cancel("negative")
    step tag = call git.tag@1(repo: "example/test-only", sha: "{sha}", timeout: 1ms)
    emit sum + item
  }}
  outputs {{ mapped: mapped, summed: summed }}
}}
"#,
    );
    let path = root.join("items.afl");
    for invalid in [
        source.replace(
            "yield item",
            "require in.keep else cancel(\"stop\")\n    yield item",
        ),
        source.replace("emit sum + item", "emit in.other"),
    ] {
        std::fs::write(&path, invalid).unwrap();
        refuses(lang(root, &["compile", "items.afl"]), 1, "E0401");
    }
    std::fs::write(&path, source).unwrap();
    success(lang(root, &["compile", "items.afl"]));
    let response = json!({"commit_sha": format!("sha1:{sha}"), "latency_ms": 1});
    let mut suite = simulated_call_suite(
        "items.afl",
        json!({"mapped@*/tag": response, "summed@*/tag": response}),
        json!({"status": "succeeded", "outputs": {"mapped": [1, 2], "summed": 3}}),
    );
    suite["cases"][0]["inputs"] = json!({"other": 9, "keep": true});
    std::fs::write(root.join("items.afl.sim.json"), suite.to_string()).unwrap();
    let report: Value =
        serde_json::from_str(&success(lang(root, &["test", "items.afl", "--json"]))).unwrap();
    let case = &report["suites"][0]["cases"][0];
    assert_eq!(case["counts"]["remote_mutations"], 4);
}

#[test]
fn optional_arms_spend_retry_and_backoff_only_within_grace() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let call = r#"git.fetch_pr@1(repo: "test/local", pr_number: 1, head_sha: "sha1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", timeout: 10ms, retries: 2, retry_backoff: 5ms)"#;
    for nested in [false, true] {
        for (grace, elapsed, attempts, backoffs) in [(25, 19, 3, 2), (6, 6, 1, 1), (9, 9, 2, 1)] {
            let arm = if nested { "read_nested()" } else { call };
            let source = format!(
                r#"afl 1
import "@af/git@1" as git
subflow read_nested() -> Int {{
  limits {{ max_active_wall: 50ms, max_wall: 50ms }}
  step fetch = call {call}
  emit 1
}}
workflow optional_retry {{
  limits {{ max_active_wall: 100ms, max_wall: 100ms }}
  step panel = parallel(max_concurrency: 1, fail_fast: false) {{
    read: optional(grace: {grace}ms) call {arm}
  }}
}}
"#
            );
            std::fs::write(root.join("retry.afl"), source).unwrap();
            let selector = if nested {
                "panel/read/fetch"
            } else {
                "panel/read"
            };
            let suite = simulated_call_suite(
                "retry.afl",
                json!({ (selector): {"latency_ms": 3, "error": "transient"} }),
                json!({"status":"succeeded"}),
            );
            std::fs::write(root.join("retry.afl.sim.json"), suite.to_string()).unwrap();
            let report: Value =
                serde_json::from_str(&success(lang(root, &["test", "retry.afl", "--json"])))
                    .unwrap();
            let case = &report["suites"][0]["cases"][0];
            assert_eq!(case["boot_ms"], elapsed);
            assert_eq!(case["active_ms"], elapsed);
            assert_eq!(case["counts"]["effect_calls"], attempts);
            assert_eq!(
                case["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|event| event["kind"] == "retry_backoff")
                    .count(),
                backoffs,
            );
        }
    }
}

#[test]
fn budget_pause_requires_quorum_expiry_and_conservative_wall() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = |wall, properties| {
        format!(
            r#"afl 1
workflow spend {{
  limits {{
    max_active_wall: 20ms
    max_wall: {wall}ms
    max_cost_usd: 5
    on_budget_threshold: {{ action: pause_for_decide, percent: 40, {properties} }}
  }}
  agent worker {{
    provider: env.synthetic
    timeout: 10ms
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx {{ max_tokens: 100, on_overflow: fail }}
  step first = agent.run(agent: worker, context: ctx)
  step second = agent.run(agent: worker, context: ctx)
}}
"#
        )
    };
    let threshold = "quorum: 2 of policy.owners, expires: 7ms";
    let compile = |wall, props| {
        std::fs::write(root.join("budget.afl"), source(wall, props)).unwrap();
        lang(root, &["compile", "budget.afl", "--json"])
    };

    for (wall, props, code) in [
        (27, "expires: 7ms", "E0503"),
        (27, "quorum: 2 of policy.owners", "E0702"),
        (27, "quorum: 0 of policy.owners, expires: 7ms", "E0503"),
        (27, "quorum: 2 of policy.etl_sources, expires: 7ms", "E0406"),
        (27, "quorum: 2 of policy.owners, expires: 0ms", "E0702"),
        (26, threshold, "E0701"),
        (
            33,
            "quorum: 2 of policy.owners, expires: 7ms, max_pauses: 2",
            "E0701",
        ),
        (
            100,
            "quorum: 2 of policy.owners, expires: 7ms, max_pauses: 0",
            "E0701",
        ),
    ] {
        let output = compile(wall, props);
        assert_eq!(output.status.code(), Some(1), "{}", out(&output));
        let report: Value = serde_json::from_str(&out(&output)).unwrap();
        assert_eq!(report["diagnostics"][0]["code"], code, "{props}");
    }
    let two_pauses = compile(
        34,
        "quorum: 2 of policy.owners, expires: 7ms, max_pauses: 2",
    );
    let compiled: Value = serde_json::from_str(&success(two_pauses)).unwrap();
    valid(&validator("afl-compilation-v4.json"), &compiled);
    let limits = compiled["ir"]["opcodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["op"] == "limits")
        .unwrap();
    assert_eq!(limits["operands"]["bound"]["wait_ms"], 14);

    success(compile(27, threshold));
    let owners = [(
        "owners".to_owned(),
        ["principal:approver".to_owned()].into(),
    )]
    .into();
    assert!(
        afl_ir::compile_with_owners("budget.afl", &source(27, threshold), Some(&owners)).is_err()
    );

    for (price, signers, latency, status, elapsed, active, error) in [
        (
            "2",
            vec!["principal:alice", "principal:bob"],
            3,
            "succeeded",
            5,
            2,
            None,
        ),
        (
            "2",
            vec!["principal:alice", "principal:alice"],
            3,
            "cancelled",
            8,
            1,
            None,
        ),
        (
            "2",
            vec!["principal:alice", "principal:bob"],
            7,
            "cancelled",
            8,
            1,
            None,
        ),
        (
            "3",
            vec!["principal:alice", "principal:bob"],
            3,
            "failed",
            4,
            1,
            Some("E0701"),
        ),
    ] {
        std::fs::write(
            root.join("env.toml"),
            format!("{OFFLINE_ENV}{}", provider_pin("synthetic", price)),
        )
        .unwrap();
        let response = json!({"blockers": 0, "summary": "fixture", "latency_ms": 1});
        let mut mocks = json!({
            "first": response,
            "budget_pause@0": {"decision": "resume_within_cap", "signers": signers, "latency_ms": latency}
        });
        if status != "cancelled" {
            mocks["second"] = response;
        }
        let mut suite = simulated_call_suite("budget.afl", mocks, json!({"status": status}));
        if let Some(code) = error {
            suite["cases"][0]["expect"]["error_code"] = json!(code);
        }
        suite["trust"]["owners"]["owners"] = json!(["principal:alice", "principal:bob"]);
        std::fs::write(root.join("budget.afl.sim.json"), suite.to_string()).unwrap();
        let report: Value = serde_json::from_str(&success(lang(
            root,
            &["test", "budget.afl", "--env", "env.toml", "--json"],
        )))
        .unwrap();
        let case = &report["suites"][0]["cases"][0];
        assert_eq!(case["boot_ms"], elapsed);
        assert_eq!(case["active_ms"], active);
        assert_eq!(case["counts"]["agent_attempts"], active);
    }
}

#[cfg(unix)]
#[path = "lang_publication.rs"]
mod publication;
