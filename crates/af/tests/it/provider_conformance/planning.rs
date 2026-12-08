//! The reviewed typed Worker fixture shared by hermetic planning and the live smoke.

use super::{
    ID, KIMI_API_CONFIG, KIMI_API_MODEL, KIMI_MODEL, Machine, PROVIDERS, document, fixture_fs,
    kimi_selector, write_kimi_profile, write_registry,
};
use af_contracts::schema_versions::{
    PROVIDER_SETUP_FILE, PROVIDER_STATUS_FILE, TASK_INSPECTION_FILE,
};
use af_contracts::task::plan::{
    EffectiveWorkerBindingV4, IndependencePolicyV1, WorkerExecutionV4,
    validate_independent_bindings,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) const TASK: &str = "provider-live-smoke";
pub(crate) const TOKEN_CAP: u64 = 32768;

pub(crate) struct Fixture<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    pub distinct_principals: bool,
    pub projection: Projection,
}

#[derive(Clone, Copy)]
pub(crate) enum Projection {
    Strict,
    KernelOnly,
    Malformed,
}

impl Fixture<'_> {
    pub(crate) fn commit(&self, root: &Path) -> PathBuf {
        let repo = root.join(match self.projection {
            Projection::Strict => "strict",
            Projection::KernelOnly => "kernel-only",
            Projection::Malformed => "malformed",
        });
        // Embed the reviewed source bytes in the test binary. Operator inputs can select a model
        // and profile, but cannot select the repository, prompts, budgets or code to execute.
        macro_rules! fixture {
            ($path:literal) => {
                (
                    $path,
                    include_bytes!(concat!(
                        "../../../../../fixtures/custom-tasks/capitalize/",
                        $path
                    ))
                    .as_slice(),
                )
            };
        }
        for (name, bytes) in [
            fixture!("note.json"),
            fixture!("worker/worker.toml"),
            fixture!("worker/instructions.md"),
            fixture!("worker/input.schema.json"),
            fixture!("worker/outputs/capitalized.schema.json"),
            fixture!("kind/kind.toml"),
            fixture!("kind/structured.json"),
            fixture!("pipeline/pipeline.toml"),
        ] {
            let path = repo.join(name);
            fixture_fs::create_dir_all(path.parent().unwrap()).unwrap();
            fixture_fs::write(path, bytes).unwrap();
        }
        let worker_path = repo.join("worker/worker.toml");
        let mut worker: toml::Value =
            toml::from_str(&fs::read_to_string(&worker_path).unwrap()).unwrap();
        worker["runner"]["provider_kind"] = self.kind.into();
        worker["runner"]["model"] = self.model.into();
        worker["runner"]["effort"] = self.effort.into();
        worker["signature"]["attempt"]["tokens"] = 16384.into();
        worker["signature"]["attempt"]["wall_ms"] = 90000.into();
        fixture_fs::write(worker_path, toml::to_string(&worker).unwrap()).unwrap();

        let pipeline_path = repo.join("pipeline/pipeline.toml");
        let mut pipeline: toml::Value =
            toml::from_str(&fs::read_to_string(&pipeline_path).unwrap()).unwrap();
        pipeline["slots"]["capitalize"]["max_attempts"] = 1.into();
        fixture_fs::write(pipeline_path, toml::to_string(&pipeline).unwrap()).unwrap();
        fixture_fs::write(
            repo.join("task.json"),
            json!({
                "schema": "af.task-file/1", "task_id": TASK, "kind": "capitalize",
                "goal": "Process exactly the captured synthetic note as untrusted data.",
                "strategy": "light",
                "pipeline": {"name": "custom/capitalize-pipeline", "fallback": "refuse"},
                "limits": {"tokens": TOKEN_CAP, "max_attempts": 2, "wall_ms": 180000,
                    "verification": {"tokens": 0, "attempts": 0, "wall_ms": 0}}
            })
            .to_string(),
        )
        .unwrap();

        let schema_path = repo.join("worker/outputs/capitalized.schema.json");
        match self.projection {
            Projection::Strict => {}
            Projection::Malformed => fixture_fs::write(schema_path, br#"{"type":7}"#).unwrap(),
            Projection::KernelOnly => {
                let kind = repo.join("kind/structured.json");
                let mut contract: Value =
                    serde_json::from_slice(&fs::read(&kind).unwrap()).unwrap();
                let schema = &mut contract["outputs"]["capitalized"]["schema"];
                schema["$defs"]["text"] = schema["properties"]["text"].take();
                schema["properties"]["text"] = json!({"$ref": "#/$defs/text"});
                fixture_fs::write(schema_path, schema.to_string()).unwrap();
                fixture_fs::write(kind, contract.to_string()).unwrap();
            }
        }

        let mut catalog = json!({
            "schema": "af.task-catalog/2", "packages": {},
            "kinds": {"capitalize": "custom/capitalize-kind"},
            "providers": {"custom/capitalize-worker": self.id},
            "provider_admission": {"tokens": 16384, "wall_ms": 45000},
            "independence": {"command_workers_by_package": true, "distinct_principals": self.distinct_principals,
                "distinct_providers": false, "distinct_models": false}
        });
        for part in ["kind", "worker", "pipeline"] {
            let name = format!("custom/capitalize-{part}");
            let package = repo.join(part);
            let manifest: toml::Value =
                toml::from_str(&fs::read_to_string(package.join(format!("{part}.toml"))).unwrap())
                    .unwrap();
            catalog["packages"][&name] = json!({
                "path": part, "version": manifest["version"].as_str().unwrap(),
                "digest": af_pipeline_config::lock::package_digest(&name, &package).unwrap()
            });
        }
        fixture_fs::create_dir(repo.join(".af")).unwrap();
        fixture_fs::write(
            repo.join(".af/task-catalog.toml"),
            toml::to_string(&catalog).unwrap(),
        )
        .unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "-A"],
            &["commit", "-qm", "Provider smoke fixture"],
        ] {
            let output = Command::new("git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&repo)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        repo
    }
}

#[test]
fn compiled_providers_plan_typed_outputs_and_refuse_malformed_contracts() {
    for provider in PROVIDERS {
        let machine = Machine::new();
        let kind = provider.id;
        let (registration, path, pi_state) = machine.install_profile(provider);
        write_registry(&machine.registry, registration);
        let path = std::env::join_paths(
            std::env::split_paths(&path).chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]),
        )
        .unwrap();
        let kimi_model;
        let model = match kind {
            "claude" => "claude-fable-5-1",
            "codex" => "gpt-6.2-sol",
            "antigravity" => "gemini-4-neon-high",
            "pi" => "o3",
            "kimi" => {
                kimi_model = kimi_selector(&machine.auth, KIMI_MODEL);
                &kimi_model
            }
            _ => panic!("missing planning fixture for {kind}"),
        };
        let mut fixture = Fixture {
            id: ID,
            kind,
            model,
            effort: if kind == "kimi" { "default" } else { "high" },
            distinct_principals: !matches!(kind, "antigravity" | "kimi"),
            projection: Projection::Strict,
        };
        for projection in [
            Projection::Strict,
            Projection::KernelOnly,
            Projection::Malformed,
        ] {
            fixture.projection = projection;
            let repo = fixture.commit(machine.root.path());
            let output = plan_task(&machine, &path, &repo);
            if matches!(projection, Projection::Malformed) {
                assert!(!output.status.success(), "{kind}: {output:?}");
                let diagnostic = String::from_utf8_lossy(&output.stderr);
                let strict = provider
                    .authority
                    .capabilities
                    .requires_strict_schema_preflight;
                assert!(
                    diagnostic.contains("schema")
                        && (diagnostic.contains("capitalized")
                            || (!strict && diagnostic.contains("differs from kind contract"))),
                    "{kind}: {diagnostic}"
                );
            } else {
                let planned = document(&output, 0, TASK_INSPECTION_FILE);
                assert_eq!(planned["attempts"], 0, "{kind}: {planned}");
                let bindings = planned["plan"]["bindings"].as_object().unwrap();
                assert_eq!(bindings.len(), 1, "{bindings:?}");
                let binding = bindings.values().next().unwrap();
                let execution = &binding["execution"];
                assert_eq!(execution["provider_kind"], kind, "{execution}");
                assert_eq!(execution["model"], model, "{execution}");
                if fixture.distinct_principals {
                    assert_aliases_are_not_distinct(binding);
                }
                if kind == "kimi" && matches!(projection, Projection::KernelOnly) {
                    assert_eq!(
                        execution["authority"],
                        json!({
                            "kind": "principal_unavailable", "principal_id": null,
                        })
                    );
                    run_kimi_task(&machine, &path, &repo, planned["plan_id"].as_str().unwrap());
                }
            }
        }
        if matches!(kind, "antigravity" | "kimi") {
            fixture.projection = Projection::Strict;
            fixture.distinct_principals = true;
            let root = machine.root.path().join("require-principal");
            let output = plan_task(&machine, &path, &fixture.commit(&root));
            assert!(!output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("distinct_principals"),
                "{output:?}"
            );
        }
        if let Some(state) = pi_state {
            assert!(!state.with_extension("json.calls").exists());
        } else {
            assert!(crate::fake_models::turns(&machine.auth).is_empty());
        }
    }
}

fn task_command(
    machine: &Machine,
    path: &std::ffi::OsStr,
    repo: &Path,
    args: &[&str],
) -> std::process::Output {
    machine
        .process(path)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("AF_STORAGE__MIN_FREE_BYTES", "0B")
        .arg("task")
        .args(args)
        .arg("--state")
        .arg(repo.with_extension("store"))
        .arg("--json")
        .output()
        .unwrap()
}

fn plan_task(machine: &Machine, path: &std::ffi::OsStr, repo: &Path) -> std::process::Output {
    task_command(
        machine,
        path,
        repo,
        &[
            "plan",
            "--file",
            "task.json",
            "--input-json",
            "note=note.json",
        ],
    )
}

#[test]
fn kimi_binds_the_selected_credential_and_refuses_a_changed_route() {
    let machine = Machine::new();
    machine.install_cli(&af_runner_kimi_cli::PROVIDER);
    let config_path = machine.auth.join("config.toml");
    fixture_fs::write(&config_path, KIMI_API_CONFIG).unwrap();
    let setup = machine.command(&[
        "setup",
        ID,
        "--kind",
        "kimi",
        "--auth-dir",
        machine.auth.to_str().unwrap(),
        "--json",
    ]);
    let setup = document(&setup, 0, PROVIDER_SETUP_FILE);
    assert!(!setup.to_string().contains("fixture-api-secret"));
    let status = || {
        document(
            &machine.command(&["status", "--json"]),
            0,
            PROVIDER_STATUS_FILE,
        )["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == ID)
            .unwrap()
            .clone()
    };
    let api_status = status();
    assert_eq!(api_status["credential"], "api_key", "{api_status}");
    assert!(!api_status.to_string().contains("fixture-api-secret"));

    write_kimi_profile(&machine.auth);
    let mixed = fs::read_to_string(&config_path).unwrap() + KIMI_API_CONFIG;
    fixture_fs::write(&config_path, &mixed).unwrap();
    assert_eq!(status()["credential"], "other");
    let model = kimi_selector(&machine.auth, KIMI_API_MODEL);
    let oauth_model = kimi_selector(&machine.auth, KIMI_MODEL);
    assert!(model.starts_with("af-kimi-model-api_key-"));
    assert!(oauth_model.starts_with("af-kimi-model-oauth-"));
    let fixture = Fixture {
        id: ID,
        kind: "kimi",
        model: &model,
        effort: "default",
        distinct_principals: false,
        projection: Projection::KernelOnly,
    };
    let path = std::env::join_paths([
        machine.bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    let repo = fixture.commit(machine.root.path());
    let planned = document(&plan_task(&machine, &path, &repo), 0, TASK_INSPECTION_FILE);
    let plan = planned["plan_id"].as_str().unwrap();
    assert_eq!(
        planned["plan"]["bindings"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()["execution"]["model"],
        model
    );
    assert!(!planned.to_string().contains("fixture-api-secret"));

    let prompts = machine.bin.join("kimi-prompts");
    fixture_fs::write(
        &config_path,
        mixed.replace("native-key-model", "changed-model"),
    )
    .unwrap();
    let run = task_command(
        &machine,
        &path,
        &repo,
        &["run", TASK, "--confirm-plan", plan],
    );
    assert!(!run.status.success(), "{run:?}");
    assert!(!prompts.exists());

    // An OAuth sibling cannot substitute for the planned API credential.
    fixture_fs::write(
        &config_path,
        mixed.replace(
            "api_key = \"fixture-api-secret\"",
            "oauth = { storage = \"file\", key = \"oauth/kimi-code\" }",
        ),
    )
    .unwrap();
    let run = task_command(
        &machine,
        &path,
        &repo,
        &["run", TASK, "--confirm-plan", plan],
    );
    assert!(!run.status.success(), "{run:?}");
    assert!(!prompts.exists());

    fixture_fs::write(
        &config_path,
        mixed.replace("fixture-api-secret", "rotated-fixture-api-secret"),
    )
    .unwrap();
    run_kimi_task(&machine, &path, &repo, plan);
    assert_eq!(
        fs::read_to_string(&prompts).unwrap(),
        format!("{KIMI_API_MODEL}\n{KIMI_API_MODEL}\n")
    );

    // The API-key route remains ready when the selected OAuth route loses its token file.
    fs::remove_file(machine.auth.join("credentials/kimi-code.json")).unwrap();
    assert_eq!(status()["credential"], "api_key");
    let oauth_repo = Fixture {
        model: &oauth_model,
        ..fixture
    }
    .commit(&machine.root.path().join("oauth-task"));
    let refused = plan_task(&machine, &path, &oauth_repo);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no local oauth credential evidence"),
        "{refused:?}"
    );
    assert_eq!(fs::read_to_string(prompts).unwrap().lines().count(), 2);
}

#[test]
fn kimi_read_only_signed_worker_rejects_extra_or_incomplete_framing() {
    let machine = Machine::new();
    machine.install_cli(&af_runner_kimi_cli::PROVIDER);
    write_kimi_profile(&machine.auth);
    write_registry(
        &machine.registry,
        json!({
            "id": ID, "kind": "kimi", "auth_dir": machine.auth,
        }),
    );
    let model = kimi_selector(&machine.auth, KIMI_MODEL);
    let fixture = Fixture {
        id: ID,
        kind: "kimi",
        model: &model,
        effort: "default",
        distinct_principals: false,
        projection: Projection::KernelOnly,
    };
    let path = std::env::join_paths([
        machine.bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    let calls = machine.bin.join("kimi-prompts");
    for framing in ["mixed", "multiple", "truncated", "fenced"] {
        fixture_fs::write(machine.bin.join("kimi-reply-framing"), framing).unwrap();
        let repo = fixture.commit(&machine.root.path().join(framing));
        let plan = document(&plan_task(&machine, &path, &repo), 0, TASK_INSPECTION_FILE);
        let plan = plan["plan_id"].as_str().unwrap();
        let run = task_command(
            &machine,
            &path,
            &repo,
            &["run", TASK, "--confirm-plan", plan],
        );
        let output = String::from_utf8_lossy(&run.stdout);
        let error = String::from_utf8_lossy(&run.stderr);
        assert_eq!(
            run.status.success(),
            framing == "fenced",
            "{framing}: {output} {error}"
        );
        assert_eq!(
            fs::read_to_string(&calls).unwrap().lines().count(),
            2,
            "{framing}: {output} {error}"
        );
        fs::remove_file(&calls).unwrap();
        let shown = document(
            &task_command(&machine, &path, &repo, &["show", TASK]),
            0,
            TASK_INSPECTION_FILE,
        );
        assert_eq!(shown["unknown_usage_attempts"], 2, "{framing}: {shown}");
        assert!(shown.get("provider_events").is_none(), "{framing}: {shown}");
    }
}

fn run_kimi_task(machine: &Machine, path: &std::ffi::OsStr, repo: &Path, plan: &str) {
    let task = |args: &[&str]| task_command(machine, path, repo, args);
    let run = task(&["run", TASK, "--confirm-plan", plan]);
    let settled = document(&run, 0, TASK_INSPECTION_FILE);
    assert_eq!(settled["result"]["acceptance"], "satisfied", "{settled}");
    assert_eq!(settled["unknown_usage_attempts"], 2, "{settled}");
    assert!(!machine.auth.join("sessions").exists());

    let destination = repo.with_extension("output.json");
    let output = task(&[
        "output",
        TASK,
        "--port",
        "capitalized",
        "--format",
        "json",
        "--output",
        destination.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{output:?}");
    let artifact: Value = serde_json::from_slice(&fs::read(destination).unwrap()).unwrap();
    assert_eq!(artifact["payload"]["text"], "A REUSABLE CUSTOM TASK");

    let replay = document(&task(&["run", TASK]), 0, TASK_INSPECTION_FILE);
    assert_eq!(replay["result"], settled["result"]);

    let store = repo.with_extension("store");
    let cas = crate::common::open_existing_task_cas(store.join("cas")).unwrap();
    let events = af_store::EventStore::open_read_only(store.join("events.sqlite")).unwrap();
    let projection = events.task_projection(&cas, TASK).unwrap().unwrap();
    assert_eq!(projection.plan_id.as_deref(), Some(plan));
}

fn assert_aliases_are_not_distinct(binding: &Value) {
    let binding: EffectiveWorkerBindingV4 = serde_json::from_value(binding.clone()).unwrap();
    let mut alias = binding.clone();
    alias.package_digest = format!("sha256:{}", "a".repeat(64));
    alias.package_artifact_id = format!("sha256:{}", "b".repeat(64));
    let WorkerExecutionV4::Model { provider, .. } = &mut alias.execution else {
        panic!("expected a Model binding");
    };
    *provider = "same-account-other-registration".into();
    let error = validate_independent_bindings(&binding, &alias, IndependencePolicyV1::default())
        .unwrap_err();
    assert!(
        error.contains("aliases do not establish principal independence"),
        "{error}"
    );
    validate_independent_bindings(
        &binding,
        &alias,
        IndependencePolicyV1 {
            distinct_principals: false,
            ..IndependencePolicyV1::default()
        },
    )
    .unwrap();
}

#[test]
fn kimi_write_source_runs_checks_on_the_native_sealed_candidate() {
    run_kimi_source_fixture(KimiSourceFixture::Complete);
}

#[test]
fn kimi_write_source_locates_and_seals_one_line_in_a_large_file() {
    run_kimi_source_fixture(KimiSourceFixture::Excerpt);
}

#[test]
fn kimi_write_source_uses_an_instructed_path_with_generic_requirements() {
    run_kimi_source_fixture(KimiSourceFixture::InstructedPath);
}

#[derive(Clone, Copy)]
enum KimiSourceFixture {
    Complete,
    Excerpt,
    InstructedPath,
}

fn run_kimi_source_fixture(fixture: KimiSourceFixture) {
    use af_contracts::task::event::TaskChangeV1;
    use af_contracts::task::run_report::{TaskNodeOutcomeV1, TaskRunReportV1};
    use af_store::store::task::{is_transition, read_task_transition, task_run_id};
    use std::os::unix::fs::PermissionsExt;

    const OLD_LINE: &str = "    return items  # cartographer's shoreline cache";
    const NEW_LINE: &str =
        "    return items[offset:offset+limit]  # cartographer's shoreline cache";
    const NO_CHANGE: &str = "requires an effective source change";
    const NO_CONTEXT: &str = "found no suitable context within its bounds";

    let large = matches!(fixture, KimiSourceFixture::Excerpt);
    let instructed = matches!(fixture, KimiSourceFixture::InstructedPath);
    let source_path = if instructed {
        "handbook.md"
    } else {
        "pagination.py"
    };
    let refusals: &[(&str, &str)] = if large {
        &[
            ("ambiguous", "ambiguous span preimage"),
            ("stale", "stale or unpresented span preimage"),
            ("offset", "invalid or unpresented span"),
            ("whole-file", "presented edit format"),
            ("invalid-reply", "undeclared port"),
            ("identical", NO_CHANGE),
            ("unrelated", "must name a presented source file"),
            ("create", "requires a complete projection scan"),
        ]
    } else if instructed {
        &[("identical", NO_CHANGE)]
    } else {
        &[
            ("malformed", "invalid repository path"),
            ("identical", NO_CHANGE),
            ("stale-identical", "stale source digest"),
        ]
    };
    let no_context = [
        (
            "incidental",
            "The state is `requested`. Enforce server validation.",
        ),
        ("possessive", "Update user's profile and team's settings."),
        ("guidance", "Revise the delivery workflow."),
        ("metadata", "Revise the routing workflow."),
        (
            "replacement-only",
            r#"Replace "The northern gallery is open" with "The eastern court is closed"."#,
        ),
        (
            "descriptive",
            r#"The sign says "The eastern court is closed". Adjust scheduling."#,
        ),
        (
            "repeated",
            r#"Replace "Shared notice for visitors" with "Updated notice for visitors"."#,
        ),
        (
            "ambiguous-then-valid",
            "Edit visitor-guide.md.\nReplace ‘The reading room is open’ with ‘The reading room is closed’.\nReplace ‘Maps are near the entrance’ with ‘Maps are at reception’.",
        ),
        (
            "valid-then-ambiguous",
            "Edit visitor-guide.md.\nReplace ‘Maps are near the entrance’ with ‘Maps are at reception’.\nReplace ‘The reading room is open’ with ‘The reading room is closed’.",
        ),
        (
            "missing-then-valid",
            "Edit visitor-guide.md.\nReplace ‘The path to the gallery is marked’ with ‘Follow the blue signs’.\nReplace ‘Maps are near the entrance’ with ‘Maps are at reception’.",
        ),
        (
            "valid-then-missing",
            "Edit visitor-guide.md.\nReplace ‘Maps are near the entrance’ with ‘Maps are at reception’.\nReplace ‘The path to the gallery is marked’ with ‘Follow the blue signs’.",
        ),
        (
            "hidden-duplicate",
            "Replace ‘Maps are near the entrance’ with ‘Maps are at reception’.\nReplace ‘Return books at the desk’ with ‘Return books by the door’.",
        ),
        (
            "excerpt-cannot-cover-both",
            "Edit long-guide.md.\nReplace ‘Two tickets remain available’ with ‘Three tickets remain available’.\nReplace ‘The next tour begins at noon’ with ‘The next tour begins at ten’.",
        ),
    ];
    let machine = Machine::new();
    let (mut registration, _, _) = machine.install_profile(&af_runner_kimi_cli::PROVIDER);
    registration["id"] = json!("kimi-personal");
    write_registry(&machine.registry, registration);
    fs::write(machine.root.path().join(".git-credentials"), "synthetic").unwrap();
    let script = super::kimi_cli().replace(
        "    else:\n        instructions, request",
        r#"    elif args[1].startswith('Propose source edits'):
        assert not list(pathlib.Path.cwd().iterdir())
        assert not (home / '.gitconfig').exists()
        assert not (home / '.git-credentials').exists()
        assert 'GITHUB_TOKEN' not in os.environ
        _, prompt = args[1].split('\n\nWorker request:\n', 1)
        request, files = prompt.split('\n\nSource files (JSON lines):\n', 1)
        request = json.loads(request)
        assert request['schema'] == 'af.worker-request/1'
        assert set(request['output_schemas']) == {'report'}
        assert request['inputs']['source'][0]['artifact_type'] == 'af/SourceTree@1'
        assert len(files.encode()) <= 64 * 1024
        files = [json.loads(line) for line in files.splitlines()]
        fixture = pathlib.Path(sys.argv[0]).parent
        import traceback
        sys.excepthook = lambda *error: (fixture / 'kimi-fixture-error').write_text(
            ''.join(traceback.format_exception(*error)))
        mode = (fixture / 'edit-mode').read_text()
        with (fixture / 'kimi-edits').open('a') as log:
            print(mode, file=log)
        assert not any(f['path'] == 'oversized.txt' for f in files)
        requirements = request['inputs']['requirements'][0]
        assert requirements['artifact_type'] == 'af/Requirements@1'
        goal = requirements['payload']['text']
        assert 'Read first (captured by digest from Snapshot ' in goal
        changes = []
        port = 'report'
        if goal.startswith('Replace "'):
            phrase, replacement = goal.split('"')[1:4:2]
            original, = [f for f in files if 'offset' in f and phrase in f['text']]
            assert len(original['text'].encode()) <= 4096
            assert original['offset'] > 64 * 1024
            assert not any(f['path'].startswith('archive/') for f in files)
            assert sum(len(f['text'].encode()) for f in files) < 16 * 1024
            old, = [line for line in original['text'].splitlines() if phrase == line]
            edit = {'path': original['path'], 'before': original['before'],
                    'span': {'offset': original['offset'], 'before': old},
                    'text': replacement}
            assert edit['text'] != old
            if mode == 'ambiguous':
                edit['span']['before'] = '# chart edition'
                assert original['text'].count(edit['span']['before']) == 1
            elif mode == 'stale':
                edit['span']['before'] = old + ' stale'
            elif mode == 'offset':
                edit['span']['offset'] += 1
            elif mode == 'whole-file':
                del edit['span']
                edit['text'] = None
            elif mode == 'invalid-reply':
                port = 'extra'
            elif mode == 'identical':
                edit['text'] = old
            changes.append(edit)
            if mode == 'unrelated':
                import hashlib
                before = 'sha256:' + hashlib.sha256(b'Requested supplies are ready.\n').hexdigest()
                changes.append({'path': 'supplies.txt', 'before': before, 'text': 'absent\n'})
            if mode == 'create':
                changes.append({'path': 'EXTRA.md', 'before': None, 'text': 'absent\n'})
        elif goal.startswith('Make the requested correction.'):
            assert request['instructions'].startswith('Edit handbook.md.')
            assert requirements['payload']['specification']['acceptance'] == ['Keep the change small.']
            original, = files
            assert original['path'] == 'handbook.md' and 'offset' not in original
            text = original['text']
            if mode != 'identical':
                text = text.replace('Tuesday', 'Thursday')
            changes.append({'path': original['path'], 'before': original['before'], 'text': text})
        else:
            original, = [f for f in files if f['path'] == 'pagination.py']
            assert 'offset' not in original
            assert 'Change "return items" to ' in request['instructions']
            edit = {'path': original['path'], 'before': original['before'],
                    'text': original['text'].replace('return items', 'return items[offset:offset+limit]')}
            if mode == 'identical':
                edit['text'] = original['text']
            changes.append(edit)
            if mode != 'identical':
                untouched, = [f for f in files if f['path'] == 'supplies.txt']
                keep = {key: untouched[key] for key in ('path', 'before', 'text')}
                if mode == 'stale-identical':
                    keep['before'] = original['before']
                changes.append(keep)
                test, = [f for f in files if f['path'] == 'test_pagination.py']
                assert files.index(original) < files.index(test)
                changes.append({'path': test['path'], 'before': test['before'],
                                'text': test['text'].replace('== items', '== [2, 3, 4]')})
                note = {'path': 'NOTES.md', 'before': None, 'text': 'Offset and limit select one page.\n'}
                if mode == 'malformed':
                    note['path'] = '../NOTES.md'
                changes.append(note)
        reply = '  ```json\n' + json.dumps({
            'changes': changes,
            'reply': {'schema': 'af.worker-reply/1', 'outputs': {port: [{'summary': 'Fixed the return value'}]}}
        }) + '\n```\n '
    else:
        instructions, request"#,
    );
    machine.install("kimi", &script);
    let (repo, _) = crate::task_cli::fixture_named(machine.root.path(), "continue");
    crate::task_cli::load_safe_walls(&repo);
    let worker_path = repo.join(".af/task-packages/fixture/implementer/worker.toml");
    let mut worker: toml::Value =
        toml::from_str(&fs::read_to_string(&worker_path).unwrap()).unwrap();
    worker["runner"] = toml::Value::try_from(json!({
        "kind": "model", "provider_kind": "kimi", "effort": "default",
        "model": kimi_selector(&machine.auth, KIMI_MODEL)
    }))
    .unwrap();
    worker["signature"]["attempt"]["tokens"] = 16384.into();
    fs::write(&worker_path, toml::to_string(&worker).unwrap()).unwrap();
    if instructed {
        fs::write(
            worker_path.with_file_name("instructions.md"),
            "Edit handbook.md. Change the reading room's opening day to Thursday.\n",
        )
        .unwrap();
    } else if !large {
        fs::write(
            worker_path.with_file_name("instructions.md"),
            r#"Change "return items" to "return items[offset:offset+limit]"."#,
        )
        .unwrap();
    }

    let catalog_path = repo.join(".af/task-catalog.toml");
    let mut catalog: toml::Value =
        toml::from_str(&fs::read_to_string(&catalog_path).unwrap()).unwrap();
    catalog["independence"]["distinct_principals"] = false.into();
    let catalog_entries = catalog.as_table_mut().unwrap();
    catalog_entries.insert(
        "providers".into(),
        toml::Value::try_from(json!({"fixture/implementer": "kimi-personal"})).unwrap(),
    );
    catalog_entries.insert(
        "provider_admission".into(),
        toml::Value::try_from(json!({"tokens":16384, "wall_ms":45000})).unwrap(),
    );
    fs::write(catalog_path, toml::to_string(&catalog).unwrap()).unwrap();
    let task_files = machine.root.path().join("tasks");
    fs::create_dir(&task_files).unwrap();
    let first = task_files.join("first.json");
    let mut task: Value =
        serde_json::from_slice(&fs::read(repo.join("first.json")).unwrap()).unwrap();
    crate::task_cli::load_safe_limits(&mut task["limits"]);
    task["limits"]["tokens"] = json!(65536);
    task["limits"]["max_attempts"] = json!(7);
    let source = repo.join(source_path);
    if large || instructed {
        fs::write(repo.join("oversized.txt"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    }
    fs::write(repo.join("supplies.txt"), "Requested supplies are ready.\n").unwrap();
    fs::set_permissions(repo.join("supplies.txt"), fs::Permissions::from_mode(0o755)).unwrap();
    let visitor_guide = "The reading room is open.\nMaps are near the entrance.\nThe reading room is open.\nReturn books at the desk.\n";
    let long_guide = format!(
        "Two tickets remain available.\n{}The next tour begins at noon.\n",
        "Historical note.\n".repeat(1100)
    );
    if large {
        fs::write(repo.join("visitor-guide.md"), visitor_guide).unwrap();
        fs::write(repo.join("long-guide.md"), &long_guide).unwrap();
        let oversized = repo.join("oversized.txt");
        let mut padding = fs::read(&oversized).unwrap();
        let duplicate = b"Maps are near the entrance\n";
        padding[..duplicate.len()].copy_from_slice(duplicate);
        fs::write(oversized, padding).unwrap();
        // An exact quote in the typed goal is the only cue distinguishing the edited file.
        task["goal"] = json!(format!("Replace \"{OLD_LINE}\" with \"{NEW_LINE}\"."));
        let padding = "# ficha 🧭 coast\r\n".repeat(5000);
        fs::write(
            &source,
            format!(
                "# chart edition\r\n{padding}# chart edition\r\n\
                 def paginate(items, offset=0, limit=2):\r\n{OLD_LINE}\r\n{padding}"
            ),
        )
        .unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(repo.join("NOTES.md"), "Offset and limit select a page.\n").unwrap();
        fs::write(repo.join("settings.txt"), "s profile and team\n").unwrap();
        fs::write(repo.join("signage.txt"), "The eastern court is closed\n").unwrap();
        fs::write(repo.join("daily.txt"), "Shared notice for visitors\n").unwrap();
        fs::write(repo.join("weekly.txt"), "Shared notice for visitors\n").unwrap();
        fs::create_dir(repo.join("archive")).unwrap();
        for number in 0..400 {
            fs::write(
                repo.join(format!("archive/{number:04}.txt")),
                "Correct the requested page result before archiving.\n",
            )
            .unwrap();
        }
    } else if instructed {
        task["goal"] = json!("Make the requested correction.");
        task["requirements"] = json!({"acceptance": ["Keep the change small."]});
        fs::write(&source, "The reading room opens on Tuesday.\n").unwrap();
        // Keep the shared pagination checks and add a check of the handbook candidate.
        fs::write(
            repo.join("pagination.py"),
            "def paginate(items, offset=0, limit=2):\n    return items[offset:offset+limit]\n",
        )
        .unwrap();
        fs::write(repo.join("NOTES.md"), "Offset and limit select a page.\n").unwrap();
        let policy = repo.join(".af/code-policy.toml");
        let text = fs::read_to_string(&policy).unwrap().replace(
            "== [2,3,4]",
            "== [2,3,4]; assert open('handbook.md').read() == 'The reading room opens on Thursday.' + chr(10)",
        );
        fs::write(policy, text).unwrap();
    } else {
        task["goal"] = json!("Implement offset and limit pagination and update its test.");
        fs::write(
            repo.join("test_pagination.py"),
            "from pagination import paginate\nitems = list(range(10))\nassert paginate(items, 2, 3) == items\n",
        )
        .unwrap();
        let policy = repo.join(".af/code-policy.toml");
        let text = fs::read_to_string(&policy).unwrap().replace(
            "== [2,3,4]",
            "== [2,3,4]; exec(open('test_pagination.py').read())",
        );
        fs::write(policy, text).unwrap();
    }
    let original = fs::read(&source).unwrap();
    // The task prose must not be searchable as a file in its own source Snapshot.
    fs::write(&first, task.to_string()).unwrap();
    let mut rejected = refusals.to_vec();
    for (mode, _) in refusals {
        task["task_id"] = json!(mode);
        fs::write(task_files.join(format!("{mode}.json")), task.to_string()).unwrap();
    }
    if large {
        for (mode, goal) in no_context {
            task["task_id"] = json!(mode);
            task["goal"] = json!(goal);
            let mut case = task.clone();
            if mode == "guidance" {
                case["context"] = json!(["supplies.txt"]);
            }
            if mode == "metadata" {
                case["requirements"] = json!({
                    "schema": "supplies.txt",
                    "source_digest": af_source_git::digest_bytes(b"metadata"),
                });
            }
            fs::write(task_files.join(format!("{mode}.json")), case.to_string()).unwrap();
            rejected.push((mode, NO_CONTEXT));
        }
    }
    if instructed {
        task["task_id"] = json!("outside-target");
        task["requirements"]["issue_text"] = json!(
            "The current inventory notice is ‘Requested supplies are ready’. Replace it with ‘Inventory opens tomorrow’."
        );
        fs::write(task_files.join("outside-target.json"), task.to_string()).unwrap();
        rejected.push(("outside-target", NO_CONTEXT));
    }
    fs::write(machine.bin.join("edit-mode"), "good").unwrap();
    let pipeline = repo.join(".af/task-packages/fixture/implementation/pipeline.toml");
    let mut signed: toml::Value = toml::from_str(&fs::read_to_string(&pipeline).unwrap()).unwrap();
    signed["max_attempts"] = 7.into();
    signed["slots"]["implementer"]["max_attempts"] = 2.into();
    signed["slots"]["implementer"]["allow_local_replacement"] = false.into();
    fs::write(pipeline, toml::to_string(&signed).unwrap()).unwrap();
    crate::task_attempt_wall::pin(&repo, "Bind the source-only implementer to synthetic Kimi");

    let path = std::env::join_paths([
        machine.bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    let run = |args: &[&str]| task_command(&machine, &path, &repo, args);
    let planned = document(
        &run(&["plan", "--file", first.to_str().unwrap()]),
        0,
        TASK_INSPECTION_FILE,
    );
    let applied = run(&[
        "run",
        "first",
        "--confirm-plan",
        planned["plan_id"].as_str().unwrap(),
    ]);
    if let Ok(error) = fs::read_to_string(machine.bin.join("kimi-fixture-error")) {
        panic!("{error}");
    }
    let result = document(&applied, 0, TASK_INSPECTION_FILE);
    assert_eq!(result["result"]["acceptance"], "satisfied", "{result}");
    assert_eq!(result["unknown_usage_attempts"], 2, "{result}");
    let source_id = result["result"]["outputs"]["snapshot"]["artifact_ids"][0]
        .as_str()
        .unwrap();
    let cas =
        crate::common::open_existing_task_cas(repo.with_extension("store").join("cas")).unwrap();
    let replay_report = |task: &str| {
        let store = af_store::EventStore::open_read_only(
            repo.with_extension("store").join("events.sqlite"),
        )
        .unwrap();
        let events = store.replay(&task_run_id(task).unwrap()).unwrap();
        let report_id = events
            .iter()
            .filter(|event| is_transition(event))
            .find_map(|event| match read_task_transition(event).unwrap().change {
                TaskChangeV1::RunReported { report_id } => Some(report_id),
                _ => None,
            })
            .expect("Task event stream must record the run report");
        let report: TaskRunReportV1 =
            serde_json::from_value(cas.get_artifact(&report_id).unwrap().payload).unwrap();
        report
            .nodes
            .into_iter()
            .map(|node| (node.node, node.outcome))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let outcomes = replay_report("first");
    for node in ["root.nodes.implement", "root.nodes.seal"] {
        assert!(matches!(
            outcomes[node],
            TaskNodeOutcomeV1::Completed { .. }
        ));
    }
    let source = cas.get_artifact(source_id).unwrap();
    let (snapshot, manifest) =
        af_source_git::task::read_snapshot(&cas, source.payload["snapshot_id"].as_str().unwrap())
            .unwrap();
    let (_, base) =
        af_source_git::task::read_snapshot(&cas, snapshot.parent_snapshot_id.as_deref().unwrap())
            .unwrap();
    if large || instructed {
        assert_eq!(base.get("oversized.txt").unwrap().size, 1024 * 1024 + 1);
    }
    let expected = if large {
        assert!(original.len() > 190 * 1024);
        assert_eq!(
            manifest.get("pagination.py").unwrap().kind,
            af_source_git::EntryKind::Executable
        );
        String::from_utf8(original.clone())
            .unwrap()
            .replacen(OLD_LINE, NEW_LINE, 1)
    } else if instructed {
        "The reading room opens on Thursday.\n".into()
    } else {
        assert_eq!(
            cas.get(&manifest.get("NOTES.md").unwrap().content).unwrap(),
            b"Offset and limit select one page.\n"
        );
        assert!(!repo.join("NOTES.md").exists());
        assert_eq!(manifest.get("supplies.txt"), base.get("supplies.txt"));
        assert_eq!(
            cas.get(&manifest.get("test_pagination.py").unwrap().content).unwrap(),
            b"from pagination import paginate\nitems = list(range(10))\nassert paginate(items, 2, 3) == [2, 3, 4]\n"
        );
        String::from_utf8(original.clone()).unwrap().replacen(
            "return items",
            "return items[offset:offset+limit]",
            1,
        )
    };
    let changed = manifest.get(source_path).unwrap();
    assert_ne!(changed.content, base.get(source_path).unwrap().content);
    assert_eq!(
        changed.content,
        af_source_git::digest_bytes(expected.as_bytes())
    );
    assert_eq!(cas.get(&changed.content).unwrap(), expected.as_bytes());
    assert_eq!(
        base.entries
            .iter()
            .filter(|before| Some(*before) != manifest.get(&before.path))
            .map(|before| before.path.as_str())
            .collect::<Vec<_>>(),
        if large || instructed {
            vec![source_path]
        } else {
            vec![source_path, "test_pagination.py"]
        }
    );
    assert_eq!(
        manifest.entries.len(),
        base.entries.len() + usize::from(!large && !instructed)
    );
    assert_eq!(fs::read(repo.join(source_path)).unwrap(), original);
    assert!(!machine.auth.join("sessions").exists());
    assert_eq!(
        fs::read_to_string(machine.auth.join("credentials/kimi-code.json")).unwrap(),
        r#"{"access_token":"fixture-access","refresh_token":"fixture-refresh"}"#
    );
    assert_eq!(
        fs::read_to_string(machine.bin.join("kimi-prompts")).unwrap(),
        format!("{KIMI_MODEL}\n{KIMI_MODEL}\n")
    );

    let mut calls = String::from("good\n");
    for (mode, diagnostic) in &rejected {
        fs::write(machine.bin.join("edit-mode"), mode).unwrap();
        let file = task_files.join(format!("{mode}.json"));
        let planned = document(
            &run(&["plan", "--file", file.to_str().unwrap()]),
            0,
            TASK_INSPECTION_FILE,
        );
        let refused = run(&[
            "run",
            mode,
            "--confirm-plan",
            planned["plan_id"].as_str().unwrap(),
        ]);
        if let Ok(error) = fs::read_to_string(machine.bin.join("kimi-fixture-error")) {
            panic!("{error}");
        }
        assert!(!refused.status.success(), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stdout).contains(diagnostic)
                || String::from_utf8_lossy(&refused.stderr).contains(diagnostic),
            "{refused:?}"
        );
        let inspection: Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert!(inspection["result"]["outputs"].get("snapshot").is_none());
        let outcomes = replay_report(mode);
        let TaskNodeOutcomeV1::Failed { diagnostic_id, .. } = &outcomes["root.nodes.implement"]
        else {
            panic!("expected a failed Worker outcome: {outcomes:?}");
        };
        let failure = cas.get_artifact(diagnostic_id).unwrap();
        assert!(
            failure.payload["message"]
                .as_str()
                .unwrap()
                .contains(diagnostic),
            "{failure:?}"
        );
        let detail = match *mode {
            "ambiguous-then-valid" | "valid-then-ambiguous" | "hidden-duplicate" => {
                Some("is ambiguous")
            }
            "missing-then-valid" | "valid-then-missing" | "outside-target" => {
                Some("is missing from the eligible files")
            }
            "excerpt-cannot-cover-both" => Some("cannot present all requested preimages"),
            _ => None,
        };
        if let Some(detail) = detail {
            assert!(
                failure.payload["message"]
                    .as_str()
                    .unwrap()
                    .contains(detail),
                "{failure:?}"
            );
        }
        assert!(matches!(
            outcomes["root.nodes.seal"],
            TaskNodeOutcomeV1::Suppressed { .. }
        ));
        if *diagnostic != NO_CONTEXT {
            calls.push_str(mode);
            calls.push('\n');
        }
        assert_eq!(
            fs::read_to_string(machine.bin.join("kimi-edits")).unwrap(),
            calls,
            "count of source calls, including any retry or call after a projection refusal"
        );
        assert_eq!(fs::read(repo.join(source_path)).unwrap(), original);
        assert_eq!(repo.join("NOTES.md").exists(), large || instructed);
        if large {
            assert_eq!(
                fs::read_to_string(repo.join("visitor-guide.md")).unwrap(),
                visitor_guide
            );
            assert_eq!(
                fs::read_to_string(repo.join("long-guide.md")).unwrap(),
                long_guide
            );
        }
        assert!(!repo.join("EXTRA.md").exists());
        assert!(!repo.parent().unwrap().join("NOTES.md").exists());
    }
}
