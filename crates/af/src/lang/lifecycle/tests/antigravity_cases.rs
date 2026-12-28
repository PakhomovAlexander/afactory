use super::*;
use std::os::unix::fs::PermissionsExt;

const WORKFLOW: &str = r#"afl 1
workflow antigravity_review {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.agy_reviewer
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step critique = agent.run(agent: reviewer, context: candidate, role: "critic")
  step verdict = agent.run(agent: reviewer, context: candidate, role: "verifier", input: critique)
  outputs { verdict: verdict }
}
"#;

const ENV: &str = r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100

[providers.agy_reviewer]
backend = "antigravity"
endpoint = "agy-cli"
model = "gemini-4-neon-high"
reasoning_effort = "high"
credential_ref = "antigravity-profile:fixture"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"#;

const AGY: &str = r#"#!/bin/sh
set -eu
for expected in '--input-format stream-json' '--output-format stream-json' '--disable-slash-commands' '--model gemini-4-neon-high' '--effort high' '--sandbox'; do
    case " $* " in
        *" $expected "*) ;;
        *) exit 48 ;;
    esac
done
settings_file=""
prev=""
for arg in "$@"; do
    if [ "$prev" = "--settings" ]; then
        settings_file="$arg"
        break
    fi
    prev="$arg"
done
[ -n "$settings_file" ] && [ -f "$settings_file" ] || exit 47
for denied in '"read_file(*)"' '"command(*)"' '"write_file(*)"' '"mcp(*)"' '"read_url(*)"' '"execute_url(*)"'; do
    grep -Fq "$denied" "$settings_file" || exit 46
done
if grep -Fq '"view_file(*)"' "$settings_file"; then
    exit 45
fi
agy_home="$HOME/.gemini/antigravity-cli"
prompt=$(cat)
case "$prompt" in
    *'AF SYSTEM DIRECTIVE: You are running in a strict read-only zero-tool AFL turn'*) ;;
    *) exit 44 ;;
esac
case "$prompt" in
    *'Reviewer role: critic'*) role=critic ;;
    *'Reviewer role: verifier'*'Critic reviewed the excerpt'*) role=verifier ;;
    *) exit 49 ;;
esac
printf '%s\n' "$role" >> "$agy_home/dispatches"
mode=$(cat "$agy_home/mode")
mkdir -p "$agy_home/conversations" "$agy_home/brain/conv-fixture"
printf 'pb' > "$agy_home/conversations/conv-fixture.pb"
printf 'brain' > "$agy_home/brain/conv-fixture/notes.md"
case "$mode" in
    interrupted) kill -TERM "$$"; exit 143 ;;
    substituted)
        printf '%s\n' '{"event":"init","conversation_id":"conv-fixture","init":{"model":"gemini-4-neon-low"}}'
        printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","structured_output":{"blockers":0,"summary":"Critic reviewed the excerpt"},"usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}}'
        exit 0
        ;;
    invalid)
        reply='{"blockers":"none","summary":"wrong type"}'
        ;;
    auth_leak)
        reply='{"blockers":0,"summary":"leaked sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}'
        ;;
    escaped_fallback_auth_leak)
        printf '%s\n' '{"event":"init","conversation_id":"conv-fixture","init":{"model":"gemini-4-neon-high"}}'
        printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"{\"blockers\":0,\"summary\":\"\\u0073k-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"}","usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}}'
        exit 0
        ;;
    missing_init)
        printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","structured_output":{"blockers":0,"summary":"No init"},"usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}}'
        exit 0
        ;;
    tool_attempt)
        printf '%s\n' '{"event":"init","conversation_id":"conv-fixture","init":{"model":"gemini-4-neon-high"}}'
        printf '%s\n' '{"event":"step_update","step_update":{"tool_name":"read_file"}}'
        printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","structured_output":{"blockers":0,"summary":"tried tool"},"usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}}'
        exit 0
        ;;
    failed_with_usage)
        printf '%s\n' '{"event":"init","conversation_id":"conv-fixture","init":{"model":"gemini-4-neon-high"}}'
        printf '%s\n' '{"event":"result","result":{"status":"ERROR","error":"rate limited","usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}}'
        exit 1
        ;;
    *)
        if [ "$role" = critic ]; then
            reply='{"blockers":0,"summary":"Critic reviewed the excerpt"}'
        else
            reply='{"blockers":0,"summary":"Verified the critique"}'
        fi
        ;;
esac
printf '%s\n' '{"event":"init","conversation_id":"conv-fixture","init":{"model":"gemini-4-neon-high"}}'
printf '%s\n' '{"event":"step_update","step_update":{"step":1}}'
case "$mode" in
    unknown)
        printf '{"event":"result","result":{"status":"SUCCESS","structured_output":%s}}\n' "$reply"
        ;;
    overrun)
        printf '{"event":"result","result":{"status":"SUCCESS","structured_output":%s,"usage":{"input_tokens":11,"output_tokens":129,"total_tokens":140}}}\n' "$reply"
        ;;
    input_overrun)
        printf '{"event":"result","result":{"status":"SUCCESS","structured_output":%s,"usage":{"input_tokens":2049,"output_tokens":7,"total_tokens":2056}}}\n' "$reply"
        ;;
    *)
        printf '{"event":"result","result":{"status":"SUCCESS","structured_output":%s,"usage":{"input_tokens":11,"output_tokens":5,"thinking_tokens":2,"total_tokens":18}}}\n' "$reply"
        ;;
esac
"#;

fn configure(f: &Fixture, mode: &str) -> String {
    let mut trust: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    let scope = toml::from_str(
        r#"repositories = ["local/example"]
allowed_ops = ["@std/agent@1.run@1"]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
    )
    .unwrap();
    trust["workflows"]
        .as_table_mut()
        .unwrap()
        .insert("antigravity_review".into(), scope);
    for key in ["root_signatures", "policy_admin_signatures"] {
        trust.as_table_mut().unwrap().remove(key);
    }
    let unsigned = toml::to_string(&trust).unwrap();
    f.sign_trust(&unsigned);

    f.write("env.toml", ENV);
    f.write("inputs.json", r#"{"excerpt":"fn main() {}"}"#);
    f.write("agy-fixture", AGY);
    let binary = f.dir.path().join("agy-fixture").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("agy-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("mode"), mode).unwrap();

    let pin = f.pin(WORKFLOW, false);
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 4352},
        "antigravity": {"agy_reviewer": {
            "pin_digest": pin,
            "repository": "local/example",
            "authority_instance_id": "fixture-antigravity",
            "executable": binary,
            "executable_digest": digest(AGY.as_bytes()),
            "antigravity_home": home.canonicalize().unwrap(),
            "credential_ref": "antigravity-profile:fixture",
            "model": "gemini-4-neon-high",
            "effort": "high",
            "max_attempts": 2,
            "max_attempt_ms": 5000,
            "max_input_tokens": 2048,
            "max_output_tokens": 128,
            "max_stream_bytes": 8192,
            "max_result_bytes": 1024,
            "result_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["blockers", "summary"],
                "properties": {
                    "blockers": {"type": "integer"},
                    "summary": {"type": "string"}
                }
            }
        }}
    }))
    .unwrap();
    host.as_table_mut()
        .unwrap()
        .insert("execution".into(), execution);
    f.write("host.toml", &toml::to_string(&host).unwrap());
    pin
}

fn signed_start(f: &Fixture, pin: &str, exit: i32) -> (String, Value) {
    let challenge = f.requester_challenge(pin);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let request: Value = serde_json::from_str(canonical).unwrap();
    let run = request["run"]["run_id"].as_str().unwrap().to_owned();
    let proof = sign(&f.starter, canonical.as_bytes());
    let result = f.json(&Fixture::signed_args(pin, &challenge, &proof), exit, None);
    (run, result)
}

fn dispatches(f: &Fixture) -> String {
    fs::read_to_string(f.dir.path().join("agy-home/dispatches")).unwrap_or_default()
}

#[test]
fn memory_for_an_antigravity_call_is_captured_within_its_request_limit() {
    use afl_engine::{
        reducer::execution::{Call, Host},
        storage::FrameKey,
    };

    // Without `max_request_bytes` the token limit of the call bounds its bytes.
    for (request_bytes, expected) in [(None, 1024), (Some(2 * 1024 * 1024), 4096), (Some(64), 64)] {
        let f = Fixture::new();
        let id = configure(&f, "observed");
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        if let Some(bytes) = request_bytes {
            host["execution"]["antigravity"]["agy_reviewer"]["max_request_bytes"] = json!(bytes);
        }
        let host: host::Host = serde_json::from_value(host).unwrap();
        let state = State(f.dir.path().join("state/afl"));
        let pin = LoadedPin::reopen(&state, &id, &host, false).unwrap();
        let inputs = Inputs::parse(r#"{"excerpt":"fn main() {}"}"#.into()).unwrap();
        let mut run = pin.context(&id, &inputs, &host, Some(STARTER)).unwrap();
        execution::BoundExecution::bind(&state, &mut run, &pin, &host).unwrap();
        let bound = execution::BoundExecution::open(&state, &run)
            .unwrap()
            .unwrap();
        let runtime = bound.runtime(&state, &host, &pin, &run, None).unwrap();
        let frame = FrameKey::new("fk1:critique").unwrap();
        let call = Call {
            frame: &frame,
            operation: "@std/agent@1.run@1",
            arguments: &json!({"context": {"include": [], "mounts": {}, "max_tokens": 1024}}),
            provider: Some("agy_reviewer"),
            pin: &bound.policy().providers["agy_reviewer"],
            timeout: std::time::Duration::from_secs(5),
            tools: &[],
            memory_bindings: vec![],
            memory_snapshots: vec![],
            read_only: true,
            result_type: &Value::Null,
            cancellation: runtime.cancellation(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert_eq!(runtime.memory_snapshot_limit(&call), expected);
    }
}

#[test]
fn antigravity_runs_critic_then_verifier_with_observed_usage_and_transcript_cleanup() {
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    let (run, status) = signed_start(&f, &pin, 0);
    assert_eq!(
        status["outputs"]["verdict"],
        json!({"blockers": 0, "summary": "Verified the critique"})
    );
    assert_eq!(dispatches(&f), "critic\nverifier\n");
    assert!(
        !f.dir
            .path()
            .join("agy-home/conversations/conv-fixture.pb")
            .exists()
    );
    assert!(!f.dir.path().join("agy-home/brain/conv-fixture").exists());

    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let totals: (i64, i64) = db
        .query_row(
            "SELECT sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (0, 36));
}

#[test]
fn antigravity_rejects_model_substitution_overruns_invalid_schema_and_auth_leaks() {
    for (mode, expected_code) in [
        ("substituted", "E_PROVIDER_MODEL_MISMATCH"),
        ("unknown", "E_PROVIDER_CLI_EXIT"),
        ("overrun", "E_TOKEN_CEILING_EXCEEDED"),
        ("input_overrun", "E_TOKEN_CEILING_EXCEEDED"),
        ("invalid", "E_SCHEMA_MISMATCH"),
        ("auth_leak", "E_REDACT_AUTH_MATERIAL"),
        ("escaped_fallback_auth_leak", "E_REDACT_AUTH_MATERIAL"),
        ("missing_init", "E_PROVIDER_MODEL_MISMATCH"),
        ("tool_attempt", "E_READONLY_TOOL_ATTEMPT"),
    ] {
        let f = Fixture::new();
        let pin = configure(&f, mode);
        let (_, error) = signed_start(&f, &pin, 3);
        assert!(
            error["error"]
                .as_str()
                .is_some_and(|msg| msg.contains(expected_code)),
            "mode={mode} expected={expected_code} error={error}"
        );
        assert_eq!(dispatches(&f), "critic\n", "mode={mode}");
    }
}

#[test]
fn antigravity_interrupted_turn_reconciles_without_second_launch() {
    let f = Fixture::new();
    let pin = configure(&f, "interrupted");
    let (run, _) = signed_start(&f, &pin, 3);
    assert_eq!(dispatches(&f), "critic\n");

    // Resuming after an ambiguous turn must NOT relaunch the CLI a second time.
    let resume = f.json(&["resume", &run], 3, None);
    assert!(
        resume["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("unresolved")),
        "resume={resume}"
    );
    assert_eq!(dispatches(&f), "critic\n");
}

#[test]
fn antigravity_failed_result_retains_reported_token_usage() {
    let f = Fixture::new();
    let pin = configure(&f, "failed_with_usage");
    let (run, error) = signed_start(&f, &pin, 3);
    assert!(
        error["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("E_PROVIDER_CLI_EXIT") && msg.contains("rate limited")),
        "error={error}"
    );
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let failure_usage: Option<String> = db
        .query_row(
            "SELECT provider_failure_usage FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        failure_usage
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap()),
        Some(json!({"cost_microusd": 0, "tokens": 18}))
    );
}

#[test]
fn antigravity_exit_127_and_home_mode_surface_actionable_diagnostics() {
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    let shim = "#!/bin/sh\necho 'env: node: No such file or directory' >&2\nexit 127\n";
    f.write("agy-fixture", shim);
    let binary = f.dir.path().join("agy-fixture").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["antigravity"]["agy_reviewer"]["executable_digest"] =
        toml::Value::String(digest(shim.as_bytes()));
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (_, failed) = signed_start(&f, &pin, 3);
    let text = failed["error"].as_str().unwrap_or("");
    assert!(
        text.contains("exit 127") && text.contains("missing interpreter `node`"),
        "expected exit 127 safe diagnostic: {text}"
    );
    assert!(
        !text.contains("InvalidResult"),
        "must not collapse exit 127 into InvalidResult: {text}"
    );

    for (exit_code, stderr_line) in [
        (126, "API_KEY=hunter2"),
        (127, "env: hunter2: No such file or directory"),
    ] {
        let f_secret = Fixture::new();
        let pin_secret = configure(&f_secret, "observed");
        let secret_shim = format!("#!/bin/sh\necho '{stderr_line}' >&2\nexit {exit_code}\n");
        f_secret.write("agy-fixture", &secret_shim);
        let binary_secret = f_secret
            .dir
            .path()
            .join("agy-fixture")
            .canonicalize()
            .unwrap();
        fs::set_permissions(&binary_secret, fs::Permissions::from_mode(0o700)).unwrap();
        let mut host_secret: toml::Value =
            toml::from_str(&fs::read_to_string(f_secret.dir.path().join("host.toml")).unwrap())
                .unwrap();
        host_secret["execution"]["antigravity"]["agy_reviewer"]["executable_digest"] =
            toml::Value::String(digest(secret_shim.as_bytes()));
        f_secret.write("host.toml", &toml::to_string(&host_secret).unwrap());
        let (_, secret_failed) = signed_start(&f_secret, &pin_secret, 3);
        let secret_text = secret_failed["error"].as_str().unwrap_or("");
        assert!(
            secret_text.contains(&format!("exit {exit_code}"))
                && !secret_text.contains("API_KEY")
                && !secret_text.contains("hunter2"),
            "must withhold stderr tokens on exit {exit_code}: {secret_text}"
        );
    }

    let f2 = Fixture::new();
    let pin2 = configure(&f2, "observed");
    let home = f2.dir.path().join("agy-home").canonicalize().unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
    let (_, mode_err) = signed_start(&f2, &pin2, 3);
    let mode_text = mode_err["error"].as_str().unwrap_or("");
    assert!(
        mode_text.contains("0755") && mode_text.contains("chmod 700"),
        "expected mode + chmod hint: {mode_text}"
    );
}
