use super::*;
use crate::providers::fixture_fs;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

const CHILD: &str = "providers::driver::fixture::cli::fixture_cli_child";
const ARGV_ENV: &str = "AF_TEST_FIFTH_DRIVER_ARGV";

/// Reexec the unit-test binary so each command sees a private machine and a fresh process.
#[test]
fn fixture_cli_child() {
    if let Ok(argv) = std::env::var(ARGV_ENV) {
        let args: Vec<String> = serde_json::from_str(&argv).unwrap();
        crate::cli_main(std::iter::once("af".into()).chain(args.into_iter().map(Into::into)));
        std::process::exit(0);
    }
}

struct Machine {
    root: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
    auth: PathBuf,
    registry: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = fixture_fs::tempdir().unwrap();
        let home = root.path().join("home");
        let auth = home.join(".fixture-cli");
        let bin = root.path().join("bin");
        fixture_fs::create_dir_all(&auth).unwrap();
        fixture_fs::create_dir(&bin).unwrap();
        let registry = root.path().join("providers.toml");
        Self {
            root,
            home,
            bin,
            auth,
            registry,
        }
    }

    fn install(&self, name: &str, contents: &str) {
        let program = self.bin.join(name);
        fixture_fs::write(&program, contents).unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn install_driver(&self) {
        let help = af_runner_codex::CODEX_INVOCATION
            .flags
            .iter()
            .map(|flag| flag.spelling)
            .collect::<Vec<_>>()
            .join("\n");
        let probe = std::str::from_utf8(af_runner::task::provider::PROBE_INPUT).unwrap();
        self.install(
            KIND,
            &include_str!("native.py")
                .replace("HELP_FLAGS", &json!(help).to_string())
                .replace("ADMISSION_PROBE", &json!(probe).to_string()),
        );
    }

    fn cli(&self, cwd: &Path, args: &[&str]) -> Output {
        let root = self.root.path();
        af_process::reap::output(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD, "--nocapture"])
                .current_dir(cwd)
                .env_clear()
                .env(ARGV_ENV, json!(args).to_string())
                .env("HOME", &self.home)
                .env("AF_TEST_WAKE_ACCOUNT_HOME", &self.home)
                .env("USER", "fixture")
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_STATE_HOME", root.join("state-home"))
                .env("TMPDIR", root)
                .env(
                    "PATH",
                    std::env::join_paths([
                        self.bin.as_path(),
                        Path::new("/usr/bin"),
                        Path::new("/bin"),
                    ])
                    .unwrap(),
                )
                .env("AF_PROVIDERS_FILE", &self.registry)
                .env("AF_SELF_OFFLINE", "1")
                .env("AF_TEST_DETECT_SYSTEM_DIRS", "")
                .env("AF_TEST_PROVIDER_PROBE_TIMEOUT_MS", "120000")
                .env("AF_STORAGE__MIN_FREE_BYTES", "0B"),
        )
        .unwrap()
    }

    fn provider(&self, args: &[&str]) -> Output {
        let args: Vec<_> = std::iter::once("provider")
            .chain(args.iter().copied())
            .collect();
        self.cli(self.root.path(), &args)
    }

    fn add(&self) -> Output {
        self.provider(&[
            "add",
            "fixture-account",
            "--kind",
            KIND,
            "--auth-dir",
            self.auth.to_str().unwrap(),
        ])
    }
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{output:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn document(output: &Output) -> Value {
    // libtest writes a brief prelude before the CLI's stdout.
    let start = output
        .stdout
        .iter()
        .position(|byte| *byte == b'{')
        .unwrap_or_else(|| panic!("Missing JSON document: {output:?}"));
    serde_json::from_slice(&output.stdout[start..]).unwrap()
}

#[test]
fn fifth_kind_is_discoverable_and_registrable_through_the_cli() {
    let machine = Machine::new();
    let help = machine.provider(&["add", "--help"]);
    success(&help);
    assert!(String::from_utf8_lossy(&help.stdout).contains(KIND));
    let unknown = machine.provider(&["detect", "--kind", "unknown-cli", "--json"]);
    assert_eq!(unknown.status.code(), Some(2));

    let missing = document(&machine.provider(&["detect", "--json"]));
    assert_eq!(missing["binaries"], json!([]));
    assert_eq!(
        missing["install"],
        json!([
            {"kind": "claude", "command": "npm install -g @anthropic-ai/claude-code", "docs": "https://code.claude.com/docs/en/setup"},
            {"kind": "codex", "command": "npm install -g @openai/codex", "docs": "https://developers.openai.com/codex/cli"},
            {"kind": "antigravity", "command": "curl -fsSL https://antigravity.google/install.sh | sh", "docs": "https://antigravity.google/docs/getting-started"},
            {"kind": "kimi", "command": "npm install -g @moonshot-ai/kimi-code", "docs": "https://moonshotai.github.io/kimi-code/"},
            {"kind": KIND, "command": INSTALL, "docs": DOCS},
        ])
    );

    machine.install_driver();
    for name in ["claude", "codex", "agy", "kimi"] {
        machine.install(name, "#!/bin/sh\nexit 1\n");
    }
    // A recognized name must be a regular file. Its contents are irrelevant to discovery.
    let marker = machine.auth.join(MARKER);
    fixture_fs::write(machine.auth.join("undeclared"), b"fixture").unwrap();
    symlink("undeclared", &marker).unwrap();
    let linked = document(&machine.provider(&["detect", "--json"]));
    let found: Vec<_> = linked["binaries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["kind"].as_str().unwrap())
        .collect();
    assert_eq!(found, ["claude", "codex", "antigravity", "kimi", KIND]);
    assert_eq!(linked["install"], json!([]));
    assert!(
        linked["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == KIND)
            .all(|row| row["markers"] == json!([]) && row["auth"] != "authenticated"),
        "{linked}"
    );
    fs::remove_file(&marker).unwrap();
    fixture_fs::write(&marker, b"not a credential").unwrap();
    let detected = document(&machine.provider(&["detect", "--kind", KIND, "--json"]));
    assert_eq!(detected["binaries"][0]["kind"], KIND);
    assert_eq!(detected["candidates"][0]["markers"], json!([MARKER]));
    assert_eq!(
        detected["candidates"][0]["auth"], "authenticated",
        "{detected}"
    );
    assert!(
        !machine.registry.exists(),
        "read-only detection created a registry"
    );

    let unreadable = b"invalid registry";
    fixture_fs::write(&machine.registry, unreadable).unwrap();
    let refused = machine.provider(&["detect", "--kind", KIND, "--apply", "--json"]);
    assert!(!refused.status.success());
    assert_eq!(fs::read(&machine.registry).unwrap(), unreadable);
    fs::remove_file(&machine.registry).unwrap();

    success(&machine.add());
    let added = fs::read_to_string(&machine.registry).unwrap();
    fs::remove_file(&machine.registry).unwrap();
    let applied = machine.provider(&[
        "detect",
        "--kind",
        KIND,
        "--dir",
        machine.auth.to_str().unwrap(),
        "--id",
        "fixture-account",
        "--apply",
        "--json",
    ]);
    success(&applied);
    let registered = fs::read_to_string(&machine.registry).unwrap();
    assert_eq!(
        toml::from_str::<toml::Value>(&added).unwrap(),
        toml::from_str::<toml::Value>(&registered).unwrap()
    );
    let models = machine.provider(&["models", "fixture-account", "--json"]);
    success(&models);
    let models = document(&models);
    assert_eq!(models["providers"][0]["kind"], KIND, "{models}");
    assert_eq!(models["providers"][0]["source"], SOURCE, "{models}");
    assert_eq!(models["providers"][0]["models"][0]["id"], "gpt-6.2-sol");
}

#[derive(Clone, Copy)]
enum Projection {
    Strict,
    KernelOnly,
    Malformed,
}

fn fixture_repo(root: &Path, projection: Projection) -> PathBuf {
    let repo = root.join(match projection {
        Projection::Strict => "strict",
        Projection::KernelOnly => "kernel-only",
        Projection::Malformed => "malformed",
    });
    let source = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .join("fixtures/custom-tasks/capitalize");
    for file in [
        "task.json",
        "note.json",
        "worker/worker.toml",
        "worker/instructions.md",
        "worker/input.schema.json",
        "worker/outputs/capitalized.schema.json",
        "kind/kind.toml",
        "kind/structured.json",
        "pipeline/pipeline.toml",
    ] {
        let path = repo.join(file);
        fixture_fs::create_dir_all(path.parent().unwrap()).unwrap();
        fixture_fs::write(path, fs::read(source.join(file)).unwrap()).unwrap();
    }
    let manifest = repo.join("worker/worker.toml");
    let mut worker: toml::Value = toml::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    worker["runner"]["provider_kind"] = KIND.into();
    fixture_fs::write(&manifest, toml::to_string(&worker).unwrap()).unwrap();
    let output = repo.join("worker/outputs/capitalized.schema.json");
    match projection {
        Projection::Strict => {}
        Projection::Malformed => fixture_fs::write(output, br#"{"type":7}"#).unwrap(),
        Projection::KernelOnly => {
            let kind = repo.join("kind/structured.json");
            let mut contract: Value = serde_json::from_slice(&fs::read(&kind).unwrap()).unwrap();
            let schema = &mut contract["outputs"]["capitalized"]["schema"];
            // A local reference preserves the kernel's text constraint and has no strict projection.
            schema["$defs"]["text"] = schema["properties"]["text"].take();
            schema["properties"]["text"] = json!({"$ref": "#/$defs/text"});
            fixture_fs::write(output, serde_json::to_vec(schema).unwrap()).unwrap();
            fixture_fs::write(kind, serde_json::to_vec(&contract).unwrap()).unwrap();
        }
    }

    let mut catalog = json!({
        "schema": "af.task-catalog/2",
        "packages": {},
        "kinds": {"capitalize": "custom/capitalize-kind"},
        "providers": {"custom/capitalize-worker": "fixture-account"},
        "independence": {
            "command_workers_by_package": true,
            "distinct_principals": true,
            "distinct_providers": false,
            "distinct_models": false
        }
    });
    for part in ["kind", "worker", "pipeline"] {
        let dir = repo.join(part);
        let name = format!("custom/capitalize-{part}");
        let manifest: toml::Value =
            toml::from_str(&fs::read_to_string(dir.join(format!("{part}.toml"))).unwrap()).unwrap();
        catalog["packages"][&name] = json!({
            "path": part,
            "version": manifest["version"].as_str().unwrap(),
            "digest": af_pipeline_config::lock::package_digest(&name, &dir).unwrap()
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
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        success(
            &af_process::reap::output(
                Command::new("git")
                    .current_dir(&repo)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(args),
            )
            .unwrap(),
        );
    }
    repo
}

#[test]
fn fifth_kind_plans_dispatches_and_replays_a_typed_task() {
    let machine = Machine::new();
    machine.install_driver();
    fixture_fs::write(machine.auth.join(MARKER), b"fixture").unwrap();
    success(&machine.add());
    let plan = |repo: &Path| {
        machine.cli(
            repo,
            &[
                "task",
                "plan",
                "--file",
                "task.json",
                "--input-json",
                "note=note.json",
                "--json",
            ],
        )
    };

    let malformed = plan(&fixture_repo(machine.root.path(), Projection::Malformed));
    assert!(!malformed.status.success());
    let diagnostic = String::from_utf8_lossy(&malformed.stderr);
    assert!(
        diagnostic.contains("capitalized") && diagnostic.contains("schema"),
        "{diagnostic}"
    );

    for projection in [Projection::Strict, Projection::KernelOnly] {
        let repo = fixture_repo(machine.root.path(), projection);
        check_task(&machine, &repo, plan(&repo));
    }
}

fn check_task(machine: &Machine, repo: &Path, planned: Output) {
    success(&planned);
    let planned = document(&planned);
    assert_eq!(planned["attempts"], 0);
    let bindings = planned["plan"]["bindings"].as_object().unwrap();
    assert_eq!(bindings.len(), 1, "{bindings:?}");
    let binding = bindings.values().next().unwrap();
    assert_eq!(binding["execution"]["provider_kind"], KIND, "{binding}");
    assert_eq!(
        binding["execution"]["authority"]["kind"], "principal_present",
        "{binding}"
    );

    let run = machine.cli(
        repo,
        &[
            "task",
            "run",
            "capitalize-one",
            "--confirm-plan",
            planned["plan_id"].as_str().unwrap(),
            "--json",
        ],
    );
    success(&run);
    let settled = document(&run);
    assert_eq!(settled["result"]["acceptance"], "satisfied", "{settled}");

    let destination = repo.with_extension("output.json");
    let output = machine.cli(
        repo,
        &[
            "task",
            "output",
            "capitalize-one",
            "--port",
            "capitalized",
            "--format",
            "json",
            "--output",
            destination.to_str().unwrap(),
            "--json",
        ],
    );
    success(&output);
    let payload: Value = serde_json::from_slice(&fs::read(destination).unwrap()).unwrap();
    assert_eq!(
        payload["payload"]["text"], "A REUSABLE CUSTOM TASK",
        "{payload}"
    );

    let replay = machine.cli(repo, &["task", "run", "capitalize-one", "--json"]);
    success(&replay);
    assert_eq!(document(&replay)["result"], settled["result"]);
}
