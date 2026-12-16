//! Kimi Code CLI framing, invocation, discovery metadata and private profile staging.

mod edits;
mod profile;
mod stream;
mod worker;

pub use profile::{BrokerProfile, Profile, configured_models};
pub use stream::{KimiProtocol, Turn};
pub use worker::KimiWorker;
pub use worker::unwrap_json_fence;

use af_contracts::{Arg, Command};
use af_runner::cli::{CliFlag, CliInvocation};
use af_runner::provider::{
    AmbientCli, AuthorityPolicy, CliTransport, Discovery, ModelValidationPolicy, PrivateHandoff,
    ProviderAuthorityDescriptor, ProviderCapabilities, ProviderDescriptor, TerminalContext,
    TerminalLogin, TransportKind, TransportSpec,
};
use af_runner::task::reply_schema::ReplyContract;

const DOCS: &str = "https://moonshotai.github.io/kimi-code/";
const AUTH_DIR: &str = ".kimi-code";
const AUTH_DIRECTORIES: &[&str] = &["oauth", "credentials"];
const MAX_REQUEST_BYTES: usize = 120 * 1024;
const TYPED_REPLY_INSTRUCTIONS: &str = "Return exactly one raw JSON object with \"schema\":\"af.worker-reply/1\" and an \"outputs\" object. \
    No prose or Markdown fences. Use only declared ports. Every port value must be a JSON \
    array (even for a single payload), with each item matching that port's output_schemas entry.\n\nWorker request:\n";

// The largest wrapped prompt, including its NUL terminator, fits Linux's 128 KiB
// per-argument limit on 4 KiB pages and leaves headroom in macOS's total argv/env limit.
const _: () = assert!(MAX_REQUEST_BYTES + TYPED_REPLY_INSTRUCTIONS.len() < 128 * 1024);

pub const KIMI_INVOCATION: CliInvocation = CliInvocation {
    program: "kimi",
    help_args: &["--help"],
    flags: &[
        CliFlag::short("-p", "--prompt"),
        CliFlag::long("--output-format"),
        CliFlag::short("-m", "--model"),
    ],
    upgrade: "kimi upgrade",
};

pub static PROVIDER: ProviderDescriptor = ProviderDescriptor {
    id: "kimi",
    display_name: "Kimi Code CLI",
    authority: ProviderAuthorityDescriptor {
        id: "kimi",
        display_name: "Kimi Code CLI",
        aliases: &[],
        efforts: &["default"],
        policy: AuthorityPolicy::DigestOrUnavailable,
        capabilities: ProviderCapabilities {
            requires_strict_schema_preflight: false,
            model_validation_policy: ModelValidationPolicy::ExactCliCatalog,
            transport_kind: TransportKind::Cli,
        },
    },
    catalog_source: "kimi config.toml",
    transport: TransportSpec::Cli(CliTransport {
        invocation: &KIMI_INVOCATION,
    }),
    discovery: Discovery::AmbientCli(AmbientCli {
        reserved_id: "kimi-ambient",
        selector: Some("KIMI_CODE_HOME"),
        default_home_dir: AUTH_DIR,
        markers: &["device_id"],
        default_home_marker: None,
    }),
    terminal_login: TerminalLogin::Cli {
        args: &["login"],
        setup_args: &[],
        context: TerminalContext::Selector("KIMI_CODE_HOME"),
    },
    private_handoff: PrivateHandoff::Unsupported,
    install_commands: [
        "npm install -g @moonshot-ai/kimi-code",
        "see https://moonshotai.github.io/kimi-code/",
    ],
    install_docs: DOCS,
};

/// Build only the two prompt-mode options and the optional model selector. The adapter owns
/// every option. In particular, Kimi 2.7.2 rejects --auto and --yolo in prompt mode.
pub fn command(program: &str, request: &str, model: Option<&str>) -> Result<Command, String> {
    if request.len() > MAX_REQUEST_BYTES || request.contains('\0') {
        return Err("Kimi prompt cannot be passed as a single CLI argument".into());
    }
    let prompt = if ReplyContract::Request
        .transport(request.as_bytes())?
        .is_some()
    {
        format!("{TYPED_REPLY_INSTRUCTIONS}{request}")
    } else {
        request.to_owned()
    };
    prompt_command(program, prompt, model)
}

fn prompt_command(program: &str, prompt: String, model: Option<&str>) -> Result<Command, String> {
    if prompt.len() > MAX_REQUEST_BYTES + TYPED_REPLY_INSTRUCTIONS.len() || prompt.contains('\0') {
        return Err("Kimi prompt cannot be passed as a single CLI argument".into());
    }
    let mut args = vec![
        Arg::literal("-p"),
        Arg::literal(prompt),
        Arg::literal("--output-format"),
        Arg::literal("stream-json"),
    ];
    if let Some(model) = model {
        check_model_alias(model)?;
        args.extend([Arg::literal("-m"), Arg::literal(model)]);
    }
    Ok(Command::new(program, args))
}

fn check_model_alias(model: &str) -> Result<(), String> {
    if model.len() <= 128
        && af_contracts::task::plan::pi_identifier(model)
        && model
            .split('/')
            .all(af_runner::models::diagnostic::printable)
    {
        Ok(())
    } else {
        Err("Invalid Kimi model alias".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_runner::task::{
        WorkerRequest,
        provider::{PROBE_INPUT, PROBE_INPUT_ALTERNATE},
    };
    use serde_json::{Value, json};

    fn typed_request(instructions: &str, schema: Value) -> String {
        String::from_utf8(
            WorkerRequest::new(
                instructions,
                Default::default(),
                Vec::new(),
                [("report".into(), schema)].into(),
            )
            .rendered()
            .unwrap(),
        )
        .unwrap()
    }

    fn assert_typed_prompt(request: &str) {
        let args = command("kimi", request, None).unwrap().resolve().unwrap();
        let (instructions, delivered) = args[1].split_once("\n\nWorker request:\n").unwrap();
        assert_eq!(delivered, request);
        assert_eq!(
            args[1].len(),
            request.len() + TYPED_REPLY_INSTRUCTIONS.len()
        );
        assert!(instructions.contains("exactly one raw JSON object"));
        assert!(instructions.contains("\"schema\":\"af.worker-reply/1\""));
        assert!(instructions.contains("No prose or Markdown fences"));
        assert!(instructions.contains("array (even for a single payload)"));
        assert!(instructions.contains("matching that port's output_schemas entry"));
    }

    #[test]
    fn typed_request_at_the_byte_limit_accounts_for_fixed_overhead() {
        let schema = json!({"type":"object"});
        let padding = MAX_REQUEST_BYTES - typed_request("", schema.clone()).len();
        // Include multibyte text so the admission boundary is tested in bytes.
        let mut instructions = "é".repeat(padding / 2);
        instructions.push_str(&"x".repeat(padding % 2));
        let request = typed_request(&instructions, schema.clone());
        assert_eq!(request.len(), MAX_REQUEST_BYTES);
        assert_typed_prompt(&request);

        instructions.push('x');
        let oversized = typed_request(&instructions, schema);
        assert_eq!(oversized.len(), MAX_REQUEST_BYTES + 1);
        assert!(command("kimi", &oversized, None).is_err());
    }

    #[test]
    fn schema_heavy_request_passes_the_schema_only_in_the_original_request() {
        let description = "large-schema-marker ".repeat(3500);
        let request = typed_request("Report the evidence.", json!({"description":description}));
        assert!((MAX_REQUEST_BYTES / 2..MAX_REQUEST_BYTES).contains(&request.len()));
        assert_typed_prompt(&request);
    }

    #[test]
    fn admission_prompts_are_untouched() {
        for probe in [PROBE_INPUT, PROBE_INPUT_ALTERNATE] {
            let request = std::str::from_utf8(probe).unwrap();
            let args = command("kimi", request, None).unwrap().resolve().unwrap();
            assert_eq!(args[1].as_bytes(), probe);
        }
    }

    #[test]
    fn prompt_argv_has_only_native_prompt_mode_options() {
        let prompt = "hello\n--yolo";
        for model in [None, Some("kimi-code/kimi-k2.6")] {
            let args = command("kimi", prompt, model).unwrap().resolve().unwrap();
            assert_eq!(
                &args[..4],
                &["-p", prompt, "--output-format", "stream-json"]
            );
            assert_eq!(
                &args[4..],
                model.map(|model| vec!["-m", model]).unwrap_or_default()
            );
            for arg in args.iter().step_by(2) {
                assert!(KIMI_INVOCATION.declares(arg));
            }
        }
        assert!(command("kimi", "x\0y", None).is_err());
        assert!(command("kimi", &"x".repeat(128 * 1024), None).is_err());
        assert!(command("kimi", "hello", Some("--auto")).is_err());
    }

    #[test]
    #[ignore = "requires the installed Kimi 2.7.2 CLI, with no authenticated profile"]
    fn token_free_native_smoke() {
        assert_eq!(
            std::env::var("AF_LIVE_PROVIDER_SMOKE").as_deref(),
            Ok("kimi")
        );
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("config.toml"), "").unwrap();
        let profile = Profile::stage(source.path()).unwrap();
        let profile::PreparedPrompt { workdir, .. } =
            profile::prepare_prompt(&profile, None).unwrap();
        let invoke = |args: &[&str]| {
            std::process::Command::new(KIMI_INVOCATION.program)
                .env_clear()
                .env("HOME", profile.home())
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("KIMI_CODE_WATCH", "0")
                .current_dir(&workdir)
                .args(args)
                .output()
                .unwrap()
        };
        let help = invoke(KIMI_INVOCATION.help_args);
        assert!(help.status.success());
        assert!(
            KIMI_INVOCATION
                .missing_flags(&String::from_utf8_lossy(&help.stdout))
                .is_empty()
        );
        let doctor = invoke(&["doctor", "config"]);
        assert!(doctor.status.success());
        let report = invoke(&["provider", "list", "--json"]);
        assert!(report.status.success());
        let config: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
        assert_eq!(config["models"], serde_json::json!({}));
        let prompt = command("kimi", "Unauthenticated smoke", None)
            .unwrap()
            .resolve()
            .unwrap();
        let result = invoke(&prompt.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(!result.status.success());
        let turn = Turn::parse(&result.stdout);
        assert!(turn.version.is_some());
        assert!(turn.reply.is_none());

        // Compare the two readers on a configured alias without invoking a model. The
        // native JSON catalog can contain API keys, so only use synthetic config here.
        std::fs::write(
            profile.home().join(AUTH_DIR).join("config.toml"),
            r#"default_model = "fixture/model"
[providers.fixture]
type = "kimi"
base_url = "https://example.invalid"
api_key = "synthetic"
[models."fixture/model"]
provider = "fixture"
model = "native-model-id"
max_context_size = 262144
"#,
        )
        .unwrap();
        let report = invoke(&["provider", "list", "--json"]);
        assert!(report.status.success());
        let native: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
        let native_models = native["models"].as_object().unwrap();
        let catalog = configured_models(&profile).unwrap();
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| &model.display_name)
                .collect::<Vec<_>>(),
            native_models.keys().collect::<Vec<_>>()
        );
        assert_eq!(catalog.models[0].display_name, "fixture/model");
    }
}
