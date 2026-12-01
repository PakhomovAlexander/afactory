//! Operator-only checks against a dedicated, already authenticated native profile.

use super::provider_conformance::planning::{Fixture, Projection, TASK, TOKEN_CAP};
use super::provider_conformance::{PROVIDERS, document, write_registry};
use crate::common::provider_fixture_fs as fixture_fs;
use af_contracts::schema_versions::{
    PROVIDER_DETECT_FILE, PROVIDER_MODELS_FILE, PROVIDER_STATUS_FILE, TASK_INSPECTION_FILE,
};
use af_runner::provider::{ProviderDescriptor, TransportSpec};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ID: &str = "live-smoke";

struct Smoke {
    root: tempfile::TempDir,
    provider: &'static ProviderDescriptor,
    profile: PathBuf,
    path: OsString,
    user: String,
}

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} for the dedicated smoke profile"))
}

fn absolute_dir(name: &str) -> PathBuf {
    let path = PathBuf::from(required(name));
    assert!(
        path.is_absolute() && path.is_dir(),
        "{name} must name an absolute directory"
    );
    path.canonicalize().unwrap()
}

impl Smoke {
    fn new() -> Self {
        let kind = required("AF_LIVE_PROVIDER_SMOKE");
        let provider = PROVIDERS
            .iter()
            .copied()
            .find(|provider| provider.id == kind)
            .unwrap_or_else(|| panic!("unlinked live Provider kind {kind}"));
        let profile = absolute_dir("AF_LIVE_PROVIDER_PROFILE");
        let mut registration = json!({"id": ID, "kind": kind, "auth_dir": profile});
        if matches!(provider.transport, TransportSpec::Sdk(_)) {
            let sdk = PathBuf::from(required("AF_LIVE_PROVIDER_SDK_ENTRYPOINT"));
            assert!(
                sdk.is_absolute() && sdk.is_file(),
                "select an absolute SDK entrypoint"
            );
            registration["sdk_entrypoint"] = json!(sdk);
            registration["backend"] = json!(required("AF_LIVE_PROVIDER_BACKEND"));
        }
        Self::isolated(
            provider,
            profile,
            std::env::var_os("PATH").unwrap(),
            required("USER"),
            registration,
        )
    }

    fn isolated(
        provider: &'static ProviderDescriptor,
        profile: PathBuf,
        path: OsString,
        user: String,
        registration: Value,
    ) -> Self {
        let root = fixture_fs::tempdir().unwrap();
        for name in ["home", "config/af", "tmp"] {
            fixture_fs::create_dir_all(root.path().join(name)).unwrap();
        }
        fixture_fs::write(
            root.path().join("config/af/config.toml"),
            "[storage]\nkeep_worker_transcripts = false\n",
        )
        .unwrap();
        write_registry(&root.path().join("providers.toml"), registration);
        Self {
            root,
            provider,
            profile,
            path,
            user,
        }
    }

    fn command(&self, cwd: &Path) -> Command {
        let root = self.root.path();
        let mut command = crate::common::af();
        command
            .env_clear()
            .current_dir(cwd)
            .env("PATH", &self.path)
            .env("USER", &self.user)
            .env("HOME", root.join("home"))
            .env("AF_TEST_WAKE_ACCOUNT_HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state-home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("TMPDIR", root.join("tmp"))
            .env("AF_PROVIDERS_FILE", root.join("providers.toml"))
            .env("AF_SELF_OFFLINE", "1")
            .env("AF_TEST_DETECT_SYSTEM_DIRS", "")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null());
        command
    }

    fn preflight(&self, selection: Option<&str>) -> Value {
        let root = self.root.path();
        let registry = root.join("providers.toml");
        let before = fs::read(&registry).unwrap();
        let mut detect = self.command(root);
        detect.args(["provider", "detect", "--kind", self.provider.id, "--json"]);
        if matches!(self.provider.transport, TransportSpec::Cli(_)) {
            detect.arg("--dir").arg(&self.profile);
            let scan = document(&detect.output().unwrap(), 0, PROVIDER_DETECT_FILE);
            assert_eq!(scan["binaries"][0]["compatible"], true, "{scan}");
        } else {
            let refused = document(&detect.output().unwrap(), 1, "error-v2.json");
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("no ambient discovery"),
                "{refused}"
            );
        }
        let status = document(
            &self
                .command(root)
                .args(["provider", "status", "--json"])
                .output()
                .unwrap(),
            0,
            PROVIDER_STATUS_FILE,
        );
        let row = status["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == ID)
            .unwrap();
        assert_eq!(row["kind"], self.provider.id, "{status}");
        assert_eq!(row["auth"], "authenticated", "{status}");
        let mut models = self.command(root);
        models.args(["provider", "models", ID, "--json"]);
        if let Some(selection) = selection {
            models.args(["--resolve", selection]);
        }
        let models = document(&models.output().unwrap(), 0, PROVIDER_MODELS_FILE);
        assert!(
            !models["providers"][0]["models"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{models}"
        );
        assert_eq!(fs::read(registry).unwrap(), before);
        models
    }

    fn task(&self, repo: &Path, args: &[&str]) -> Value {
        let output = self
            .command(repo)
            .arg("task")
            .args(args)
            .arg("--state")
            .arg(self.root.path().join("store"))
            .arg("--json")
            .output()
            .unwrap();
        document(&output, 0, TASK_INSPECTION_FILE)
    }

    fn transcripts(&self) -> BTreeSet<PathBuf> {
        let roots: &[&str] = match self.provider.id {
            "claude" => &["projects"],
            "codex" => &["sessions", "archived_sessions"],
            "antigravity" => &["conversations", "brain"],
            "pi" | "kimi" => &["sessions"],
            kind => panic!("missing transcript policy for {kind}"),
        };
        let mut files = BTreeSet::new();
        for name in roots {
            let root = self.profile.join(name);
            match fs::symlink_metadata(&root) {
                Ok(metadata) => {
                    assert!(metadata.is_dir(), "transcript root must be a directory");
                    collect_files(&root, &mut files);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("cannot inspect transcript root: {error}"),
            }
        }
        files
    }
}

fn collect_files(root: &Path, files: &mut BTreeSet<PathBuf>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            collect_files(&entry.path(), files);
        } else {
            files.insert(entry.path());
        }
    }
}

#[test]
#[ignore = "requires a dedicated preauthenticated native profile"]
fn token_free_preflight() {
    Smoke::new().preflight(None);
}

#[test]
#[ignore = "requires separate paid opt-in and a dedicated preauthenticated native profile"]
fn plan_confirmed_paid_smoke() {
    let kind = required("AF_LIVE_PROVIDER_SMOKE");
    assert_eq!(
        required("AF_LIVE_PROVIDER_SMOKE_PAID"),
        kind,
        "set AF_LIVE_PROVIDER_SMOKE_PAID to the same kind to authorize admission and one Worker"
    );
    let model = required("AF_LIVE_PROVIDER_MODEL");
    let effort = required("AF_LIVE_PROVIDER_EFFORT");
    let (charged, unknown) = execute_fixture(&Smoke::new(), &model, &effort);
    eprintln!(
        "live smoke settled with {charged} recorded chargeable tokens and {unknown} unknown usage attempts"
    );
}

fn execute_fixture(smoke: &Smoke, model: &str, effort: &str) -> (u128, usize) {
    let kind = smoke.provider.id;
    let models = smoke.preflight(Some(&format!("{model}/{effort}")));
    let resolution = &models["providers"][0]["resolution"];
    assert_eq!(resolution["outcome"], "exact", "{models}");
    assert_eq!(resolution["id"], model, "{models}");
    assert_eq!(resolution["effort"], effort, "{models}");
    let before = smoke.transcripts();
    let repo = Fixture {
        id: ID,
        kind,
        model,
        effort,
        distinct_principals: false,
        projection: Projection::Strict,
    }
    .commit(smoke.root.path());
    let planned = smoke.task(
        &repo,
        &[
            "plan",
            "--file",
            "task.json",
            "--input-json",
            "note=note.json",
        ],
    );
    assert_eq!(planned["attempts"], 0, "{planned}");
    let bindings = planned["plan"]["bindings"].as_object().unwrap();
    assert_eq!(bindings.len(), 1, "{bindings:?}");
    let execution = &bindings.values().next().unwrap()["execution"];
    assert_eq!(execution["provider"], ID, "{execution}");
    assert_eq!(execution["provider_kind"], kind, "{execution}");
    assert_eq!(execution["model"], model, "{execution}");
    assert_eq!(execution["effort"], effort, "{execution}");
    let plan_id = planned["plan_id"].as_str().unwrap();
    let settled = smoke.task(&repo, &["run", TASK, "--confirm-plan", plan_id]);
    assert_eq!(settled["result"]["acceptance"], "satisfied", "{settled}");
    assert_eq!(
        smoke.transcripts(),
        before,
        "native transcripts remain under the dedicated profile"
    );

    let destination = smoke.root.path().join("output.json");
    let output = smoke
        .command(&repo)
        .args([
            "task",
            "output",
            TASK,
            "--port",
            "capitalized",
            "--format",
            "json",
            "--output",
        ])
        .arg(&destination)
        .arg("--state")
        .arg(smoke.root.path().join("store"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let artifact: Value = serde_json::from_slice(&fs::read(destination).unwrap()).unwrap();
    assert_eq!(artifact["payload"]["text"], "A REUSABLE CUSTOM TASK");

    let store = smoke.root.path().join("store");
    let cas = crate::common::open_existing_task_cas(store.join("cas")).unwrap();
    let events = af_store::EventStore::open_read_only(store.join("events.sqlite")).unwrap();
    let execution = events
        .task_projection(&cas, TASK)
        .unwrap()
        .unwrap()
        .execution
        .unwrap();
    let attempts = execution.attempt_accounting();
    assert_eq!(attempts.len(), 2, "expected one admission and one Worker");
    for attempt in &attempts {
        if attempt.unknown_usage.is_some() {
            assert_eq!(attempt.charged_tokens, 0, "usage was explicitly unknown");
        } else {
            assert!(
                attempt.billing_complete(&cas, true).unwrap(),
                "Attempt has neither complete native usage nor an unknown-usage cause"
            );
        }
    }
    let charged = attempts
        .iter()
        .map(|attempt| attempt.charged_tokens)
        .sum::<u128>();
    let unknown = attempts
        .iter()
        .filter(|attempt| attempt.unknown_usage.is_some())
        .count();
    assert_eq!(settled["chargeable_tokens"], charged.to_string());
    assert_eq!(
        settled
            .get("unknown_usage_attempts")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        unknown as u64
    );
    assert!(charged <= u128::from(TOKEN_CAP), "{settled}");
    (charged, unknown)
}

#[test]
fn hermetic_smoke_confirms_plan_and_reads_typed_output() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture_fs::tempdir().unwrap();
    let profile = fixture.path().join("profile");
    fixture_fs::create_dir(&profile).unwrap();
    fixture_fs::write(profile.join("auth.json"), "{}").unwrap();
    let bin = fixture.path().join("bin");
    fixture_fs::create_dir(&bin).unwrap();
    let program = bin.join("codex");
    let help = af_runner_codex::CODEX_INVOCATION
        .flags
        .iter()
        .map(|flag| flag.spelling)
        .collect::<Vec<_>>()
        .join("\n");
    let probe = std::str::from_utf8(af_runner::task::provider::PROBE_INPUT).unwrap();
    let native = include_str!("../../src/providers/driver/fixture/native.py")
        .replace("fixture-cli 1.0.0", "codex-cli 0.163.0")
        .replace("HELP_FLAGS", &json!(help).to_string())
        .replace("ADMISSION_PROBE", &json!(probe).to_string());
    fixture_fs::write(&program, native).unwrap();
    fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    let path =
        std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let registration = json!({"id": ID, "kind": "codex", "auth_dir": profile});
    let smoke = Smoke::isolated(
        &af_runner_codex::PROVIDER,
        profile,
        path,
        "fixture".into(),
        registration,
    );
    let command = smoke.command(smoke.root.path());
    let home = smoke.root.path().join("home");
    assert!(command.get_envs().any(|(key, value)| {
        key == "AF_TEST_WAKE_ACCOUNT_HOME" && value == Some(home.as_os_str())
    }));
    assert_eq!(execute_fixture(&smoke, "gpt-6.2-sol", "medium"), (10, 0));
}
