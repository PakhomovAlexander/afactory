//! Hermetic command parity against each shipped Provider. The driver unit matrix also
//! exercises the test-only registration, which the shipped binary must not load.

use af_contracts::schema_versions::{
    PROVIDER_DETECT_FILE, PROVIDER_MODELS_FILE, PROVIDER_REGISTRY_VERSION, PROVIDER_SETUP_FILE,
    PROVIDER_STATUS_FILE,
};
use af_runner::provider::{Discovery, ProviderDescriptor, TransportSpec};
use serde_json::{Value, json};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use crate::common::provider_fixture_fs as fixture_fs;
use crate::provider_antigravity::{AGY_HELP, fake_agy_script};

pub(super) const PROVIDERS: [&ProviderDescriptor; 5] = [
    &af_runner_claude::PROVIDER,
    &af_runner_codex::PROVIDER,
    &af_runner_antigravity::PROVIDER,
    &af_runner_pi::PROVIDER,
    &af_runner_kimi_cli::PROVIDER,
];

const ID: &str = "conformance-account";
const KIMI_MODEL: &str = "kimi-code/k3.1-pro";
const KIMI_API_MODEL: &str = "fixture/key-model";
const KIMI_API_CONFIG: &str = r#"
[providers.fixture]
type = "kimi"
base_url = "https://fixture.invalid"
api_key = "fixture-api-secret"
[models."fixture/key-model"]
provider = "fixture"
model = "native-key-model"
"#;

fn kimi_selector(auth: &Path, alias: &str) -> String {
    let profile = af_runner_kimi_cli::Profile::stage(auth).unwrap();
    af_runner_kimi_cli::configured_models(&profile)
        .unwrap()
        .models
        .into_iter()
        .find(|model| model.display_name == alias)
        .unwrap()
        .id
}

fn write_kimi_profile(auth: &Path) {
    fixture_fs::write(auth.join("device_id"), "fixture-device").unwrap();
    fixture_fs::write(
        auth.join("config.toml"),
        r#"
default_model = "kimi-code/k3.1-pro"
[providers."managed:kimi-code"]
type = "kimi"
oauth = { storage = "file", key = "oauth/kimi-code" }
[models."kimi-code/k3.1-pro"]
provider = "managed:kimi-code"
model = "k3.1-pro"
"#,
    )
    .unwrap();
    fixture_fs::create_dir(auth.join("credentials")).unwrap();
    fixture_fs::write(
        auth.join("credentials/kimi-code.json"),
        r#"{"access_token":"fixture-access","refresh_token":"fixture-refresh"}"#,
    )
    .unwrap();
}

fn kimi_cli() -> String {
    let probe = std::str::from_utf8(af_runner::task::provider::PROBE_INPUT).unwrap();
    r#"#!/usr/bin/python3
import json, os, pathlib, sys
args = sys.argv[1:]
if args == ['--help']:
    print('  -p, --prompt <text>\n  --output-format <format>\n  -m, --model <model>')
elif args == ['--version']:
    print('2.7.2')
elif args == ['provider', 'list']:
    profile = pathlib.Path(os.environ['KIMI_CODE_HOME'])
    assert (profile / 'config.toml').is_file()
    (profile / 'catalog-probed').touch()
    print('managed:kimi-code (kimi, 1 models)')
elif args == ['login']:
    pathlib.Path(sys.argv[0]).with_name('login-spawned').touch()
    sys.exit(64)
else:
    assert len(args) == 6 and args[0] == '-p' and args[2:5] == [
        '--output-format', 'stream-json', '-m']
    assert args[5] in ('kimi-code/k3.1-pro', 'fixture/key-model')
    home = pathlib.Path(os.environ['HOME'])
    assert 'KIMI_CODE_HOME' not in os.environ
    assert pathlib.Path.cwd() == (home / 'work').resolve()
    config = (home / '.kimi-code/config.toml').read_text()
    assert '[models.' in config and config.count('[models.') == 1
    if args[5] == 'fixture/key-model':
        assert 'fixture-api-secret' in config and 'oauth' not in config
    else:
        assert 'fixture-api-secret' not in config and 'oauth' in config
        assert (home / '.kimi-code/credentials/kimi-code.json').is_file()
    with pathlib.Path(sys.argv[0]).with_name('kimi-prompts').open('a') as log:
        print(args[5], file=log)
    (home / '.kimi-code/sessions').mkdir()
    print(json.dumps({'role':'meta','type':'system.version','version':'2.7.2'}))
    if args[1] == ADMISSION_PROBE:
        reply = 'OK'
    else:
        instructions, request = args[1].split('\n\nWorker request:\n', 1)
        assert 'array (even for a single payload)' in instructions
        assert '"schema":"af.worker-reply/1"' in instructions
        assert "matching that port's output_schemas entry" in instructions
        request = json.loads(request)
        assert request['schema'] == 'af.worker-request/1'
        assert request['output_schemas']['capitalized']['type'] == 'object'
        note = request['inputs']['note'][0]
        reply = json.dumps({'schema':'af.worker-reply/1','outputs':{
            'capitalized':[{'text':note['payload']['text'].upper(),
                            'source_artifact_ids':[note['artifact_id']]}]}})
        framing = pathlib.Path(sys.argv[0]).with_name('kimi-reply-framing')
        if framing.exists():
            reply = {
                'mixed': 'Explanation before the reply.\n' + reply,
                'multiple': reply + '\n' + reply,
                'truncated': '```json\n' + reply,
                'fenced': '```json\n' + reply + '\n```',
            }[framing.read_text()]
    print(json.dumps({'role':'assistant','content':reply}))
"#
    .replace("ADMISSION_PROBE", &json!(probe).to_string())
}

pub(super) fn document(output: &Output, code: i32, schema: &str) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let value = serde_json::from_slice(&output.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator(schema), &value);
    value
}

pub(super) fn write_registry(path: &Path, registration: Value) {
    let registry = json!({"version": PROVIDER_REGISTRY_VERSION, "providers": [registration]});
    fixture_fs::write(path, toml::to_string(&registry).unwrap()).unwrap();
}

struct Machine {
    root: tempfile::TempDir,
    auth: PathBuf,
    bin: PathBuf,
    registry: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = fixture_fs::tempdir().unwrap();
        let auth = root.path().join("profile");
        let bin = root.path().join("bin");
        let registry = root.path().join("providers.toml");
        fixture_fs::create_dir(&auth).unwrap();
        fixture_fs::create_dir(&bin).unwrap();
        Self {
            root,
            auth,
            bin,
            registry,
        }
    }

    fn process(&self, path: &std::ffi::OsStr) -> std::process::Command {
        let mut command = crate::common::af();
        command
            .current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("USER", "fixture")
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("AF_PROVIDERS_FILE", &self.registry)
            .env("PATH", path)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("KIMI_CODE_HOME");
        command
    }

    fn cli(&self, args: &[&str], path: &std::ffi::OsStr) -> Output {
        self.process(path)
            .arg("provider")
            .args(args)
            .output()
            .unwrap()
    }

    fn install_profile(
        &self,
        provider: &ProviderDescriptor,
    ) -> (Value, std::ffi::OsString, Option<PathBuf>) {
        let mut registration = json!({"id": ID, "kind": provider.id, "auth_dir": self.auth});
        match &provider.discovery {
            Discovery::AmbientCli(ambient) => {
                if provider.id == "kimi" {
                    write_kimi_profile(&self.auth);
                } else {
                    fixture_fs::write(self.auth.join(ambient.markers[0]), "").unwrap();
                }
                self.install_cli(provider);
                (registration, self.bin.as_os_str().to_owned(), None)
            }
            Discovery::ExplicitConfigOnly { .. } => {
                let (sdk, path, state) =
                    crate::fake_models::install_pi(self.root.path(), &self.auth, "review");
                registration["sdk_entrypoint"] = json!(sdk);
                registration["backend"] = json!("openai-codex");
                (registration, path, Some(state))
            }
        }
    }

    fn install_cli(&self, provider: &ProviderDescriptor) {
        if provider.id == "antigravity" {
            self.install("agy", &fake_agy_script(true, AGY_HELP, true));
        } else if provider.id == "kimi" {
            self.install("kimi", &kimi_cli());
        } else {
            crate::fake_models::install(provider.id, &self.bin, &self.auth);
        }
    }

    fn command(&self, args: &[&str]) -> Output {
        self.cli(args, self.bin.as_os_str())
    }

    fn install(&self, name: &str, script: &str) {
        let path = self.bin.join(name);
        fixture_fs::write(&path, script).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn compiled_providers_expose_schema_valid_status_and_models() {
    let help = Machine::new().command(&["add", "--help"]);
    let help = String::from_utf8(help.stdout).unwrap();
    let values = help
        .lines()
        .find_map(|line| line.trim().strip_prefix("[possible values: "))
        .unwrap_or_else(|| panic!("Missing Provider choices in {help}"));
    let linked: std::collections::BTreeSet<_> = values.trim_end_matches(']').split(", ").collect();
    assert_eq!(
        linked,
        PROVIDERS.iter().map(|provider| provider.id).collect()
    );

    for provider in PROVIDERS {
        let machine = Machine::new();
        let kind = provider.id;
        let (mut registration, path, pi_state) = machine.install_profile(provider);
        write_registry(&machine.registry, registration.clone());
        let original = fs::read(&machine.registry).unwrap();
        let status = document(
            &machine.cli(&["status", "--json"], &path),
            0,
            PROVIDER_STATUS_FILE,
        );
        let row = status["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == ID)
            .unwrap();
        assert_eq!(row["kind"], kind, "{status}");
        assert_eq!(row["auth"], "authenticated", "{status}");
        let models = document(
            &machine.cli(&["models", ID, "--json"], &path),
            0,
            PROVIDER_MODELS_FILE,
        );
        let row = &models["providers"][0];
        assert_eq!(row["kind"], kind, "{models}");
        assert_eq!(row["source"], provider.catalog_source, "{models}");
        assert!(!row["models"].as_array().unwrap().is_empty(), "{models}");
        if kind == "kimi" {
            let selector = kimi_selector(&machine.auth, KIMI_MODEL);
            assert_eq!(row["models"][0]["id"], selector, "{models}");
            assert_eq!(row["models"][0]["display_name"], KIMI_MODEL, "{models}");
            assert!(!machine.auth.join("catalog-probed").exists());
            assert!(!models.to_string().contains("fixture-refresh"));
            for selection in [selector.clone(), format!("{selector}/default")] {
                let resolved = document(
                    &machine.cli(&["models", ID, "--resolve", &selection, "--json"], &path),
                    0,
                    PROVIDER_MODELS_FILE,
                );
                assert_eq!(
                    resolved["providers"][0]["resolution"]["id"], selector,
                    "{resolved}"
                );
            }
        }
        assert_eq!(fs::read(&machine.registry).unwrap(), original);

        if let Some(state) = pi_state {
            let detect = document(
                &machine.command(&["detect", "--json"]),
                0,
                PROVIDER_DETECT_FILE,
            );
            assert_eq!(detect["binaries"], json!([]), "{detect}");
            assert_eq!(detect["candidates"], json!([]), "{detect}");
            let refused = document(
                &machine.cli(&["detect", "--kind", kind, "--json"], &path),
                1,
                "error-v2.json",
            );
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("no ambient discovery"),
                "{refused}"
            );
            assert!(!state.with_extension("json.calls").exists());
            // A CLI registrant cannot acquire Pi's SDK authority by adding SDK-only fields.
            registration["kind"] = json!("codex");
            write_registry(&machine.registry, registration);
            let malformed = fs::read(&machine.registry).unwrap();
            let status = document(
                &machine.cli(&["status", "--json"], &path),
                0,
                PROVIDER_STATUS_FILE,
            );
            assert!(!status["registry"]["warning"].is_null(), "{status}");
            assert_eq!(fs::read(&machine.registry).unwrap(), malformed);
        } else {
            assert!(crate::fake_models::turns(&machine.auth).is_empty());
        }
    }
}

#[test]
fn kimi_detect_requires_local_login_evidence_in_the_default_profile() {
    let machine = Machine::new();
    machine.install_cli(&af_runner_kimi_cli::PROVIDER);
    write_kimi_profile(&machine.auth);
    let default = machine.root.path().join(".kimi-code");
    fs::rename(&machine.auth, &default).unwrap();
    let canonical_default = fs::canonicalize(&default).unwrap();
    let detect = || {
        document(
            &machine.command(&["detect", "--kind", "kimi", "--json"]),
            0,
            PROVIDER_DETECT_FILE,
        )
    };
    let scan = detect();
    let row = &scan["candidates"][0];
    assert_eq!(
        row["auth_dir"],
        canonical_default.to_str().unwrap(),
        "{scan}"
    );
    assert_eq!(row["markers"], json!(["device_id"]), "{scan}");
    assert_eq!(row["auth"], "authenticated", "{scan}");

    fs::remove_file(default.join("credentials/kimi-code.json")).unwrap();
    let scan = detect();
    assert_eq!(scan["candidates"][0]["auth"], "not_authenticated", "{scan}");
    assert!(!machine.registry.exists());
}

#[test]
fn ambient_drivers_share_discovery_and_add_admission() {
    for provider in PROVIDERS {
        let Discovery::AmbientCli(ambient) = &provider.discovery else {
            continue;
        };
        let machine = Machine::new();
        let kind = provider.id;
        let auth = machine.auth.to_str().unwrap();
        machine.install_profile(provider);
        let detect = |extra: &[&str]| {
            let mut args = vec![
                "detect", "--kind", kind, "--dir", auth, "--id", ID, "--json",
            ];
            args.extend_from_slice(extra);
            machine.command(&args)
        };
        let scan = document(&detect(&[]), 0, PROVIDER_DETECT_FILE);
        assert_eq!(scan["binaries"][0]["compatible"], true, "{scan}");
        assert_eq!(scan["candidates"][0]["auth"], "authenticated", "{scan}");
        assert!(!machine.registry.exists());

        fixture_fs::write(&machine.registry, "unreadable registry contents").unwrap();
        let original = fs::read(&machine.registry).unwrap();
        let unknown = document(&detect(&[]), 0, PROVIDER_DETECT_FILE);
        assert_eq!(
            unknown["candidates"][0]["registration"], "unknown",
            "{unknown}"
        );
        let refused = document(&detect(&["--apply"]), 1, "error-v2.json");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("--apply registered nothing"),
            "{refused}"
        );
        assert_eq!(fs::read(&machine.registry).unwrap(), original);
        fs::remove_file(&machine.registry).unwrap();

        let added = machine.command(&["add", ID, "--kind", kind, "--auth-dir", auth]);
        assert!(added.status.success(), "{added:?}");
        let registered = fs::read(&machine.registry).unwrap();
        fs::remove_file(&machine.registry).unwrap();
        if kind == "kimi" {
            let setup = document(
                &machine.command(&["setup", ID, "--kind", kind, "--auth-dir", auth, "--json"]),
                0,
                PROVIDER_SETUP_FILE,
            );
            assert_eq!(setup["result"], "registered", "{setup}");
            assert_eq!(fs::read(&machine.registry).unwrap(), registered);
            fs::remove_file(&machine.registry).unwrap();
        }
        let applied = document(&detect(&["--apply"]), 0, PROVIDER_DETECT_FILE);
        assert_eq!(
            applied["candidates"][0]["applied"]["result"], "registered",
            "{applied}"
        );
        assert_eq!(fs::read(&machine.registry).unwrap(), registered);

        let other = machine.root.path().join("other-profile");
        fixture_fs::create_dir(&other).unwrap();
        if kind == "kimi" {
            write_kimi_profile(&other);
        } else {
            fixture_fs::write(other.join(ambient.markers[0]), "").unwrap();
        }
        let other = other.to_str().unwrap();
        let conflict = machine.command(&[
            "detect", "--kind", kind, "--dir", other, "--id", ID, "--json", "--apply",
        ]);
        document(&conflict, 5, PROVIDER_DETECT_FILE);
        assert_eq!(fs::read(&machine.registry).unwrap(), registered);

        fs::remove_dir_all(&machine.auth).unwrap();
        let stale = document(&detect(&[]), 0, PROVIDER_DETECT_FILE);
        let row = stale["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == kind && row["auth_dir"] == auth)
            .unwrap_or_else(|| panic!("missing stale {kind} profile {auth}: {stale}"));
        assert_eq!(row["auth"], "not_probed", "{stale}");
        assert_eq!(row["safe"], false, "{stale}");
        assert!(!machine.auth.exists());
        assert_eq!(fs::read(&machine.registry).unwrap(), registered);
    }
}

#[test]
fn cli_setup_separates_missing_cli_from_failed_authentication() {
    for provider in PROVIDERS {
        let TransportSpec::Cli(cli) = &provider.transport else {
            continue;
        };
        let machine = Machine::new();
        let name = cli.invocation.program;
        let kind = provider.id;
        let setup = || {
            machine.command(&[
                "setup",
                ID,
                "--kind",
                kind,
                "--auth-dir",
                machine.auth.to_str().unwrap(),
                "--json",
            ])
        };
        document(&setup(), 4, PROVIDER_SETUP_FILE);

        match kind {
            "antigravity" => machine.install(
                name,
                &fake_agy_script(true, AGY_HELP, true)
                    .replace("AUTH = True", "AUTH = False")
                    .replace("-32000", "-32603")
                    .replace("Authentication required", "Local probe failed"),
            ),
            "claude" => machine.install(
                name,
                &crate::provider_cli::with_help(
                    name,
                    r#"#!/bin/sh
if [ "$1" = --version ]; then
  echo '2.1.300 (Claude Code)'
  exit 0
fi
echo '{"loggedIn":true}'
exit 1
"#,
                ),
            ),
            "codex" => machine.install(
                name,
                &crate::provider_cli::with_help(
                    name,
                    r#"#!/bin/sh
if [ "$1" = --version ]; then
  echo 'codex-cli 0.163.0'
  exit 0
fi
echo 'Logged in using ChatGPT' >&2
exit 1
"#,
                ),
            ),
            "kimi" => {
                machine.install(name, &kimi_cli());
                fixture_fs::write(machine.auth.join("config.toml"), "[invalid").unwrap();
            }
            _ => panic!("missing authentication fixture for {kind}"),
        }
        let bad = document(&setup(), 6, PROVIDER_SETUP_FILE);
        assert_eq!(bad["result"], "authentication_failed", "{bad}");
        assert!(!machine.registry.exists());
    }
}

#[test]
fn cli_setup_refuses_login_over_pipes() {
    for provider in PROVIDERS {
        let TransportSpec::Cli(cli) = &provider.transport else {
            continue;
        };
        let machine = Machine::new();
        let kind = provider.id;
        let script = match kind {
            "claude" => crate::provider_cli::with_help(
                kind,
                r#"#!/bin/sh
if [ "$1" = --version ]; then
  echo '2.1.300 (Claude Code)'
  exit 0
fi
if [ "$1" = auth ] && [ "$2" = status ]; then
  echo '{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}'
  exit 1
fi
if [ "$1" = auth ] && [ "$2" = login ]; then
  : > "${0%/*}/login-spawned"
fi
exit 64
"#,
            ),
            "codex" => crate::provider_cli::with_help(
                kind,
                r#"#!/bin/sh
if [ "$1" = --version ]; then
  echo 'codex-cli 0.163.0'
  exit 0
fi
if [ "$1" = login ] && [ "$2" = status ]; then
  echo 'Not logged in' >&2
  exit 1
fi
if [ "$1" = login ]; then
  : > "${0%/*}/login-spawned"
fi
exit 64
"#,
            ),
            "antigravity" => fake_agy_script(false, AGY_HELP, true).replace(
                "if args[:1] == [\"acp\"]:",
                r#"if args[:2] == ["acp", "--login"]:
    open(os.path.join(os.path.dirname(__file__), "login-spawned"), "w").close()
    sys.exit(64)
if args[:1] == ["acp"]:"#,
            ),
            "kimi" => kimi_cli(),
            _ => panic!("missing login fixture for {kind}"),
        };
        machine.install(cli.invocation.program, &script);
        let output = machine
            .process(machine.bin.as_os_str())
            .args(["provider", "setup", ID, "--kind", kind, "--auth-dir"])
            .arg(&machine.auth)
            .arg("--login")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !machine.bin.join("login-spawned").exists(),
            "{kind}: {stderr}"
        );
        assert_eq!(output.status.code(), Some(3), "{kind}: {stderr}");
        assert!(
            stderr.contains("not attached to an interactive terminal on stdin, stdout and stderr"),
            "{kind}: {stderr}"
        );
        assert!(!machine.registry.exists());
    }
}

pub(super) mod planning;
mod settlement;
