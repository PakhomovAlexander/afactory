//! The reviewed typed Worker fixture shared by hermetic planning and the live smoke.

use super::{ID, Machine, PROVIDERS, document, fixture_fs, write_registry};
use af_contracts::schema_versions::TASK_INSPECTION_FILE;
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
        let model = match kind {
            "claude" => "claude-fable-5-1",
            "codex" => "gpt-6.2-sol",
            "antigravity" => "gemini-4-neon-high",
            "pi" => "o3",
            _ => panic!("missing planning fixture for {kind}"),
        };
        let plan = |repo: &Path| {
            machine
                .process(&path)
                .current_dir(repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("AF_STORAGE__MIN_FREE_BYTES", "0B")
                .args([
                    "task",
                    "plan",
                    "--file",
                    "task.json",
                    "--input-json",
                    "note=note.json",
                    "--state",
                ])
                .arg(repo.with_extension("store"))
                .arg("--json")
                .output()
                .unwrap()
        };
        let mut fixture = Fixture {
            id: ID,
            kind,
            model,
            effort: "high",
            distinct_principals: kind != "antigravity",
            projection: Projection::Strict,
        };
        for projection in [
            Projection::Strict,
            Projection::KernelOnly,
            Projection::Malformed,
        ] {
            fixture.projection = projection;
            let repo = fixture.commit(machine.root.path());
            let output = plan(&repo);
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
            }
        }
        if kind == "antigravity" {
            fixture.projection = Projection::Strict;
            fixture.distinct_principals = true;
            let root = machine.root.path().join("require-principal");
            let output = plan(&fixture.commit(&root));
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
