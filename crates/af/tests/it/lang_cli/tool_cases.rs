use std::{collections::BTreeMap, fs, path::Path};

use serde_json::{Value, json};

use super::{
    lang, refuses, rehash_ir, run_in_offline_directory, schemas::validator_for, success, valid,
    validator,
};

const MIGRATED: &str =
    include_str!("../../../../../docs/design/afl-v1/scenarios/oneshot-readonly-codebase-plan.afl");
const LEGACY: &str =
    include_str!("../../../../afl-ir/tests/fixtures/legacy-readonly-codebase-plan.afl");
const ENV: &str = r#"
schema = "afl-env/1"
[runtime]
max_slew_ppm = 100500
[providers.agy_neon]
backend = "antigravity"
endpoint = "agy-cli"
model = "secret-model-label"
reasoning_effort = "default"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
credential_ref = "keychain://secret-credential-ref"
[providers.codex_astra]
backend = "codex-subscription"
endpoint = "codex-cli"
model = "fixture-auditor"
reasoning_effort = "default"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
credential_ref = "keychain://secret-credential-ref"
"#;

const SUBSCRIPTION_BACKENDS: [(&str, &str, &str); 3] = [
    ("antigravity", "agy-cli", "gemini-4-neon-high"),
    ("codex-subscription", "codex-cli", "gpt-6.2-astra"),
    ("claude-subscription", "claude-cli", "claude-opus-4-8"),
];

const PATCH_PLAN: &str = r#"afl 1
tool_contract "afl.tools/1"
import "@af/git@1" as git
import "@std/exec@1" as exec

workflow patch_plan {
  inputs {
    requirements: ArtifactRef
    tree: git.RepoTree
    diff: ArtifactRef
    other_tree: ArtifactRef
    sha: git.Sha
    round: Int
    model: Text
  }
  limits { max_wall: 10s, max_active_wall: 10s, max_cost_usd: 1 }
  agent implementation {
    provider: env.agy_neon
    model: "secret-model-label"
    role: "Develop an isolated fixture"
    timeout: 5s
    read_only: false
    accepts: [git.apply_patch@1, exec.run@1]
    result_schema: "@af/git@1/PatchCandidate"
  }
  context source {
    include: ["fixture context"]
    mounts: { requirements: in.requirements, source_tree: in.tree, prior_diff: in.diff }
    max_tokens: 100
    on_overflow: fail
  }
  step patch = agent.run(
    agent: implementation
    tools: [git.apply_patch@1, exec.run@1]
    context: source
    input: { round: 1, base_sha: in.sha, base_tree_ref: in.tree, prior_sha: in.sha }
  )
  outputs { result: patch }
}
"#;

fn document(root: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&success(run_in_offline_directory(root, args))).unwrap()
}

fn inputs(root: &Path, source: &str) {
    fs::write(root.join("plan.afl"), source).unwrap();
    success(lang(root, &["pkg", "lock", "plan.afl"]));
}

fn write_subscription_environment(root: &Path, backend: &str, endpoint: &str, model: &str) {
    let env = ENV
        .replace("antigravity", backend)
        .replace("codex-subscription", backend)
        .replace("agy-cli", endpoint)
        .replace("codex-cli", endpoint)
        .replace("secret-model-label", model)
        .replace("fixture-auditor", model)
        .replace(
            "reasoning_effort = \"default\"",
            "reasoning_effort = \"high\"",
        );
    fs::write(root.join("env.toml"), env).unwrap();
}

fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn malformed_tool_requests_use_scoped_usage_errors_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let schema = validator("error-v2.json");
    for (args, command, argument) in [
        (&["list"][..], "list", "--locked"),
        (&["inspect"][..], "inspect", "<OPERATION>"),
        (&["plan"][..], "plan", "<FILE>"),
        (
            &["plan", "plan.afl", "--migration-preview"][..],
            "plan",
            "--migration-preview",
        ),
    ] {
        let command = format!("af lang tools {command}");
        let human_args = [&["tools"][..], args].concat();
        let human = run_in_offline_directory(root, &human_args);
        assert_eq!(human.status.code(), Some(2), "{args:?}");
        assert!(human.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(human.stderr).unwrap();
        if args.len() == 1 {
            assert!(stderr.contains(&format!("Usage: {command}")), "{stderr}");
        }
        assert!(stderr.contains(argument), "{stderr}");

        let machine_args = [&human_args[..2], &["--json"], &human_args[2..]].concat();
        let machine = run_in_offline_directory(root, &machine_args);
        assert_eq!(machine.status.code(), Some(2), "{machine_args:?}");
        let error: Value = serde_json::from_slice(&machine.stdout).unwrap();
        valid(&schema, &error);
        assert_eq!(error["command"], command);
        assert_eq!(error["cause"], "usage");
        assert!(error["error"].as_str().unwrap().contains(argument));
    }
    assert!(files(root).is_empty());
}

#[test]
fn catalog_and_inspect_are_offline_and_distinguish_unknown_selectors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let schema = validator("afl-tools-catalog-v1.json");
    let catalog = document(root, &["tools", "list", "--locked", "--json"]);
    valid(&schema, &catalog);
    assert_eq!(catalog["tool_contract"], "afl.tools/1");
    assert_eq!(catalog["operations"].as_array().unwrap().len(), 7);
    let id = "@af/workspace@1.read_file@1";
    let listed = success(run_in_offline_directory(
        root,
        &["tools", "list", "--locked"],
    ));
    assert!(listed.contains("Locked agent tools (afl.tools/1)"));
    assert!(listed.contains(id));
    let detail = document(
        root,
        &["tools", "inspect", "workspace.read_file@1", "--json"],
    );
    valid(&schema, &detail);
    assert_eq!(detail["operations"][0]["operation"], id);
    let human = success(run_in_offline_directory(root, &["tools", "inspect", id]));
    assert!(human.contains(id));
    assert!(human.contains("Binding schema"));
    let refused =
        run_in_offline_directory(root, &["tools", "inspect", "tickets.comment@2", "--json"]);
    assert_eq!(refused.status.code(), Some(1));
    let unknown: Value = serde_json::from_slice(&refused.stdout).unwrap();
    valid(&schema, &unknown);
    assert_eq!(unknown["status"], "unknown");
    assert_eq!(unknown["operations"], json!([]));
    assert!(files(root).is_empty());
}

#[test]
fn published_workspace_binding_paths_match_compiler_admission() {
    let dir = tempfile::tempdir().unwrap();
    let operation = "@af/workspace@1.read_file@1";
    let detail = document(dir.path(), &["tools", "inspect", operation, "--json"]);
    let schema = &detail["operations"][0]["binding_schema"];
    let validator = validator_for(schema);
    let max_bytes = schema["properties"]["path"]["x-maxUtf8Bytes"]
        .as_u64()
        .unwrap() as usize;
    assert_eq!(max_bytes, 4096);
    let ascii_boundary = "a".repeat(max_bytes);
    let utf8_boundary = "é".repeat(max_bytes / 2);
    let mut paths = vec![
        ("", false),
        (".", false),
        ("..", false),
        ("../secret", false),
        ("dir/../secret", false),
        ("dir/.", false),
        ("/dir", false),
        ("dir/", false),
        ("dir//file", false),
        ("dir\\file", false),
        ("C:relative", false),
        ("dir/fi\u{7f}le", false),
        ("dir/fi\u{85}le", false),
        ("a\nb", false),
        (" path", false),
        ("path\u{a0}", false),
        ("\u{3000}path", false),
        ("dir/..file", true),
        ("dir/ part/file name", true),
        ("src/café/🦀.rs", true),
    ];
    let ascii_over = format!("{ascii_boundary}a");
    paths.extend([
        (ascii_boundary.as_str(), true),
        (ascii_over.as_str(), false),
        (utf8_boundary.as_str(), true),
    ]);
    let utf8_over = format!("{utf8_boundary}a");
    for (path, schema_accepts) in paths.into_iter().chain([(utf8_over.as_str(), true)]) {
        let binding = json!({"operation": operation, "path": path});
        assert_eq!(validator.is_valid(&binding), schema_accepts, "{path:?}");
        let expected = schema_accepts && path.len() <= max_bytes;
        assert_eq!(afl_ir::workspace_tool(&binding).is_some(), expected);
        let source = MIGRATED.replace(
            "\"crates/afl-ir/README.md\"",
            &serde_json::to_string(path).unwrap(),
        );
        let compiled = afl_ir::compile("plan.afl", &source);
        assert_eq!(compiled.is_ok(), expected, "{path:?}: {:?}", compiled.err());
    }
}

#[test]
fn plan_reports_input_dependent_cost_as_an_unresolved_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = MIGRATED
        .replace("goal: Text", "goal: Text\n    budget_usd: Int<1..200> = 40")
        .replace("max_cost_usd: 1", "max_cost_usd: in.budget_usd");
    inputs(root, &source);
    let before = files(root);
    let args = ["tools", "plan", "plan.afl"];
    let report = document(root, &[&args[..], &["--json"]].concat());
    let schema = validator("afl-tools-plan-v3.json");
    valid(&schema, &report);
    assert_eq!(report["budget"]["max_cost_usd"], Value::Null);
    assert_eq!(report["budget"]["max_cost_usd_static_upper_bound"], 200);
    let human = success(run_in_offline_directory(root, &args));
    assert!(human.contains("Cost ceiling depends on authenticated inputs."));
    assert!(human.contains("Static upper bound 200 USD. Effective ceiling unresolved."));
    let mut invalid = report;
    invalid["schema"] = json!("afl/tools-plan@2");
    assert!(!schema.is_valid(&invalid));
    invalid["schema"] = json!("afl/tools-plan@3");
    invalid["budget"]["max_cost_usd"] = json!(200);
    assert!(!schema.is_valid(&invalid));
    assert_eq!(before, files(root));
}

#[test]
fn locked_plan_and_preview_cover_both_sites_and_independent_omissions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let schema = validator("afl-tools-plan-v3.json");
    fs::write(root.join("legacy.afl"), LEGACY).unwrap();
    fs::write(root.join("afl.env.toml"), ENV).unwrap();
    for (draft, audit) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut source = MIGRATED.to_owned();
        for (site, selected) in [("draft", draft), ("audit", audit)] {
            if !selected {
                source = source.replace(
                    &format!("    tools: [{site}_list, {site}_read, {site}_search]\n"),
                    "",
                );
            }
        }
        inputs(root, &source);
        let before = files(root);
        let args = [
            "tools",
            "plan",
            "plan.afl",
            "--env",
            "afl.env.toml",
            "--migration-preview",
            "legacy.afl",
        ];
        let report = document(root, &[&args[..], &["--json"]].concat());
        valid(&schema, &report);
        assert_eq!(report["budget"]["max_cost_usd"], 1);
        assert_eq!(
            report["budget"]["max_cost_usd_static_upper_bound"],
            Value::Null
        );
        assert_eq!(report["tool_contract"], "afl.tools/1");
        assert_eq!(
            report["migration_preview"]["comparison_basis"],
            "source_only"
        );
        for (index, (site, selected, alias, target)) in [
            ("draft", draft, "agy_neon", "crates/afl-ir/README.md"),
            ("audit", audit, "codex_astra", "crates/af/Cargo.toml"),
        ]
        .into_iter()
        .enumerate()
        {
            let call = &report["calls"][index];
            assert_eq!(call["site"], site);
            assert_eq!(call["provider_alias"], alias);
            assert_eq!(call["ceiling"].as_array().unwrap().len(), 3);
            let tools = call["tools"].as_array().unwrap();
            assert_eq!(tools.len(), if selected { 3 } else { 0 });
            if selected {
                assert_eq!(tools[1]["scope"]["path"], target);
                assert_eq!(tools[1]["route"]["readiness"], "unapproved");
                assert_eq!(tools[1]["route"]["executable"], false);
            }
            let old = report["migration_preview"]["calls"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["site"] == site)
                .unwrap();
            assert_eq!(old["legacy"]["call_tools_present"], false);
            assert_eq!(old["legacy"]["operations"].as_array().unwrap().len(), 3);
            assert_eq!(old["legacy"]["unresolved_tool_spans"], json!([]));
            assert_eq!(old["legacy"]["operations"][1]["origin"], "agent");
            assert_eq!(old["legacy"]["workspace_access"], "readonly");
            assert_eq!(old["legacy"]["workspace_scope"], "admitted_workspace");
            assert_eq!(old["explicit_bindings"].as_array().unwrap(), tools);
            assert_eq!(
                old["excluded_operations"].as_array().unwrap().len(),
                if selected { 0 } else { 3 }
            );
        }
        let human = success(run_in_offline_directory(root, &args));
        assert!(human.contains("Legacy source comparison"));
        assert!(human.contains("draft (agy_neon)"));
        assert!(human.contains("audit (codex_astra)"));
        for output in [human, report.to_string()] {
            assert!(!output.contains("secret-"));
            assert!(!output.contains("produce a concrete"));
            assert!(!output.contains("keychain://"));
        }
        assert_eq!(before, files(root));
    }
}

#[test]
fn migration_preview_reports_removed_scalar_tools_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let legacy = PATCH_PLAN
        .replace("tool_contract \"afl.tools/1\"\n", "")
        .replace(
            "accepts: [git.apply_patch@1, exec.run@1]",
            "tools: [git.apply_patch, exec.run]",
        )
        .replace("    tools: [git.apply_patch@1, exec.run@1]\n", "");
    fs::write(root.join("legacy.afl"), legacy).unwrap();
    inputs(
        root,
        &PATCH_PLAN.replace(
            "    tools: [git.apply_patch@1, exec.run@1]",
            "    tools: [git.apply_patch@1]",
        ),
    );
    let before = files(root);
    let args = [
        "tools",
        "plan",
        "plan.afl",
        "--migration-preview",
        "legacy.afl",
    ];
    let report = document(root, &[&args[..], &["--json"]].concat());
    valid(&validator("afl-tools-plan-v3.json"), &report);
    let site = &report["migration_preview"]["calls"][0];
    assert_eq!(site["site"], "patch");
    assert_eq!(site["legacy"]["operations"].as_array().unwrap().len(), 2);
    assert_eq!(
        site["explicit_bindings"][0]["operation"],
        "@af/git@1.apply_patch@1"
    );
    assert_eq!(site["excluded_operations"], json!(["exec.run"]));

    let human = success(run_in_offline_directory(root, &args));
    assert!(human.contains("@af/git@1.apply_patch@1 ·"));
    assert_eq!(
        human
            .lines()
            .find_map(|line| line.split_once(" · legacy operations "))
            .map(|(_, excluded)| excluded),
        Some(r#"["exec.run"]"#)
    );
    assert_eq!(before, files(root));
}

#[test]
fn migration_preview_retains_known_entries_in_partially_unresolved_lists() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Leave the candidate's tool ceiling in place while omitting the call's selection.
    inputs(
        root,
        &PATCH_PLAN.replace("    tools: [git.apply_patch@1, exec.run@1]\n", ""),
    );
    let schema = validator("afl-tools-plan-v3.json");
    let args = [
        "tools",
        "plan",
        "plan.afl",
        "--migration-preview",
        "legacy.afl",
    ];
    let unknown = r#""secret legacy expression""#;
    let incomplete = "legacy tool selection is incomplete due to unresolved expressions";
    for entries in [
        format!("{unknown}, git.apply_patch, exec.run"),
        format!("git.apply_patch, exec.run, {unknown}"),
    ] {
        let legacy = PATCH_PLAN
            .replace("tool_contract \"afl.tools/1\"\n", "")
            .replace(
                "accepts: [git.apply_patch@1, exec.run@1]",
                &format!("tools: [{entries}]"),
            )
            .replace("    tools: [git.apply_patch@1, exec.run@1]\n", "");
        fs::write(root.join("legacy.afl"), &legacy).unwrap();
        let before = files(root);
        let report = document(root, &[&args[..], &["--json"]].concat());
        valid(&schema, &report);
        let site = &report["migration_preview"]["calls"][0];
        let old = &site["legacy"];
        let operations = old["operations"].as_array().unwrap();
        assert_eq!(operations.len(), 2);
        assert_eq!(operations[0]["operation"], "git.apply_patch");
        assert_eq!(operations[1]["operation"], "exec.run");
        assert_eq!(operations[1]["current_identity"], "@std/exec@1.run@1");
        assert_eq!(operations[1]["origin"], "agent");
        assert_eq!(old["checks"], json!(["exec.run"]));
        let spans = old["unresolved_tool_spans"].as_array().unwrap();
        assert_eq!(spans.len(), 1);
        let start = legacy.find(unknown).unwrap();
        assert_eq!(spans[0]["byte_start"], start);
        assert_eq!(spans[0]["byte_end"], start + unknown.len());
        assert!(
            site["unresolved_differences"]
                .as_array()
                .unwrap()
                .contains(&json!(incomplete))
        );
        assert_eq!(
            site["excluded_operations"],
            json!(["git.apply_patch", "exec.run"])
        );
        assert_eq!(site["explicit_bindings"], json!([]));
        assert_eq!(report["calls"][0]["tools"], json!([]));

        let human = success(run_in_offline_directory(root, &args));
        assert!(human.contains("0 effective operations"));
        assert!(human.contains(r#""checks":["exec.run"]"#));
        assert!(human.contains(r#"legacy operations ["git.apply_patch","exec.run"]"#));
        assert!(human.contains(incomplete));
        for output in [human, report.to_string()] {
            assert!(!output.contains("secret legacy expression"));
            assert!(!output.contains("secret-model-label"));
        }
        assert_eq!(before, files(root));
    }
}

#[test]
fn plan_refuses_lock_or_ir_drift_and_reports_offline_route_readiness() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    inputs(root, MIGRATED);
    let plan = ["tools", "plan", "plan.afl", "--json"];
    let unknown = document(root, &plan);
    assert_eq!(
        unknown["calls"][0]["tools"][0]["route"]["readiness"],
        "unknown"
    );
    fs::write(
        root.join("env.toml"),
        ENV.replace("antigravity", "claude-subscription")
            .replace("agy-cli", "claude-cli"),
    )
    .unwrap();
    let env_plan = ["tools", "plan", "plan.afl", "--env", "env.toml", "--json"];
    let unavailable = document(root, &env_plan);
    assert_eq!(
        unavailable["calls"][0]["tools"][0]["route"]["readiness"],
        "unavailable"
    );
    fs::write(
        root.join("env.toml"),
        "[providers]\nsecret-credential-ref = ??",
    )
    .unwrap();
    let invalid_env = run_in_offline_directory(root, &env_plan);
    assert_eq!(invalid_env.status.code(), Some(3));
    assert!(!String::from_utf8_lossy(&invalid_env.stdout).contains("secret-credential-ref"));
    assert!(!String::from_utf8_lossy(&invalid_env.stderr).contains("secret-credential-ref"));

    let original = document(root, &["compile", "plan.afl"]);
    let write_artifact = |artifact: &Value| {
        fs::write(root.join("plan.ir.json"), artifact.to_string()).unwrap();
    };
    write_artifact(&original);
    let portable = ["tools", "plan", "plan.ir.json", "--json"];
    assert_eq!(document(root, &portable), unknown);
    for (key, value) in [
        ("schema", json!("afl/ir@6")),
        ("tool_contract", json!("afl.tools/2")),
    ] {
        let mut changed = original.clone();
        changed["ir"][key] = value;
        rehash_ir(&mut changed);
        write_artifact(&changed);
        assert!(!run_in_offline_directory(root, &portable).status.success());
    }
    let mut changed = original.clone();
    let call = changed["ir"]["opcodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|op| op["path"] == "draft")
        .unwrap();
    call["operands"]["tools"][0]["path"] = json!("a-different-target");
    rehash_ir(&mut changed);
    write_artifact(&changed);
    refuses(
        run_in_offline_directory(root, &portable[..3]),
        3,
        "does not match verified identity lowering",
    );
    let lock_path = root.join("afl.lock");
    let lock: Value = serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
    write_artifact(&original);
    fs::remove_file(&lock_path).unwrap();
    for command in [&plan, &portable] {
        assert_eq!(
            run_in_offline_directory(root, command).status.code(),
            Some(3)
        );
        assert!(!lock_path.exists());
    }
    for key in ["schema", "closure"] {
        let mut changed = lock.clone();
        if key == "schema" {
            changed[key] = json!("afl-lock/2");
        } else {
            changed["closure"]["imports"]["@af/workspace@1"] = json!("@af/workspace@2");
        }
        fs::write(&lock_path, changed.to_string()).unwrap();
        for command in [&plan, &portable] {
            refuses(
                run_in_offline_directory(root, &command[..3]),
                3,
                "tools.contract_mismatch",
            );
        }
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), changed.to_string());
    }
}

#[test]
fn plan_keeps_host_patch_and_task_check_as_separate_operations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("env.toml"), ENV).unwrap();
    inputs(root, PATCH_PLAN);
    let args = ["tools", "plan", "plan.afl", "--env", "env.toml", "--json"];
    let report = document(root, &args);
    let tools = report["calls"][0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["scope"]["kind"], "host_admitted_patch");
    assert_eq!(tools[1]["scope"]["kind"], "host_admitted_task_check");
    assert!(
        tools
            .iter()
            .all(|tool| tool["route"]["readiness"] == "unapproved")
    );
    inputs(
        root,
        &PATCH_PLAN.replace(
            "tools: [git.apply_patch@1, exec.run@1]",
            "tools: [exec.run@1]",
        ),
    );
    let report = document(root, &args);
    assert_eq!(
        report["calls"][0]["tools"][0]["route"]["readiness"],
        "unavailable"
    );
}

#[test]
fn plan_classifies_readonly_models_without_resolving_runtime_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let schema = validator("afl-tools-plan-v3.json");
    let args = ["tools", "plan", "plan.afl", "--env", "env.toml"];
    let json_args = [&args[..], &["--json"]].concat();
    let unapproved = (
        "native_mediated",
        "unapproved",
        "requires admitted provider, workspace and run authority",
        "before_dispatch",
    );
    for (backend, endpoint, model) in &SUBSCRIPTION_BACKENDS[..2] {
        write_subscription_environment(root, backend, endpoint, model);
        for (model_override, (kind, readiness, reason, approval)) in [
            (String::new(), unapproved),
            (format!("    model: {model:?}\n"), unapproved),
            (
                "    model: \"secret-mismatched-model\"\n".to_owned(),
                (
                    "none",
                    "unavailable",
                    "call model differs from the offline provider model",
                    "none",
                ),
            ),
            (
                "    model: in.goal\n".to_owned(),
                (
                    "unknown",
                    "unknown",
                    "call model requires runtime values",
                    "before_dispatch",
                ),
            ),
        ] {
            let source = MIGRATED.replace(
                "    agent: planner\n",
                &format!("    agent: planner\n{model_override}"),
            );
            inputs(root, &source);
            let before = files(root);
            let report = document(root, &json_args);
            valid(&schema, &report);
            for call in report["calls"].as_array().unwrap() {
                let (kind, readiness, reason, approval) = match call["site"].as_str().unwrap() {
                    "draft" => (kind, readiness, reason, approval),
                    "audit" => unapproved,
                    site => panic!("unexpected call {site}"),
                };
                let tools = call["tools"].as_array().unwrap();
                assert_eq!(tools.len(), 3);
                for tool in tools {
                    assert_eq!(
                        tool["route"],
                        json!({
                            "kind": kind,
                            "readiness": readiness,
                            "reason": reason,
                            "approval_timing": approval,
                            "executable": false
                        }),
                        "{backend}: {model_override}"
                    );
                }
            }
            let human = success(run_in_offline_directory(root, &args));
            assert!(
                human.lines().any(|line| {
                    line.contains("crates/afl-ir/README.md")
                        && line.ends_with(&format!(" · {readiness} ({reason})"))
                }),
                "{human}"
            );
            for output in [human, report.to_string()] {
                for secret in [
                    *model,
                    "secret-mismatched-model",
                    "secret-credential-ref",
                    *endpoint,
                ] {
                    assert!(!output.contains(secret), "{output}");
                }
            }
            assert_eq!(files(root), before);
        }
    }
}

#[test]
fn plan_classifies_implementer_bindings_without_resolving_runtime_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let schema = validator("afl-tools-plan-v3.json");
    let args = ["tools", "plan", "plan.afl", "--env", "env.toml"];
    let json_args = [&args[..], &["--json"]].concat();
    for (backend, endpoint, model) in SUBSCRIPTION_BACKENDS {
        write_subscription_environment(root, backend, endpoint, model);
        for (original, replacement, kind, readiness) in [
            ("", "", "host_implementer", "unapproved"),
            (
                "    agent: implementation",
                "    agent: implementation\n    model: \"secret-mismatched-model\"",
                "none",
                "unavailable",
            ),
            (
                "    agent: implementation",
                "    agent: implementation\n    model: in.model",
                "unknown",
                "unknown",
            ),
            (
                "mounts: { requirements: in.requirements, source_tree: in.tree, prior_diff: in.diff }",
                "mounts: {}",
                "none",
                "unavailable",
            ),
            (
                "prior_diff: in.diff",
                "extra: in.diff",
                "none",
                "unavailable",
            ),
            ("round: 1,", "", "none", "unavailable"),
            ("round: 1", "round: true", "none", "unavailable"),
            (
                "include: [\"fixture context\"]",
                "include: []",
                "none",
                "unavailable",
            ),
            (
                "source_tree: in.tree",
                "source_tree: in.other_tree",
                "unknown",
                "unknown",
            ),
            ("round: 1", "round: in.round", "unknown", "unknown"),
        ] {
            let source = PATCH_PLAN.replace("secret-model-label", model);
            inputs(root, &source.replacen(original, replacement, 1));
            let before = files(root);
            let report = document(root, &json_args);
            valid(&schema, &report);
            let tools = report["calls"][0]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 2);
            for tool in tools {
                let route = &tool["route"];
                assert_eq!(route["kind"], kind, "{backend}: {original}");
                assert_eq!(route["readiness"], readiness);
                assert_eq!(route["executable"], false);
                assert_eq!(
                    route["approval_timing"],
                    if readiness == "unavailable" {
                        "none"
                    } else {
                        "before_dispatch"
                    }
                );
            }
            let human = success(run_in_offline_directory(root, &args));
            assert!(human.contains(&format!(" · {readiness} (")), "{human}");
            for output in [human, report.to_string()] {
                assert!(!output.contains(model));
                assert!(!output.contains("secret-credential-ref"));
            }
            assert_eq!(files(root), before);
        }
    }
}

#[test]
fn plan_refuses_remote_placement_and_claude_mediated_workspace_routes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let args = ["tools", "plan", "plan.afl", "--env", "env.toml", "--json"];
    for (backend, endpoint, model) in SUBSCRIPTION_BACKENDS {
        write_subscription_environment(root, backend, endpoint, model);
        for source in [MIGRATED, PATCH_PLAN] {
            inputs(
                root,
                &source
                    .replace("    context:", "    placement: env.pool\n    context:")
                    .replace("secret-model-label", model),
            );
            let report = document(root, &args);
            for call in report["calls"].as_array().unwrap() {
                let tools = call["tools"].as_array().unwrap();
                assert!(!tools.is_empty());
                for tool in tools {
                    assert_eq!(
                        tool["route"],
                        json!({
                            "kind": "none",
                            "readiness": "unavailable",
                            "reason": "this backend does not support remote pool placement",
                            "approval_timing": "none",
                            "executable": false
                        }),
                        "{backend} {}",
                        call["site"]
                    );
                }
            }
        }
    }
    inputs(root, MIGRATED);
    let report = document(root, &args);
    for call in report["calls"].as_array().unwrap() {
        let tools = call["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        for tool in tools {
            assert_eq!(tool["route"]["kind"], "none");
            assert_eq!(tool["route"]["readiness"], "unavailable");
        }
    }
}
