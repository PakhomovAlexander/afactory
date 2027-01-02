#[path = "lang_cli/tool_cases.rs"]
mod tool_cases;

#[path = "lang_cli/trust_cases.rs"]
mod trust_cases;

use crate::schemas;
use trust_cases::{QUICKSTART, TrustFixture, refuses, rehash_ir, simulated_call_suite, success};

use crate::common::{af, err, out, sha256_hex};
use crate::schemas::{valid, validator};
use serde_json::Value;
use std::path::PathBuf;

const MISSING: &str = include_str!("../../../afl-ir/tests/fixtures/missing-authorized-choices.afl");

#[test]
fn shipped_domain_effects_match_compiler_and_reference_manifest() {
    use af_connector::domain_packs::{ExecutionMode, catalog};
    use af_connector::protocol::EffectClass;

    let manifest: toml::Table = toml::from_str(include_str!(
        "../../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/afl-ext.toml"
    ))
    .unwrap();
    assert_eq!(manifest["schema"].as_str(), Some("afl-ext/1"));
    assert_eq!(manifest["id"].as_str(), Some("@ext/issue_sync_ref"));
    let schemas = [
        (
            "schemas/fetch_status_in.json",
            include_str!(
                "../../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/fetch_status_in.json"
            ),
        ),
        (
            "schemas/fetch_status_out.json",
            include_str!(
                "../../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/fetch_status_out.json"
            ),
        ),
        (
            "schemas/sync_issue_in.json",
            include_str!(
                "../../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/sync_issue_in.json"
            ),
        ),
        (
            "schemas/sync_issue_out.json",
            include_str!(
                "../../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/sync_issue_out.json"
            ),
        ),
    ];
    let manifest_ops = manifest["ops"].as_table().unwrap();
    let mut reference_ops = std::collections::BTreeSet::new();
    for spec in catalog() {
        let id = spec.id();
        let operation = spec.to_operation().unwrap();
        let effect = operation.descriptor().effect_class;
        let compiler = afl_ir::trust::effect_class(&id)
            .unwrap_or_else(|| panic!("missing compiler effect for {id}"));
        let serialized = serde_json::to_value(effect).unwrap();
        assert_eq!(serialized, serde_json::to_value(compiler).unwrap(), "{id}");
        assert_eq!(
            spec.reconcilable,
            effect == EffectClass::ReconcilableMutation,
            "{id}"
        );
        assert_eq!(spec.reconcilable, afl_ir::is_remote_mutation(&id), "{id}");
        if spec.package == "@ext/issue_sync_ref@1" {
            let declared = &manifest_ops[spec.name];
            assert_eq!(
                declared["effect_class"].as_str(),
                serialized.as_str(),
                "{id}"
            );
            assert_eq!(spec.execution_mode, ExecutionMode::Active, "{id}");
            assert_eq!(declared["execution_mode"].as_str(), Some("active"), "{id}");
            for (field, expected) in [
                ("input_schema", spec.input_schema),
                ("output_schema", spec.output_schema),
            ] {
                let path = declared[field].as_str().unwrap();
                let (_, schema) = schemas.iter().find(|(name, _)| *name == path).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(schema).unwrap(),
                    expected,
                    "{id} {path}"
                );
            }
            reference_ops.insert(spec.name);
        }
    }
    assert_eq!(
        reference_ops,
        manifest_ops.keys().map(String::as_str).collect()
    );
}

#[test]
fn frozen_workflows_reach_the_public_stage_one_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let diagnostics = validator("afl-diagnostics-v1.json");
    let compilation = validator("afl-compilation-v8.json");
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
            true,
        ),
        (
            "parquet-etl",
            include_str!("../../../afl-lang/tests/fixtures/parquet-etl.afl"),
            false,
        ),
        (
            "podcast-episode",
            include_str!("../../../afl-lang/tests/fixtures/podcast-episode.afl"),
            true,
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
  inputs { shards: ManifestRef<Text> }
  step batch = for_batch shard in in.shards with (batch_size: 1) { yield shard }
}
"#;
    let timeout_hook = r#"afl 1
import "@ext/sample@1" as sample
workflow stage_one {
  hook later on_timeout() for stage_one { let x = 1 }
}
"#;
    let file = root.join("stage.afl");
    let lock = root.join("afl.lock");
    let env = root.join("env.toml");
    let verbs = ["check", "validate", "compile"];
    let diagnostics_schema = validator("afl-diagnostics-v1.json");
    let compilation_schema = validator("afl-compilation-v8.json");
    let error_schema = validator("error-v2.json");
    let verify = |verb, extra: &[&str]| {
        let mut args = vec![verb, "stage.afl", "--json"];
        args.extend_from_slice(extra);
        lang(root, &args)
    };
    let deferred = |output: std::process::Output| {
        assert_eq!(output.status.code(), Some(1), "{}", out(&output));
        let diagnostics: Value = serde_json::from_slice(&output.stdout).unwrap();
        valid(&diagnostics_schema, &diagnostics);
        assert_eq!(diagnostics["schema"], "afl/diagnostics@1");
        assert_eq!(diagnostics["diagnostics"][0]["code"], "E0901");
        diagnostics
    };
    let refused = |output: std::process::Output, message: &str| {
        assert_eq!(output.status.code(), Some(3), "{}", out(&output));
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        valid(&error_schema, &error);
        assert_eq!(error["schema"], "af/error@2");
        assert!(out(&output).contains(message), "{}", out(&output));
    };

    let control = "afl 1\nimport \"@ext/sample@1\" as sample\nworkflow stage_one {}\n";
    for supported_source in [control, timeout_hook] {
        std::fs::write(&file, supported_source).unwrap();
        for verb in verbs {
            refused(verify(verb, &[]), "packages/sample/1/afl-package.toml");
        }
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
    std::fs::write(&file, timeout_hook).unwrap();
    for verb in verbs {
        refused(verify(verb, &[]), "cannot read afl.lock");
    }
    success(lang(root, &["pkg", "lock", "stage.afl"]));
    for verb in verbs {
        let document: Value = serde_json::from_str(&success(verify(verb, &[]))).unwrap();
        if verb == "compile" {
            valid(&compilation_schema, &document);
        } else {
            valid(&diagnostics_schema, &document);
            assert_eq!(document["diagnostics"], serde_json::json!([]));
        }
    }

    std::fs::write(&file, source).unwrap();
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
    let schema = validator("afl-sim-suite-v2.json");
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

    let v2 = validator("afl-sim-suite-v2.json");
    let mut suite = simulated_call_suite("fixture.afl", json!({}), json!({"status": "succeeded"}));
    valid(&v2, &suite);
    afl_sim::Suite::parse(&suite.to_string()).unwrap();

    // ADR-0145 Clause 2: retired afl/sim-suite@1 fails closed in both schema and reader.
    let mut legacy = suite.clone();
    legacy["schema"] = json!("afl/sim-suite@1");
    assert!(!v2.is_valid(&legacy));
    assert!(afl_sim::Suite::parse(&legacy.to_string()).is_err());

    suite["cases"][0]["cumulative_diff_proofs"] = Value::Null;
    assert!(!v2.is_valid(&suite));
    assert!(afl_sim::Suite::parse(&suite.to_string()).is_err());
    suite["cases"][0]["cumulative_diff_proofs"] = json!({});
    valid(&v2, &suite);
    afl_sim::Suite::parse(&suite.to_string()).unwrap();

    suite["schema"] = json!("afl/sim-suite@3");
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
        ("af lang tools", None),
        ("af lang tools list", Some(json!([]))),
        ("af lang tools inspect", Some(json!([]))),
        ("af lang tools plan", Some(json!([]))),
        ("af lang dev", Some(json!([]))),
        ("af lang explain", Some(json!([]))),
        ("af lang help", Some(json!([]))),
        (
            "af lang trust-dev-init",
            Some(json!([{"state": "files", "when": null}])),
        ),
        ("af lang trust-preimage", Some(json!([]))),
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
        (
            "af lang run",
            Some(json!([
                {"state": "store", "when": null},
                {"state": "machine", "when": null},
                {"state": "files", "when": "--out"}
            ])),
        ),
        ("af lang trace", Some(json!([]))),
        ("af lang provider-info", Some(json!([]))),
        ("af lang doctor", Some(json!([]))),
        ("af lang status", Some(json!([]))),
        ("af lang wait", Some(json!([]))),
        ("af lang watch", Some(json!([]))),
        (
            "af lang decide",
            Some(json!([{"state": "store", "when": "--choice"}])),
        ),
        (
            "af lang resume",
            Some(json!([{"state": "store", "when": null}])),
        ),
        ("af lang artifact", None),
        ("af lang artifact list", Some(json!([]))),
        (
            "af lang artifact export",
            Some(json!([{"state": "files", "when": "--out path other than -"}])),
        ),
        (
            "af lang restart",
            Some(json!([{"state": "store", "when": null}])),
        ),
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
        (
            "af lang worker",
            Some(json!([{"state": "files", "when": null}])),
        ),
    ];
    let commands = document["commands"].as_array().unwrap();
    assert_eq!(commands.len(), expected.len());
    for (command, (name, writes)) in commands.iter().zip(expected) {
        assert_eq!(command["command"], name);
        assert_eq!(command["runnable"], writes.is_some());
        let tokens = if name == "af lang run" {
            "charges"
        } else {
            "free"
        };
        let human = if matches!(name, "af lang open-pr" | "af lang merge") {
            json!([{"need": "approval", "when": null}])
        } else if name == "af lang run" {
            json!([{"need": "terminal", "when": "--approve-once"}])
        } else {
            json!([])
        };
        let effects = writes.map_or(Value::Null, |writes| {
            json!({"tokens": tokens, "charges_when": null, "writes": writes, "human": human})
        });
        assert_eq!(command["effects"], effects, "{name}");
    }
    let tools = help(&["help", "lang", "tools", "--json"]);
    assert_eq!(tools["scope"], "af lang tools");
    assert_eq!(
        tools["commands"][0]["subcommands"],
        json!(["list", "inspect", "plan"])
    );
    for (index, name, field, required, takes_value) in [
        (1, "locked", "long", true, false),
        (2, "operation", "name", true, true),
        (3, "file", "name", true, true),
        (3, "env", "long", false, true),
        (3, "migration-preview", "long", false, true),
    ] {
        let value = if field == "long" {
            format!("--{name}")
        } else {
            name.to_owned()
        };
        let arg = tools["commands"][index]["arguments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|argument| argument[field] == value)
            .unwrap_or_else(|| panic!("missing tool argument {name}"));
        assert_eq!(arg["required"], required, "{name}");
        assert_eq!(arg["takes_value"], takes_value, "{name}");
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
    valid(&validator("afl-compilation-v8.json"), &compile);
    valid(&validator("afl-ir-v7.json"), &compile["ir"]);
    valid(&validator("afl-sourcemap-v1.json"), &compile["source_map"]);
    assert_eq!(compile["ir"]["schema"], "afl/ir@7");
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

fn assert_workflow_lock_reproduces(root: &std::path::Path, source: &str) {
    let lock = root.join(source).with_file_name("afl.lock");
    let committed = std::fs::read(&lock).unwrap();
    success(run_in_offline_directory(root, &["pkg", "lock", source]));
    assert!(
        std::fs::read(lock).unwrap() == committed,
        "{source}: shipped afl.lock differs from the candidate compiler's output"
    );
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
    valid(&validator("afl-sim-suite-v2.json"), &suite);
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
            "@af/bench@1",
            "@af/calendar@1",
            "@af/git@1",
            "@af/github@2",
            "@af/ledger@1",
            "@af/media@1",
            "@af/podcast@1",
            "@af/release@1",
            "@af/report@1",
            "@af/review@1",
            "@af/workspace@1",
            "@ext/issue_sync_ref@1",
            "@std/agent@1",
            "@std/exec@1",
            "@std/fs@1",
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
    let unsigned = lang(
        root,
        &["check", "quick.afl", "--trust", "afl-trust.example.toml"],
    );
    if owner_anchor_available() {
        refuses(unsigned, 3, "machine admission policy");
    } else {
        refuses(unsigned, 3, "missing trust signatures in root_signatures");
    }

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
        QUICKSTART
            .strip_prefix("afl 1\ntool_contract \"afl.tools/1\"\n")
            .unwrap()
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
    let schema = validator("afl-compilation-v8.json");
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
        "afl/compilation@4",
        "afl/compilation@5",
        "afl/compilation@6",
        "afl/compilation@7",
    ] {
        let mut old = compiled.clone();
        old["schema"] = legacy.into();
        assert!(!schema.is_valid(&old));
        write_portable(&old);
        for verb in ["check", "validate"] {
            refuses(
                lang(portable.path(), &[verb, "quick.ir.json"]),
                1,
                "expected afl/compilation@8",
            );
        }
    }
    let mut mixed = compiled.clone();
    mixed["ir"]["schema"] = serde_json::json!("afl/ir@2");
    assert!(!schema.is_valid(&mixed));
    write_portable(&mixed);
    for verb in ["check", "validate"] {
        refuses(
            lang(portable.path(), &[verb, "quick.ir.json"]),
            1,
            "expected afl/ir@7",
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
        "target_branch: git.Branch\n    org_ns: Text\n    max_research_experiments: Int<1..6>"
    );
    for (file, source) in [
        ("dev.afl", dev),
        ("research.afl", research),
        // The full research blueprint uses post-RC1 constructs. Compile its
        // exact declaration separately to exercise portable policy admission.
        (
            "research-policy.afl",
            &format!(
                "afl 1\nimport \"@af/git@1\" as git\nworkflow research_policy {{\n  policy {{\n{research_policy}  }}\n}}"
            ),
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
        success(supported);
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
fn design_astra_kimi_requires_two_challenges_on_the_same_draft() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = include_str!("../../../../.af/afl/design/astra-kimi/design.afl");
    let suite = include_str!("../../../../.af/afl/design/astra-kimi/design.afl.sim.json");
    let lock = include_str!("../../../../.af/afl/design/astra-kimi/afl.lock");
    let lock_document: Value = serde_json::from_str(lock).unwrap();
    valid(&validator("afl-lock-v1.json"), &lock_document);
    assert_eq!(
        lock_document["closure"]["source_digest"],
        afl_ir::source_digest(source)
    );
    valid(
        &validator("afl-sim-suite-v2.json"),
        &serde_json::from_str(suite).unwrap(),
    );
    std::fs::write(root.join("design.afl"), source).unwrap();
    std::fs::write(root.join("design.afl.sim.json"), suite).unwrap();
    std::fs::write(root.join("afl.lock"), lock).unwrap();
    success(run_in_offline_directory(root, &["check", "design.afl"]));
    assert_workflow_lock_reproduces(root, "design.afl");
    let report: Value = serde_json::from_str(&success(run_in_offline_directory(
        root,
        &["test", "--json", "design.afl"],
    )))
    .unwrap();
    assert_eq!(report["passed"], 3);
    assert_eq!(report["failed"], 0);
    let cases = report["suites"][0]["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for (case, (attempts, status)) in
        cases
            .iter()
            .zip([(4, "accepted"), (7, "accepted"), (6, "changes_requested")])
    {
        assert_eq!(case["counts"]["agent_attempts"], attempts, "{case}");
        assert_eq!(case["counts"]["remote_mutations"], 0, "{case}");
        assert_eq!(case["outputs"]["status"], status, "{case}");
    }
}

#[test]
fn performance_research_workflows_simulate_against_committed_locks() {
    macro_rules! workflow {
        ($name:literal) => {
            (
                concat!($name, ".afl"),
                include_str!(concat!(
                    "../../../../.af/afl/perf/",
                    $name,
                    "/",
                    $name,
                    ".afl"
                )),
                include_str!(concat!(
                    "../../../../.af/afl/perf/",
                    $name,
                    "/",
                    $name,
                    ".afl.sim.json"
                )),
                include_str!(concat!("../../../../.af/afl/perf/", $name, "/afl.lock")),
            )
        };
    }
    let suite_schema = validator("afl-sim-suite-v2.json");
    let lock_schema = validator("afl-lock-v1.json");
    for (name, program, suite, lock) in [
        workflow!("research-experiment-codex"),
        workflow!("research-kimi-codex"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let suite_document: Value = serde_json::from_str(suite).unwrap();
        valid(&suite_schema, &suite_document);
        valid(&lock_schema, &serde_json::from_str(lock).unwrap());
        assert_eq!(suite_document["mocks_mode"], "strict");
        std::fs::write(root.join(name), program).unwrap();
        std::fs::write(root.join(format!("{name}.sim.json")), suite).unwrap();
        std::fs::write(root.join("afl.lock"), lock).unwrap();

        success(run_in_offline_directory(root, &["check", name]));
        let report: Value = serde_json::from_str(&success(run_in_offline_directory(
            root,
            &["test", "--json", name],
        )))
        .unwrap();
        assert_eq!(
            report["passed"],
            suite_document["cases"].as_array().unwrap().len(),
            "{name}"
        );
        assert_eq!(report["failed"], 0, "{name}: {report}");
    }
}

#[test]
fn kimi_cli_review_loop_simulates_one_bounded_repair_and_disposes_worktrees() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = "kimi-cli-review-loop.afl";
    let environment = "afl.env.example.toml";
    let suite =
        include_str!("../../../../docs/design/afl-v1/scenarios/kimi-cli-review-loop.afl.sim.json");
    valid(
        &validator("afl-sim-suite-v2.json"),
        &serde_json::from_str(suite).unwrap(),
    );
    std::fs::write(
        root.join(source),
        include_str!("../../../../docs/design/afl-v1/scenarios/kimi-cli-review-loop.afl"),
    )
    .unwrap();
    std::fs::write(root.join("kimi-cli-review-loop.afl.sim.json"), suite).unwrap();
    std::fs::write(
        root.join(environment),
        include_str!("../../../../docs/design/afl-v1/scenarios/afl.env.example.toml"),
    )
    .unwrap();
    let report: Value = serde_json::from_str(&success(run_in_offline_directory(
        root,
        &["test", "--json", "--env", environment, source],
    )))
    .unwrap();
    assert_eq!(report["passed"], 3);
    assert_eq!(report["failed"], 0);
    let cases = report["suites"][0]["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for (case, (name, status, attempts, ceiling)) in cases.iter().zip([
        ("clean", "succeeded", 1, "1"),
        ("repaired", "succeeded", 3, "3"),
        ("exhausted", "cancelled", 3, "3"),
    ]) {
        assert_eq!(case["name"], name);
        assert_eq!(case["status"], status);
        assert_eq!(case["counts"]["agent_attempts"], attempts);
        assert_eq!(case["counts"]["remote_mutations"], 0);
        assert_eq!(case["cost"]["paid_budget_verified"], status == "succeeded");
        assert_eq!(case["cost"]["settled_ceiling_usd"], ceiling);
        assert_eq!(case["cost"]["outstanding_ceiling_usd"], "0");
        let final_event = case["events"].as_array().unwrap().last().unwrap();
        assert_eq!(final_event["step"], "release");
        assert_eq!(final_event["kind"], "call_completed");
    }
    assert_eq!(
        cases[2]["detail"],
        "Kimi CLI review loop exhausted its single repair"
    );
    assert_eq!(cases[2]["outputs"], serde_json::json!({}));
}

#[test]
fn targeted_repair_template_checks_compiles_and_simulates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = "targeted-repair.afl";
    let suite = include_str!("../../../../.af/afl/lib/targeted-repair.afl.sim.json");
    valid(
        &validator("afl-sim-suite-v2.json"),
        &serde_json::from_str(suite).unwrap(),
    );
    std::fs::write(
        root.join(source),
        include_str!("../../../../.af/afl/lib/targeted-repair.afl"),
    )
    .unwrap();
    std::fs::write(root.join("targeted-repair.afl.sim.json"), suite).unwrap();

    success(run_in_offline_directory(root, &["check", source]));
    let compilation = success(run_in_offline_directory(root, &["compile", source]));
    valid(
        &validator("afl-compilation-v8.json"),
        &serde_json::from_str(&compilation).unwrap(),
    );
    let report: Value = serde_json::from_str(&success(run_in_offline_directory(
        root,
        &["test", "--json", source],
    )))
    .unwrap();
    assert_eq!(report["passed"], 5);
    assert_eq!(report["failed"], 0);
    let cases = report["suites"][0]["cases"].as_array().unwrap();
    for (case, attempts) in cases.iter().zip([2, 4, 4, 3, 3]) {
        assert_eq!(case["counts"]["agent_attempts"], attempts, "{case}");
        assert_eq!(case["counts"]["remote_mutations"], 0, "{case}");
    }
}

// The workflow's package closure is rooted at the workflow directory, including
// when the CLI runs from a different workspace.
fn copy_triage_reference_package(root: &std::path::Path) {
    const PACKAGE: &str = "packages/issue_sync_ref/1";
    macro_rules! copy {
        ($file:literal) => {
            std::fs::write(
                root.join(PACKAGE).join($file),
                include_bytes!(concat!(
                    "../../../../.af/afl/backlog/triage/packages/issue_sync_ref/1/",
                    $file
                )),
            )
            .unwrap();
        };
    }
    std::fs::create_dir_all(root.join(PACKAGE).join("schemas")).unwrap();
    copy!("afl-package.toml");
    copy!("afl-ext.toml");
    copy!("schemas/fetch_status_in.json");
    copy!("schemas/fetch_status_out.json");
    copy!("schemas/sync_issue_in.json");
    copy!("schemas/sync_issue_out.json");
}

#[test]
fn backlog_triage_locks_the_reference_read_contract() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    copy_triage_reference_package(root);
    let reference =
        crate::common::workspace().join("docs/design/afl-v1/scenarios/ext/issue-sync-ref");
    let package = root.join("packages/issue_sync_ref/1");
    for path in [
        "afl-ext.toml",
        "schemas/fetch_status_in.json",
        "schemas/fetch_status_out.json",
        "schemas/sync_issue_in.json",
        "schemas/sync_issue_out.json",
    ] {
        assert_eq!(
            std::fs::read(package.join(path)).unwrap(),
            std::fs::read(reference.join(path)).unwrap(),
            "{path}"
        );
    }

    // Exercise both direct selector resolution and a descriptor dependency.
    let package_path = package.join("afl-package.toml");
    let shipped = std::fs::read_to_string(&package_path).unwrap();
    let manifest: toml::Value = toml::from_str(&shipped).unwrap();
    valid(
        &validator("afl-package-v2.json"),
        &serde_json::to_value(manifest).unwrap(),
    );
    let descriptor = shipped.replacen(
        "\n\n[[artifacts]]",
        "\nimports = [\"@std/types@1\"]\n\n[[artifacts]]",
        1,
    );
    let bytes = b"synthetic target bytes";
    let hex = sha256_hex(bytes);
    std::fs::write(
        &package_path,
        format!(
            r#"{descriptor}
[[targets]]
kind = "rust"
os = "linux"
arch = "aarch64"
libc = "gnu"
bin_cas_sha256 = "sha256:{hex}"
native_deps_cas = []
"#
        ),
    )
    .unwrap();
    std::fs::create_dir(package.join("cas")).unwrap();
    let target = package.join("cas").join(&hex);
    std::fs::write(
        root.join("wrapper.toml"),
        r#"schema = "afl-package/2"
package = "@ext/wrapper@1"
tool_contract = "afl.tools/1"
imports = ["@ext/issue_sync_ref@1"]
"#,
    )
    .unwrap();
    let manifest = package.join("afl-ext.toml");
    let manifest_bytes = std::fs::read(&manifest).unwrap();
    let quickstart_body = QUICKSTART
        .strip_prefix("afl 1\ntool_contract \"afl.tools/1\"\n")
        .unwrap();
    for import in ["@ext/issue_sync_ref@1", "./wrapper.toml"] {
        std::fs::write(
            root.join("probe.afl"),
            format!(
                "afl 1\ntool_contract \"afl.tools/1\"\nimport \"{import}\" as probe\n{quickstart_body}"
            ),
        )
        .unwrap();
        let lock = || run_in_offline_directory(root, &["pkg", "lock", "probe.afl"]);
        refuses(lock(), 3, "cannot read artifact");
        std::fs::write(&target, bytes).unwrap();
        std::fs::write(&manifest, b"changed manifest").unwrap();
        refuses(lock(), 3, "artifact digest mismatch");
        std::fs::write(&manifest, &manifest_bytes).unwrap();
        success(lock());
        let document: Value =
            serde_json::from_slice(&std::fs::read(root.join("afl.lock")).unwrap()).unwrap();
        let packages = document["closure"]["packages"].as_array().unwrap();
        let entry = packages
            .iter()
            .find(|entry| entry["selector"] == "@ext/issue_sync_ref@1")
            .unwrap();
        assert_eq!(entry["path"], "packages/issue_sync_ref/1/afl-package.toml");
        assert_eq!(entry["dependencies"], serde_json::json!(["@std/types@1"]));
        assert_eq!(entry["artifacts"].as_array().unwrap().len(), 6);
        assert_eq!(
            entry["targets"][0]["bin_cas_sha256"],
            format!("sha256:{hex}")
        );
        success(run_in_offline_directory(root, &["check", "probe.afl"]));
        std::fs::write(&target, b"changed").unwrap();
        refuses(
            run_in_offline_directory(root, &["check", "probe.afl"]),
            3,
            "artifact digest mismatch",
        );
        std::fs::remove_file(&target).unwrap();
    }
    std::fs::write(
        root.join("shadow.toml"),
        "schema = \"afl-package/2\"\npackage = \"@ext/issue_sync_ref@1\"\ntool_contract = \"afl.tools/1\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("probe.afl"),
        format!(
            "afl 1\ntool_contract \"afl.tools/1\"\nimport \"./shadow.toml\" as probe\n{quickstart_body}"
        ),
    )
    .unwrap();
    refuses(
        run_in_offline_directory(root, &["pkg", "lock", "probe.afl"]),
        3,
        "must use its canonical descriptor path",
    );
}

#[test]
fn backlog_triage_workflows_check_compile_and_simulate_deterministically() {
    let suite_schema = validator("afl-sim-suite-v2.json");
    let compilation_schema = validator("afl-compilation-v8.json");
    let lock_schema = validator("afl-lock-v1.json");
    let report_schema = validator("afl-sim-test-report-v2.json");

    macro_rules! workflow {
        ($name:literal) => {
            (
                concat!($name, ".afl"),
                include_str!(concat!(
                    "../../../../.af/afl/backlog/",
                    $name,
                    "/",
                    $name,
                    ".afl"
                )),
                include_str!(concat!(
                    "../../../../.af/afl/backlog/",
                    $name,
                    "/",
                    $name,
                    ".afl.sim.json"
                )),
                include_str!(concat!("../../../../.af/afl/backlog/", $name, "/afl.lock")),
            )
        };
    }

    for (source, program, suite, lock) in [
        workflow!("triage"),
        workflow!("triage-author"),
        workflow!("triage-kind"),
        workflow!("triage-verifier"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let suite_document: Value = serde_json::from_str(suite).unwrap();
        valid(&suite_schema, &suite_document);
        valid(&lock_schema, &serde_json::from_str(lock).unwrap());
        assert_eq!(suite_document["mocks_mode"], "strict");
        if source == "triage.afl" {
            copy_triage_reference_package(root);
        }
        std::fs::write(root.join(source), program).unwrap();
        std::fs::write(root.join(format!("{source}.sim.json")), suite).unwrap();
        std::fs::write(root.join("afl.lock"), lock).unwrap();

        success(run_in_offline_directory(root, &["check", source]));
        let compilation: Value = serde_json::from_str(&success(run_in_offline_directory(
            root,
            &["compile", source],
        )))
        .unwrap();
        valid(&compilation_schema, &compilation);
        assert_eq!(compilation["ir"]["tool_contract"], "afl.tools/1");
        let calls: Vec<_> = compilation["ir"]["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|op| op["operands"]["operation"] == "@std/agent@1.run@1")
            .collect();
        assert_eq!(
            calls.len(),
            match source {
                "triage.afl" => 2,
                "triage-kind.afl" => 0,
                _ => 1,
            }
        );
        for call in calls {
            assert_eq!(call["operands"]["accepts"], serde_json::json!([]));
            assert_eq!(call["operands"]["tools"], serde_json::json!([]));
        }
        assert_workflow_lock_reproduces(root, source);

        let run = || {
            let output = success(run_in_offline_directory(root, &["test", "--json", source]));
            serde_json::from_str::<Value>(&output).unwrap()
        };
        let report = run();
        valid(&report_schema, &report);
        assert_eq!(report, run(), "{source}");
        let expected = suite_document["cases"].as_array().unwrap();
        assert_eq!(report["passed"], expected.len(), "{source}: {report}");
        assert_eq!(report["failed"], 0, "{source}: {report}");
        let cases = report["suites"][0]["cases"].as_array().unwrap();
        assert_eq!(cases.len(), expected.len(), "{source}");
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let attempts = match (source, name) {
                ("triage-kind.afl", _)
                | ("triage-verifier.afl", "mismatched_check_lineage")
                | (
                    "triage.afl",
                    "revision_changed" | "untracked_issue" | "captured_issue_closed" | "owner_hold",
                ) => 0,
                ("triage.afl", "clean_triage" | "classification_disputed") => 2,
                _ => 1,
            };
            assert_eq!(
                case["counts"]["agent_attempts"], attempts,
                "{source}: {name}"
            );
            assert_eq!(case["counts"]["remote_mutations"], 0, "{source}: {name}");
        }
    }
}

#[test]
fn anomaly_guardian_workflows_check_compile_and_simulate() {
    let dir = tempfile::tempdir().unwrap();
    macro_rules! stage {
        ($path:literal) => {{
            let target = dir.path().join($path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(
                target,
                include_bytes!(concat!(
                    "../../../../.af/afl/system/af-anomaly-guardian/",
                    $path
                )),
            )
            .unwrap();
        }};
    }

    stage!("af_anomaly_guardian.afl");
    stage!("af_anomaly_guardian.afl.sim.json");
    stage!("afl.lock");
    stage!("packages/af_anomaly_obs/1/afl-package.toml");
    stage!("packages/af_anomaly_obs/1/afl-ext.toml");
    stage!("packages/af_anomaly_obs/1/observer.rs");
    stage!("packages/af_anomaly_obs/1/scan-in.json");
    stage!("packages/af_anomaly_obs/1/scan-out.json");
    stage!("remediation/remediate_af_anomaly.afl");
    stage!("remediation/remediate_af_anomaly.afl.sim.json");
    stage!("remediation/afl.lock");
    stage!("handoff/prepare_af_anomaly.afl");
    stage!("handoff/prepare_af_anomaly.afl.sim.json");
    stage!("handoff/afl.lock");

    let package: toml::Value = toml::from_str(
        &std::fs::read_to_string(
            dir.path()
                .join("packages/af_anomaly_obs/1/afl-package.toml"),
        )
        .unwrap(),
    )
    .unwrap();
    valid(
        &validator("afl-package-v2.json"),
        &serde_json::to_value(package).unwrap(),
    );

    let manifest: toml::Table = toml::from_str(
        &std::fs::read_to_string(dir.path().join("packages/af_anomaly_obs/1/afl-ext.toml"))
            .unwrap(),
    )
    .unwrap();
    let scan = &manifest["ops"]["scan"];
    assert_eq!(scan["effect_class"].as_str(), Some("read_only"));
    for key in ["egress", "secrets", "writable_paths"] {
        assert!(scan[key].as_array().unwrap().is_empty(), "{key}");
    }
    let operation = "@ext/af_anomaly_obs@1.scan@1";
    assert!(afl_ir::is_monitor_watch(operation));
    assert_eq!(
        serde_json::to_value(afl_ir::trust::effect_class(operation).unwrap()).unwrap(),
        "read_only"
    );

    for (source, lock, expected_attempts) in [
        ("af_anomaly_guardian.afl", "afl.lock", &[0, 0, 0, 0][..]),
        (
            "handoff/prepare_af_anomaly.afl",
            "handoff/afl.lock",
            &[0][..],
        ),
        (
            "remediation/remediate_af_anomaly.afl",
            "remediation/afl.lock",
            &[4, 2, 4, 4][..],
        ),
    ] {
        for (schema, artifact) in [
            ("afl-lock-v1.json", lock.to_owned()),
            ("afl-sim-suite-v2.json", format!("{source}.sim.json")),
        ] {
            valid(
                &validator(schema),
                &serde_json::from_slice(&std::fs::read(dir.path().join(artifact)).unwrap())
                    .unwrap(),
            );
        }
        success(run_in_offline_directory(dir.path(), &["check", source]));
        assert_workflow_lock_reproduces(dir.path(), source);
        let compiled: Value = serde_json::from_str(&success(run_in_offline_directory(
            dir.path(),
            &["compile", source],
        )))
        .unwrap();
        valid(&validator("afl-compilation-v8.json"), &compiled);
        assert_eq!(compiled["ir"]["tool_contract"], "afl.tools/1");
        let agent_calls: Vec<_> = compiled["ir"]["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|op| op["operands"]["operation"] == "@std/agent@1.run@1")
            .collect();
        assert_eq!(
            agent_calls.len(),
            if source.starts_with("remediation/") {
                4
            } else {
                0
            }
        );
        for call in agent_calls {
            assert_eq!(call["operands"]["accepts"], serde_json::json!([]));
            assert_eq!(call["operands"]["tools"], serde_json::json!([]));
        }

        let simulate = || {
            success(run_in_offline_directory(
                dir.path(),
                &["test", "--json", "--seed", "17..17", source],
            ))
        };
        let report: Value = serde_json::from_str(&simulate()).unwrap();
        let replay: Value = serde_json::from_str(&simulate()).unwrap();
        let cases = report["suites"][0]["cases"].as_array().unwrap();
        assert_eq!(report["passed"], expected_attempts.len());
        assert_eq!(report["failed"], 0);
        assert_eq!(report["suites"][0]["cases"], replay["suites"][0]["cases"]);
        for (case, attempts) in cases.iter().zip(expected_attempts) {
            assert_eq!(case["counts"]["agent_attempts"], *attempts, "{case}");
            assert_eq!(case["counts"]["remote_mutations"], 0, "{case}");
        }
    }
}

#[test]
fn implementation_and_bugfix_workflows_check_compile_and_simulate() {
    let dir = tempfile::tempdir().unwrap();
    let suite_schema = validator("afl-sim-suite-v2.json");
    let compilation_schema = validator("afl-compilation-v8.json");
    let lock_schema = validator("afl-lock-v1.json");
    let template = include_str!("../../../../.af/afl/lib/targeted-repair.afl");
    let shared = template
        .split_once("import ")
        .unwrap()
        .1
        .split_once("// Driver and example caller.")
        .unwrap()
        .0;

    macro_rules! workflow {
        ($kind:literal, $name:literal) => {
            (
                concat!($kind, "/", $name, "/", $name, ".afl"),
                include_str!(concat!(
                    "../../../../.af/afl/",
                    $kind,
                    "/",
                    $name,
                    "/",
                    $name,
                    ".afl"
                )),
                include_str!(concat!(
                    "../../../../.af/afl/",
                    $kind,
                    "/",
                    $name,
                    "/",
                    $name,
                    ".afl.sim.json"
                )),
                include_str!(concat!(
                    "../../../../.af/afl/",
                    $kind,
                    "/",
                    $name,
                    "/afl.lock"
                )),
            )
        };
    }
    for (path, program, suite, lock) in [
        workflow!("impl", "default-codex"),
        workflow!("impl", "default-codex-targeted"),
        workflow!("impl", "light-kimi-codex"),
        workflow!("bugfix", "default-codex"),
        workflow!("bugfix", "light-codex"),
        workflow!("bugfix", "light-kimi-terra-sol"),
        workflow!("bugfix", "research-fix-codex"),
    ] {
        assert_eq!(
            program
                .split_once("import ")
                .unwrap()
                .1
                .split_once("schema GoalVerdict")
                .unwrap()
                .0,
            shared,
            "{path} diverged from the shared repair template",
        );
        let source = dir.path().join(path);
        let workflow_dir = source.parent().unwrap();
        std::fs::create_dir_all(workflow_dir).unwrap();
        std::fs::write(&source, program).unwrap();
        std::fs::write(workflow_dir.join("afl.lock"), lock).unwrap();
        std::fs::write(dir.path().join(format!("{path}.sim.json")), suite).unwrap();
        valid(&suite_schema, &serde_json::from_str(suite).unwrap());
        valid(&lock_schema, &serde_json::from_str(lock).unwrap());

        success(run_in_offline_directory(dir.path(), &["check", path]));
        assert_workflow_lock_reproduces(dir.path(), path);
        let compilation = success(run_in_offline_directory(dir.path(), &["compile", path]));
        valid(
            &compilation_schema,
            &serde_json::from_str(&compilation).unwrap(),
        );
        let report: Value = serde_json::from_str(&success(run_in_offline_directory(
            dir.path(),
            &["test", "--json", path],
        )))
        .unwrap();
        let mut expected = vec![
            ("clean_on_round_one", "verified", "review_passed", 4),
            (
                "targeted_repair_verified",
                "verified",
                "targeted_fixes_passed",
                6,
            ),
            (
                "changes_requested_after_partial_fix",
                "changes_requested",
                "changes_requested",
                5,
            ),
            (
                "gate_failed_after_repair",
                "gate_failed",
                "checks_failed",
                4,
            ),
        ];
        if path == "impl/default-codex/default-codex.afl" {
            expected.push((
                "goal_rejected_after_clean_review",
                "changes_requested",
                "review_passed",
                4,
            ));
        }
        assert_eq!(report["passed"], expected.len(), "{path}: {report}");
        assert_eq!(report["failed"], 0, "{path}: {report}");
        let cases = report["suites"][0]["cases"].as_array().unwrap();
        assert_eq!(cases.len(), expected.len(), "{path}");
        for (case, (name, outcome, assessment, attempts)) in cases.iter().zip(expected) {
            assert_eq!(case["name"], name, "{path}");
            assert_eq!(case["outputs"]["outcome"], outcome, "{path}: {name}");
            assert_eq!(
                case["outputs"]["result"]["assessment"]["outcome"], assessment,
                "{path}: {name}",
            );
            assert_eq!(case["counts"]["agent_attempts"], attempts, "{path}: {name}");
            assert_eq!(case["counts"]["remote_mutations"], 0, "{path}: {name}");
        }
    }
}

#[test]
fn issue_free_open_pr_refuses_candidate_contributor_and_bad_observations() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("autoresearch.afl"),
        include_str!("../../../afl-lang/tests/fixtures/autoresearch.afl"),
    )
    .unwrap();
    let mut suite: Value = serde_json::from_str(include_str!(
        "../../../afl-lang/tests/fixtures/autoresearch.afl.sim.json"
    ))
    .unwrap();
    let original = suite["cases"][0].clone();
    let mut author = original.clone();
    author["name"] = json!("candidate_contributor_cannot_approve");
    let signer = &original["mocks"]["pr_pub/approve_pr"]["signers"][0];
    assert_ne!(signer, &author["run_meta"]["started_by"]);
    author["mocks"]["candidate"]["contributors"] = json!([signer]);
    author["expect"] = json!({
        "status": "cancelled",
        "reason": "decide_excluded_and_expired",
        "audited_dropped_signers": {"pr_pub/approve_pr": [signer]}
    });
    author["mocks"]
        .as_object_mut()
        .unwrap()
        .remove("pr_pub/opened_pr");
    // A different eligible owner keeps the decision satisfiable, but does not vote.
    suite["trust"]["owners"]["research_owners"]
        .as_array_mut()
        .unwrap()
        .push(json!("principal:other-owner@acme.example"));

    let invalid = |name: &str, change: fn(&mut Value)| {
        let mut case = original.clone();
        case["name"] = json!(name);
        change(&mut case["mocks"]["candidate"]);
        let mocks = case["mocks"].as_object_mut().unwrap();
        mocks.remove("pr_pub/approve_pr");
        mocks.remove("pr_pub/opened_pr");
        case["expect"] = json!({"status":"failed", "error_code":"E0803"});
        case
    };
    suite["cases"] = json!([
        author,
        invalid("empty_candidate_contributors", |observation| {
            observation["contributors"] = json!([]);
        }),
        invalid("candidate_subject_mismatch", |observation| {
            observation["head_sha"] = observation["base_sha"].clone();
        }),
    ]);
    std::fs::write(root.join("autoresearch.afl.sim.json"), suite.to_string()).unwrap();
    let output = lang(
        root,
        &[
            "test",
            "autoresearch.afl.sim.json",
            "--seed",
            "1..1",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", err(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["passed"], 1, "{report}");
    assert_eq!(report["failed"], 2);
    let cases = report["suites"][0]["cases"].as_array().unwrap();
    assert_eq!(cases[0]["reason"], "decide_excluded_and_expired");
    assert_eq!(cases[0]["passed"], true);
    for case in &cases[1..] {
        assert_eq!(case["error_code"], "E0803");
        assert_eq!(
            case["failures"][0]["message"],
            "candidate: missing or mismatched Git candidate contributor evidence"
        );
    }
    for case in cases {
        assert_eq!(case["counts"]["remote_mutations"], 0);
    }
}

#[test]
fn perf_research_workflows_verify_and_simulate() {
    let workspace = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let perf = workspace.join(".af/afl/perf");
    let compilation = validator("afl-compilation-v8.json");
    let lock_schema = validator("afl-lock-v1.json");
    let suite_schema = validator("afl-sim-suite-v2.json");
    let report_schema = validator("afl-sim-test-report-v2.json");

    for name in ["research-experiment-codex", "research-kimi-codex"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = format!("{name}.afl");
        let suite = format!("{source}.sim.json");
        let fixture = perf.join(name);
        for file in [&source, &suite] {
            std::fs::copy(fixture.join(file), root.join(file)).unwrap();
        }
        let lock = std::fs::read(fixture.join("afl.lock")).unwrap();
        valid(&lock_schema, &serde_json::from_slice(&lock).unwrap());
        std::fs::write(root.join("afl.lock"), lock).unwrap();
        assert_workflow_lock_reproduces(root, &source);

        success(run_in_offline_directory(root, &["check", &source]));
        let compiled = success(run_in_offline_directory(root, &["compile", &source]));
        valid(&compilation, &serde_json::from_str(&compiled).unwrap());
        valid(
            &suite_schema,
            &serde_json::from_slice(&std::fs::read(root.join(&suite)).unwrap()).unwrap(),
        );
        let simulation = success(run_in_offline_directory(
            root,
            &["test", &source, "--seed", "1..2", "--json"],
        ));
        let report: Value = serde_json::from_str(&simulation).unwrap();
        valid(&report_schema, &report);
        assert_eq!(report["passed"], 14, "{name}");
        assert_eq!(report["failed"], 0, "{name}");
        assert_eq!(report["paid_budget_verified"], false, "{name}");
        for case in report["suites"][0]["cases"].as_array().unwrap() {
            assert_eq!(case["counts"]["remote_mutations"], 0, "{name}");
        }
    }
}

#[test]
fn normative_simulation_suites_are_reproducible_and_reconcile_once() {
    let schema = validator("afl-sim-suite-v2.json");
    for fixture in [ISSUE_SUITE, REVIEW_SUITE] {
        valid(&schema, &serde_json::from_str(fixture).unwrap());
    }
    let fixtures = sim_fixtures();
    let workspace_root = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let design_scenarios = workspace_root.join("docs/design/afl-v1/scenarios");
    let issue = fixtures.join("af-dev-issue.afl.sim.json");
    // A source argument discovers its neighboring suite.
    let review = fixtures.join("review-pipeline.afl");
    let research = design_scenarios.join("autoresearch.afl");
    assert_eq!(
        std::fs::read(&research).unwrap(),
        std::fs::read(fixtures.join("autoresearch.afl")).unwrap(),
        "autoresearch.afl fixture must stay byte-identical to docs/design/afl-v1/scenarios/autoresearch.afl"
    );
    assert_eq!(
        std::fs::read(design_scenarios.join("autoresearch.afl.sim.json")).unwrap(),
        std::fs::read(fixtures.join("autoresearch.afl.sim.json")).unwrap(),
        "autoresearch.afl.sim.json fixture must stay byte-identical to docs/design/afl-v1/scenarios/autoresearch.afl.sim.json"
    );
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
    let research_run = af()
        .current_dir(dir.path())
        .env("XDG_STATE_HOME", &store)
        .env("AF_VERSION", "unavailable")
        .args(["lang", "test", "--faults"])
        .arg(&research)
        .args(["--seed", "1..100", "--json"])
        .output()
        .unwrap();
    assert!(
        research_run.status.success(),
        "{}\n{}",
        err(&research_run),
        out(&research_run)
    );
    let research_report: Value = serde_json::from_slice(&research_run.stdout).unwrap();
    valid(&validator("afl-sim-test-report-v2.json"), &research_report);
    assert_eq!(research_report["passed"], 500);
    assert_eq!(research_report["failed"], 0);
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
        valid(&validator("afl-compilation-v8.json"), &artifact);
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
            "schema": "afl/sim-suite@2", "scenario": "timeout.afl", "mocks_mode": "strict",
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
            "schema": "afl/sim-suite@2", "scenario": "optional.afl", "mocks_mode": "strict",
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
    assert!(!validator("afl-sim-suite-v2.json").is_valid(&copy.suite));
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
    compiled_monitor_round_trips_offline("on_tick", "", true);
}

#[test]
fn compiled_on_diff_monitor_round_trips_offline() {
    compiled_monitor_round_trips_offline("on_diff", "max_polls: 2", false);
    let suite = simulated_call_suite(
        "monitor.afl",
        serde_json::json!({
            "issue#poll@0": {"title": "initial", "settled_observations": {"released": false}},
            "issue#poll@1/attempt@1": {"title": "closed"}
        }),
        serde_json::json!({"status": "succeeded"}),
    );
    valid(&validator("afl-sim-suite-v2.json"), &suite);
    afl_sim::Suite::parse(&suite.to_string()).unwrap();
}

fn compiled_monitor_round_trips_offline(mode: &str, polls: &str, with_grant: bool) {
    let grant = if with_grant {
        r#"grant permitted {
      authority: policy.maintainers
      scope: { event_id: "id" }
      targets: [cal.remind_guest@1]
      max_sends: 1
      expires: 1m
    }"#
    } else {
        ""
    };
    let source = format!(
        r#"afl 1
import "@af/git@1" as git
import "@af/calendar@1" as cal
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
    {grant}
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
    let schema = validator("afl-compilation-v8.json");
    valid(&schema, &compilation);
    valid(&validator("afl-ir-v7.json"), &compilation["ir"]);
    assert_eq!(compilation["ir"]["afl_version"], 1);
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

    if with_grant {
        let mut substituted = compilation.clone();
        let operands = substituted["ir"]["opcodes"][monitor_index]["operands"]
            .as_object_mut()
            .unwrap();
        assert_eq!(operands["grant"]["name"], "permitted");
        operands.remove("grant");
        rehash_ir(&mut substituted);
        valid(&schema, &substituted);
        std::fs::write(&path, substituted.to_string()).unwrap();
        let rejected = inspect("check");
        assert_eq!(inspect("validate"), rejected);
        assert_eq!(rejected.0, Some(1), "{}", rejected.1);
        assert_eq!(
            rejected.1["diagnostics"][0]["message"],
            "IR does not match verified identity lowering of the embedded source"
        );

        let mut malformed = compilation.clone();
        malformed["ir"]["opcodes"][monitor_index]["operands"]["grant"] = true.into();
        rehash_ir(&mut malformed);
        assert!(!schema.is_valid(&malformed));
        std::fs::write(&path, malformed.to_string()).unwrap();
        let rejected = inspect("check");
        assert_eq!(inspect("validate"), rejected);
        assert_eq!(rejected.0, Some(1));
        assert_eq!(
            rejected.1["diagnostics"][0]["message"],
            "invalid monitor operands"
        );
    } else {
        assert!(
            compilation["ir"]["opcodes"][monitor_index]["operands"]
                .get("grant")
                .is_none()
        );
    }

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

    for legacy_ir in ["afl/ir@3", "afl/ir@4", "afl/ir@5", "afl/ir@6"] {
        let mut old_ir = compilation.clone();
        old_ir["ir"]["schema"] = legacy_ir.into();
        rehash_ir(&mut old_ir);
        assert!(!validator("afl-compilation-v8.json").is_valid(&old_ir));
        write(&old_ir);
        refused_by_both("expected afl/ir@7");
    }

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

// Probe through the production CLI. The deliberate digest mismatch is reached only
// when there is no machine anchor. All other failures must prove machine precedence.
fn owner_anchor_available() -> bool {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    std::fs::write(root.join("anchor.toml"), "").unwrap();
    let digest = format!("sha256:{}", "0".repeat(64));
    let output = af()
        .current_dir(root)
        .env("AF_TEST_AFL_HOST_FILE", root.join("missing-test-host.toml"))
        .args([
            "lang",
            "check",
            "quick.afl",
            "--trust",
            "missing-trust.toml",
            "--trust-anchor",
            "anchor.toml",
            "--trust-anchor-digest",
            &digest,
        ])
        .output()
        .unwrap();
    if err(&output).contains("trust anchor digest mismatch") {
        refuses(output, 3, "trust anchor digest mismatch");
        true
    } else {
        refuses(
            output,
            3,
            "an owner-supplied anchor cannot override machine admission",
        );
        eprintln!("production CLI refused an owner anchor under machine admission");
        false
    }
}

#[test]
fn offline_compilation_authenticates_trust_and_applies_signed_ceilings() {
    if owner_anchor_available() {
        trust_cases::offline_compilation_authenticates_trust_and_applies_signed_ceilings(
            run_in_offline_directory,
        );
    }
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
    for (command, stage, unsupported) in [
        ("af lang pkg export", "stage_5", Some("E0901")),
        ("af lang restart", "stage_7", None),
    ] {
        let entry = catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["command"] == command)
            .unwrap();
        assert_eq!(entry["availability"], stage);
        assert_eq!(entry["unsupported_error_code"].as_str(), unsupported);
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
    assert!(timeout.get("unsupported_error_code").is_none());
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
    ] {
        let output = lang(root, args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}\nstdout: {}\nstderr: {}",
            out(&output),
            err(&output)
        );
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
fn restart_refuses_missing_source_run_without_writing() {
    use std::os::unix::fs::DirBuilderExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let schema = validator("error-v2.json");
    let assert_refusal = |reason: &str| {
        let output = run_in_offline_directory(
            root,
            &["restart", "run", "--pin", "new", "--from", "step", "--json"],
        );
        assert_eq!(
            output.status.code(),
            Some(3),
            "stdout: {}\nstderr: {}",
            out(&output),
            err(&output)
        );
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        valid(&schema, &document);
        assert_eq!(document["schema"], "af/error@2");
        assert_eq!(document["command"], "af lang restart");
        assert_eq!(document["exit_code"], 3);
        assert_eq!(document["error"], format!("run: {reason}"));
        assert_eq!(err(&output), "");
    };

    assert_refusal(&std::io::Error::from_raw_os_error(nix::libc::ENOENT).to_string());
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);

    let state = root.join("state/afl");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .unwrap();
    let store = state.join("runs.sqlite");
    drop(afl_engine::storage::Store::create(&store).unwrap());
    let before = std::fs::read(&store).unwrap();

    assert_refusal("run was not found");
    assert_eq!(std::fs::read(&store).unwrap(), before);
    assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1);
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
    valid(&validator("afl-compilation-v8.json"), &compiled);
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
    let diagnostics_schema = validator("afl-diagnostics-v1.json");
    let compilation_schema = validator("afl-compilation-v8.json");
    let check_diagnostic = |output: std::process::Output, code| {
        assert_eq!(output.status.code(), Some(1), "{}", out(&output));
        let diag: Value = serde_json::from_slice(&output.stdout).unwrap();
        valid(&diagnostics_schema, &diag);
        assert_eq!(diag["diagnostics"][0]["code"], code, "{diag}");
        diag
    };
    let help: Value =
        serde_json::from_str(&success(lang(root, &["help", "hook", "--json"]))).unwrap();
    valid(&validator("afl-help-v1.json"), &help);
    let variants = help["enum_variants"].as_array().unwrap();
    let events: Vec<_> = variants.iter().filter(|v| v["field"] == "event").collect();
    let expected_events = [
        "on_step_start",
        "on_step_complete",
        "on_error",
        "on_budget_threshold",
        "on_decision_requested",
        "on_exhaust",
        "on_drain",
        "on_timeout",
    ];
    assert_eq!(events.len(), expected_events.len());
    for event in expected_events {
        let entry = events.iter().find(|entry| entry["value"] == event).unwrap();
        let stage5 = matches!(event, "on_drain" | "on_timeout");
        assert_eq!(
            entry["availability"],
            if stage5 { "stage_5" } else { "rc1" }
        );
        assert!(entry.get("unsupported_error_code").is_none(), "{entry}");
        let filters: Vec<_> = variants
            .iter()
            .filter(|variant| variant["field"] == event)
            .collect();
        assert_eq!(
            filters
                .iter()
                .map(|filter| filter["value"].as_str().unwrap())
                .collect::<Vec<_>>(),
            if event == "on_budget_threshold" {
                &["none", "expression"][..]
            } else {
                &["none", "target", "expression"]
            }
        );
        let monitor = if event == "on_exhaust" {
            r#"  monitor calendar_watch {
    watch: cal.event_status@1(event_id: "fixture", timeout: 1ms)
    mode: on_tick
    every: 1ms
    until: false
    max_events: 1
    on_exhaust: escalate("stalled")
  }"#
        } else {
            ""
        };
        for filter in filters {
            assert_eq!(filter["availability"], entry["availability"]);
            assert_eq!(
                filter["unsupported_error_code"],
                entry["unsupported_error_code"]
            );
            let expression = match filter["value"].as_str().unwrap() {
                "none" => "",
                "target" if event == "on_exhaust" => "target: calendar_watch",
                "target" => "target: vote",
                "expression" if event == "on_budget_threshold" => "percent >= 90",
                "expression" => "true",
                value => panic!("unexpected hook filter {value}"),
            };
            let source = format!(
                r#"afl 1
import "@af/calendar@1" as cal
workflow guide {{
  limits {{ max_active_wall: 2m, max_wall: 3m, max_cost_usd: 1 }}
  hook h {event}({expression}) for guide {{ let x = 1 }}
{monitor}
  step vote = decide(choice: ["ok"], authorized_choices: ["ok"], quorum: 1 of policy.owners, expires: 1ms)
}}
"#
            );
            let document: Value = serde_json::from_str(&success(compile(&source))).unwrap();
            valid(&compilation_schema, &document);
            if event == "on_exhaust" && filter["value"] == "target" {
                let invalid = source.replace("target: calendar_watch", "target: vote");
                let diag = check_diagnostic(compile(&invalid), "E0301");
                assert_eq!(
                    diag["diagnostics"][0]["message"],
                    "on_exhaust hook target must identify a monitor, revise or grant"
                );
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

#[test]
fn signed_policy_binds_each_mutation_to_protected_patterns_and_required_groups() {
    if owner_anchor_available() {
        trust_cases::signed_policy_binds_each_mutation_to_protected_patterns_and_required_groups(
            lang,
        );
    }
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
    valid(&validator("afl-compilation-v8.json"), &compilation);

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
    valid(&validator("afl-compilation-v8.json"), &compilation);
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
        // An unknown outcome is not an error yet, so no error hook runs, as in a real run.
        ("approve", 15, "escalated", 1, 1, 4, false),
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
        valid(&validator("afl-compilation-v8.json"), &compilation);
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
    valid(&validator("afl-compilation-v8.json"), &compilation);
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
    valid(&validator("afl-compilation-v8.json"), &compiled);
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

#[test]
fn tool_contract_checks_source_lock_and_portable_ir_without_execution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"afl 1
tool_contract "afl.tools/1"
import "@af/workspace@1" as ws
import "./library.toml" as library

tool read = ws.read_file@1 { path: "README.md" }
tool_list inspection = [read]

workflow inspection {
  limits { max_wall: 1m, max_active_wall: 1m, max_cost_usd: 1 }
  agent reviewer {
    provider: env.reviewer
    workspace_access: readonly
    accepts: [ws.read_file@1]
    result_schema: "@std/agent@1/ReviewReport"
    timeout: 5s
  }
  step inspection = agent.run(agent: reviewer, tools: inspection)
  step independent = agent.run(agent: reviewer)
  outputs { report: inspection }
}
"#;
    let write = |name, text: &str| std::fs::write(root.join(name), text).unwrap();
    write("inspection.afl", source);
    let legacy_manifest = "schema = \"afl-package/1\"\npackage = \"@ext/library@1\"\n";
    let manifest_json = |manifest| {
        let descriptor: toml::Value = toml::from_str(manifest).unwrap();
        serde_json::to_value(descriptor).unwrap()
    };
    let package_schema = validator("afl-package-v2.json");
    assert!(!package_schema.is_valid(&manifest_json(legacy_manifest)));
    write("library.toml", legacy_manifest);
    refuses(
        lang(root, &["pkg", "lock", "inspection.afl"]),
        3,
        "tools.contract_mismatch",
    );
    assert!(!root.join("afl.lock").exists());
    let selected_manifest = "schema = \"afl-package/2\"\npackage = \"@ext/library@1\"\ntool_contract = \"afl.tools/1\"\n";
    valid(&package_schema, &manifest_json(selected_manifest));
    write("library.toml", selected_manifest);
    success(lang(root, &["pkg", "lock", "inspection.afl"]));
    success(lang(root, &["check", "inspection.afl"]));
    let compiled = success(lang(root, &["compile", "inspection.afl"]));
    write("inspection.ir.json", &compiled);
    success(lang(root, &["check", "inspection.ir.json"]));

    let mut document: Value = serde_json::from_str(&compiled).unwrap();
    let schema = validator("afl-compilation-v8.json");
    valid(&schema, &document);
    let mut widened = document.clone();
    let site = widened["ir"]["opcodes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|op| op["path"] == "inspection")
        .unwrap();
    assert_eq!(
        widened["ir"]["opcodes"][site]["operands"]["tools"],
        serde_json::json!([{"operation": "@af/workspace@1.read_file@1", "path": "README.md"}])
    );
    widened["ir"]["opcodes"][site]["operands"]["tools"][0] = "@af/workspace@1.read_file@1".into();
    assert!(!schema.is_valid(&widened));
    rehash_ir(&mut widened);
    write("inspection.ir.json", &widened.to_string());
    refuses(
        lang(root, &["check", "inspection.ir.json"]),
        1,
        "invalid call operands",
    );
    widened["ir"]["opcodes"][site]["operands"]["tools"][0] =
        document["ir"]["opcodes"][site]["operands"]["tools"][0].clone();
    widened["ir"]["opcodes"][site]["operands"]["tools"][0]["path"] = "../README.md".into();
    assert!(!schema.is_valid(&widened));
    widened["ir"]["opcodes"][site]["operands"]["tools"][0]["path"] = "Cargo.toml".into();
    assert!(schema.is_valid(&widened));
    rehash_ir(&mut widened);
    write("inspection.ir.json", &widened.to_string());
    refuses(
        lang(root, &["check", "inspection.ir.json"]),
        1,
        "IR does not match verified identity lowering",
    );
    let call = document["ir"]["opcodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|op| op["path"] == "independent")
        .unwrap();
    assert_eq!(call["operands"]["tools"], serde_json::json!([]));
    assert_eq!(
        call["operands"]["accepts"],
        serde_json::json!(["@af/workspace@1.read_file@1"])
    );
    call["operands"]["tools"] =
        serde_json::json!([{"operation": "@af/workspace@1.read_file@1", "path": "README.md"}]);
    rehash_ir(&mut document);
    write("inspection.ir.json", &document.to_string());
    refuses(
        lang(root, &["check", "inspection.ir.json"]),
        1,
        "IR does not match verified identity lowering",
    );

    document["ir"]
        .as_object_mut()
        .unwrap()
        .remove("tool_contract");
    assert!(!schema.is_valid(&document));
    write("inspection.ir.json", &document.to_string());
    refuses(
        lang(root, &["check", "inspection.ir.json"]),
        1,
        "tools.contract_required",
    );
    write(
        "inspection.afl",
        &source.replace("tools: inspection", "tools: []"),
    );
    refuses(
        lang(root, &["check", "inspection.afl"]),
        3,
        "tools.contract_mismatch",
    );
}
