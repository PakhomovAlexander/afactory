use super::*;
use std::os::unix::fs::PermissionsExt;

const WORKFLOW: &str = r#"afl 1
workflow claude_review {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.claude_reviewer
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

[providers.claude_reviewer]
backend = "claude-subscription"
endpoint = "claude-cli"
model = "claude-opus-5-6"
reasoning_effort = "low"
credential_ref = "claude-profile:fixture"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"#;

const CLAUDE: &str = r#"#!/bin/sh
set -eu
[ -z "${ANTHROPIC_API_KEY+x}" ] && [ "$CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK" = 1 ] \
    && [ "$CLAUDE_CODE_NO_MODEL_FALLBACK" = 1 ] || exit 45
home="$CLAUDE_CONFIG_DIR"
mode=$(cat "$home/mode")
if [ "$*" = 'auth status --json' ]; then
    if [ "$mode" = api_key ]; then
        echo '{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty"}'
    else
        echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
    fi
    exit 0
fi
for expected in '-p' '--output-format stream-json --verbose' '--model claude-opus-5-6' '--effort low' \
    '--safe-mode' '--restricted' '--permission-mode dontAsk' '--strict-mcp-config' \
    '--disable-slash-commands' '--no-session-persistence' '--tools  --system-prompt Answer the one request' '--json-schema {'; do
    case " $* " in
        *" $expected"*) ;;
        *) exit 48 ;;
    esac
done
prompt=$(cat)
case "$prompt" in
    *'Reviewer role: critic'*) role=critic ;;
    *'Reviewer role: verifier'*'Critic reviewed the excerpt'*) role=verifier ;;
    *) exit 49 ;;
esac
printf '%s\n' "$role" >> "$home/dispatches"
[ "$mode" != interrupted ] || { kill -TERM "$$"; exit 143; }
model=claude-opus-5-6
tool=StructuredOutput
status='"subtype":"success","is_error":false'
input=4
output=7
message_output=1
code=0
if [ "$role" = critic ]; then
    reply='{"blockers":0,"summary":"Critic reviewed the excerpt"}'
else
    reply='{"blockers":0,"summary":"Verified the critique"}'
fi
case "$mode" in
    substituted) model=claude-sonnet-5-6 ;;
    tool) tool=Bash ;;
    overrun) output=129 ;;
    input_overrun) input=2049 ;;
    invalid) reply='{"blockers":"none","summary":"wrong type"}' ;;
    prose) reply=null ;;
    auth_leak) reply='{"blockers":0,"summary":"\u0073k-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}' ;;
    stderr_flood) head -c 9000 /dev/zero >&2 ;;
    cut_off) message_output=9000 ;;
    stdout_flood) output=9000 ;;
    safety_stop) status="$status,\"safety_stops\":1" ;;
    failed_with_usage) status='"subtype":"error_during_execution","is_error":true'; code=1 ;;
    stderr_api_key)
        printf 'API_KEY=fixture-secret-999\n' >&2
        status='"subtype":"error_during_execution","is_error":true'
        code=1
        ;;
    stderr_multiline_challenge)
        printf 'Enter one-time code ABCD-1234\nVisit https://claude.ai/login to continue\n' >&2
        status='"subtype":"error_during_execution","is_error":true'
        code=1
        ;;
    stderr_osc_escape)
        printf '\033]52;c;ZXZpbC1wYXlsb2Fk\007\033[31mupstream overloaded\033[0m\n' >&2
        status='"subtype":"error_during_execution","is_error":true'
        code=1
        ;;
    nested_secret_invalid)
        reply='{"blockers":{"password":"hunter2-fixture-secret"},"summary":"wrong type"}'
        ;;
    custom_invalid_value)
        reply='{"blockers":{"nested":"custom-value-must-never-echo"},"summary":"wrong type"}'
        ;;
    missing_structured_output) ;;
esac
usage="\"usage\":{\"input_tokens\":$input,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":2,\"output_tokens\":$output},"
[ "$mode" != unknown ] || usage=''
[ "$mode" = missing_init ] || printf '{"type":"system","subtype":"init","model":"%s","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}\n' "$model"
if [ "$mode" = missing_structured_output ]; then
    printf '{"type":"assistant","message":{"id":"msg-1","model":"%s","content":[{"type":"text","text":"Plain prose with no structured output"}],"usage":{"input_tokens":%s,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":%s}}}\n' "$model" "$input" "$message_output"
    echo '{"type":"rate_limit_event"}'
    printf '{"type":"result",%s,%s"modelUsage":{"%s":{"inputTokens":%s,"cacheCreationInputTokens":5,"cacheReadInputTokens":2,"outputTokens":%s}},"result":"Plain prose with no structured output"}\n' \
        "$status" "$usage" "$model" "$input" "$output"
    exit "$code"
fi
printf '{"type":"assistant","message":{"id":"msg-1","model":"%s","content":[{"type":"tool_use","id":"call-1","name":"%s","input":%s}],"usage":{"input_tokens":%s,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":%s}}}\n' "$model" "$tool" "$reply" "$input" "$message_output"
[ "$mode" != cut_off ] || { kill -TERM "$$"; exit 143; }
echo '{"type":"rate_limit_event"}'
[ "$mode" != fallback ] || echo '{"type":"system","subtype":"model_refusal_fallback"}'
[ "$mode" != stdout_flood ] || printf '{"type":"note","text":"%09000d"}\n' 0
printf '{"type":"result",%s,%s"modelUsage":{"%s":{"inputTokens":%s,"cacheCreationInputTokens":5,"cacheReadInputTokens":2,"outputTokens":%s}},"result":"{}","structured_output":%s}\n' \
    "$status" "$usage" "$model" "$input" "$output" "$reply"
exit "$code"
"#;

/// The host's route to one CLI and profile, and the workflow that calls it.
struct Route {
    executable: PathBuf,
    executable_digest: String,
    config_dir: PathBuf,
    model: String,
    workflow: String,
    max_attempt_ms: u64,
    max_input_tokens: u64,
    max_output_tokens: u64,
    max_stream_bytes: usize,
}

fn configure(f: &Fixture, mode: &str) -> String {
    configure_workflow(f, mode, WORKFLOW.into())
}

fn configure_workflow(f: &Fixture, mode: &str, workflow: String) -> String {
    f.write("claude-fixture", CLAUDE);
    let executable = f.dir.path().join("claude-fixture").canonicalize().unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("claude-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("mode"), mode).unwrap();
    enroll(
        f,
        &Route {
            executable,
            executable_digest: digest(CLAUDE.as_bytes()),
            config_dir: home.canonicalize().unwrap(),
            model: "claude-opus-5-6".into(),
            workflow,
            max_attempt_ms: 5000,
            max_input_tokens: 2048,
            max_output_tokens: 128,
            max_stream_bytes: 8192,
        },
    )
}

fn enroll(f: &Fixture, route: &Route) -> String {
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
        .insert("claude_review".into(), scope);
    for key in ["root_signatures", "policy_admin_signatures"] {
        trust.as_table_mut().unwrap().remove(key);
    }
    let unsigned = toml::to_string(&trust).unwrap();
    f.sign_trust(&unsigned);

    f.write("env.toml", &ENV.replace("claude-opus-5-6", &route.model));
    f.write("inputs.json", r#"{"excerpt":"fn main() {}"}"#);
    let pin = f.pin(&route.workflow, false);
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {
            "cost_microusd": 0,
            "tokens": 2 * (route.max_input_tokens + route.max_output_tokens)
        },
        "claude_subscriptions": {"claude_reviewer": {
            "pin_digest": pin,
            "repository": "local/example",
            "authority_instance_id": "fixture-claude",
            "executable": route.executable,
            "executable_digest": route.executable_digest,
            "claude_config_dir": route.config_dir,
            "credential_ref": "claude-profile:fixture",
            "model": route.model,
            "effort": "low",
            "max_attempts": 2,
            "max_attempt_ms": route.max_attempt_ms,
            "max_input_tokens": route.max_input_tokens,
            "max_output_tokens": route.max_output_tokens,
            "max_stream_bytes": route.max_stream_bytes,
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
    fs::read_to_string(f.dir.path().join("claude-home/dispatches")).unwrap_or_default()
}

#[test]
fn claude_runs_critic_then_verifier_and_settles_cached_input() {
    let f = Fixture::new();
    let workflow = WORKFLOW.replace(
        "read_only: true",
        "read_only: true\n    workspace_access: readonly",
    );
    let pin = configure_workflow(&f, "observed", workflow);
    let (run, status) = signed_start(&f, &pin, 0);
    assert_eq!(
        status["outputs"]["verdict"],
        json!({"blockers": 0, "summary": "Verified the critique"})
    );
    assert_eq!(dispatches(&f), "critic\nverifier\n");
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
fn claude_rejects_unisolated_overrun_untyped_and_leaking_turns() {
    for (mode, expected_code) in [
        ("substituted", "E_PROVIDER_CLI_EXIT"),
        ("tool", "E_PROVIDER_CLI_EXIT"),
        ("missing_init", "E_PROVIDER_CLI_EXIT"),
        ("unknown", "E_PROVIDER_CLI_EXIT"),
        ("overrun", "E_TOKEN_CEILING_EXCEEDED"),
        ("input_overrun", "E_TOKEN_CEILING_EXCEEDED"),
        ("invalid", "E_SCHEMA_MISMATCH"),
        ("prose", "E_SCHEMA_MISMATCH"),
        ("auth_leak", "E_REDACT_AUTH_MATERIAL"),
        ("fallback", "E_PROVIDER_CLI_EXIT"),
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
fn claude_refuses_an_api_key_login_before_any_model_call() {
    let f = Fixture::new();
    let pin = configure(&f, "api_key");
    let (_, error) = signed_start(&f, &pin, 3);
    assert!(
        error["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("claude.ai sign-in")),
        "error={error}"
    );
    assert_eq!(dispatches(&f), "");
}

#[test]
fn claude_interrupted_turn_reconciles_without_second_launch() {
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

/// Rewrites or inserts one key of the host's Claude route.
fn redeclare(f: &Fixture, key: &str, value: toml::Value) {
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["claude_subscriptions"]["claude_reviewer"]
        .as_table_mut()
        .unwrap()
        .insert(key.into(), value);
    f.write("host.toml", &toml::to_string(&host).unwrap());
}

#[test]
fn claude_resume_refuses_a_changed_declaration_until_the_run_is_finished() {
    let drifts = |f: &Fixture| {
        let home = f.dir.path().join("other-home");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let home = home.canonicalize().unwrap();
        [
            ("max_output_tokens", toml::Value::Integer(127)),
            ("max_input_tokens", toml::Value::Integer(2047)),
            ("claude_config_dir", home.to_str().unwrap().into()),
        ]
    };

    let f = Fixture::new();
    let pin = configure(&f, "interrupted");
    let (run, _) = signed_start(&f, &pin, 3);
    let signed = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    for (key, value) in drifts(&f) {
        redeclare(&f, key, value);
        let resume = f.json(&["resume", &run], 3, None);
        assert!(
            resume["error"].as_str().is_some_and(
                |msg| msg.contains("AFL Claude subscription route differs from the signed run")
            ),
            "{key}: {resume}"
        );
        assert_eq!(dispatches(&f), "critic\n", "{key}");
        f.write("host.toml", &signed);
    }

    // A finished run has nothing left to launch: resume only reads its stored result back.
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    let (run, finished) = signed_start(&f, &pin, 0);
    let launched = dispatches(&f);
    for (key, value) in drifts(&f) {
        redeclare(&f, key, value);
        let resume = f.json(&["resume", &run], 0, None);
        assert_eq!(resume["outputs"], finished["outputs"], "{key}");
        assert_eq!(dispatches(&f), launched, "{key}");
    }
}

#[test]
fn claude_failed_result_retains_reported_token_usage() {
    for (mode, tokens) in [
        ("failed_with_usage", 18),
        ("stderr_flood", 18),
        ("safety_stop", 18),
        ("unknown", 18),
        // Killed after a message that reported more than the reservation.
        ("cut_off", 9011),
        // Over the stream limit before the result reports more than the reservation.
        ("stdout_flood", 9011),
    ] {
        refused_turn_keeps_its_usage(mode, tokens);
    }
}

fn refused_turn_keeps_its_usage(mode: &str, reported: i64) {
    let f = Fixture::new();
    let pin = configure(&f, mode);
    let (run, error) = signed_start(&f, &pin, 3);
    assert!(
        error["error"].as_str().is_some_and(|msg| {
            msg.contains("E_PROVIDER_CLI_EXIT")
                || msg.contains("E_PROVIDER_TRUNCATED")
                || msg.contains("E_TOKEN_CEILING_EXCEEDED")
        }),
        "mode={mode} error={error}"
    );
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let (failure_usage, tokens, reserved): (Option<String>, i64, i64) = db
        .query_row(
            "SELECT provider_failure_usage, tokens, reserved_tokens FROM operation_attempts
             WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        failure_usage
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap()),
        Some(json!({"cost_microusd": 0, "tokens": reported})),
        "{mode}"
    );
    assert_eq!(tokens, reserved.max(reported), "{mode}");
}

#[test]
fn claude_omitted_result_schema_derives_custom_top_level_schema() {
    let custom_workflow = r#"afl 1
schema CustomTriage {
  severity: Text
  score: Int
  notes: Optional<Text>
}
workflow claude_review {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.claude_reviewer
    timeout: 5s
    read_only: true
    result_schema: CustomTriage
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step triage = agent.run(agent: reviewer, context: candidate, role: "triage")
  outputs { triage: triage }
}
"#;
    let custom_claude = r#"#!/bin/sh
set -eu
home="$CLAUDE_CONFIG_DIR"
if [ "$*" = 'auth status --json' ]; then
    echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
    exit 0
fi
case " $* " in
    *'"severity"'*'"score"'*) ;;
    *) echo "missing derived CustomTriage schema in argv: $*" >&2; exit 48 ;;
esac
cat >/dev/null
printf '%s\n' '{"type":"system","subtype":"init","model":"claude-opus-5-6","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}'
reply='{"severity":"high","score":9,"notes":null}'
printf '{"type":"assistant","message":{"id":"msg-1","model":"claude-opus-5-6","content":[{"type":"tool_use","id":"call-1","name":"StructuredOutput","input":%s}],"usage":{"input_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":7}}}\n' "$reply"
printf '{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":7},"modelUsage":{"claude-opus-5-6":{"inputTokens":4,"cacheCreationInputTokens":0,"cacheReadInputTokens":0,"outputTokens":7}},"result":"{}","structured_output":%s}\n' "$reply"
"#;
    let f = Fixture::new();
    f.write("claude-fixture", custom_claude);
    let executable = f.dir.path().join("claude-fixture").canonicalize().unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("claude-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let pin = enroll(
        &f,
        &Route {
            executable,
            executable_digest: digest(custom_claude.as_bytes()),
            config_dir: home.canonicalize().unwrap(),
            model: "claude-opus-5-6".into(),
            workflow: custom_workflow.into(),
            max_attempt_ms: 5000,
            max_input_tokens: 2048,
            max_output_tokens: 128,
            max_stream_bytes: 8192,
        },
    );
    // Remove static result_schema from host.toml so Claude subscription derives CustomTriage from IR.
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["claude_subscriptions"]["claude_reviewer"]
        .as_table_mut()
        .unwrap()
        .remove("result_schema");
    f.write("host.toml", &toml::to_string(&host).unwrap());

    let (_, status) = signed_start(&f, &pin, 0);
    assert_eq!(status["outputs"]["triage"]["severity"], json!("high"));
    assert_eq!(status["outputs"]["triage"]["score"], json!(9));
    assert!(
        status["outputs"]["triage"].get("notes").is_none()
            || status["outputs"]["triage"]["notes"].is_null()
    );
}

#[test]
fn claude_handles_optional_some_field_record_and_rejects_extra_tuple_elements() {
    // 1. Optional<Wrapper> where Wrapper's sole field is named `some`: derived schema accepts
    //    bare {"some":"value"} and normalizer wraps it once so AFL binds it cleanly.
    let some_workflow = r#"afl 1
schema Wrapper {
  some: Text
}
schema Out {
  payload: Optional<Wrapper>
}
workflow claude_review {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.claude_reviewer
    timeout: 5s
    read_only: true
    result_schema: Out
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step wrapped = agent.run(agent: reviewer, context: candidate, role: "wrap")
  outputs { wrapped: wrapped }
}
"#;
    let some_claude = r#"#!/bin/sh
set -eu
if [ "$*" = 'auth status --json' ]; then
    echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
    exit 0
fi
cat >/dev/null
printf '%s\n' '{"type":"system","subtype":"init","model":"claude-opus-5-6","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}'
reply='{"payload":{"some":"value"}}'
printf '{"type":"assistant","message":{"id":"msg-1","model":"claude-opus-5-6","content":[{"type":"tool_use","id":"call-1","name":"StructuredOutput","input":%s}],"usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":8}}}\n' "$reply"
printf '{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":8},"modelUsage":{"claude-opus-5-6":{"inputTokens":5,"cacheCreationInputTokens":0,"cacheReadInputTokens":0,"outputTokens":8}},"result":"{}","structured_output":%s}\n' "$reply"
"#;
    let f = Fixture::new();
    f.write("claude-fixture", some_claude);
    let executable = f.dir.path().join("claude-fixture").canonicalize().unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("claude-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let pin = enroll(
        &f,
        &Route {
            executable,
            executable_digest: digest(some_claude.as_bytes()),
            config_dir: home.canonicalize().unwrap(),
            model: "claude-opus-5-6".into(),
            workflow: some_workflow.into(),
            max_attempt_ms: 5000,
            max_input_tokens: 2048,
            max_output_tokens: 128,
            max_stream_bytes: 8192,
        },
    );
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["claude_subscriptions"]["claude_reviewer"]
        .as_table_mut()
        .unwrap()
        .remove("result_schema");
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (_, status) = signed_start(&f, &pin, 0);
    assert_eq!(
        status["outputs"]["wrapped"]["payload"],
        json!({"some": {"some": "value"}})
    );

    // 2. Permissive explicit schema allowing an array for a 2-element AFL tuple: a 3-element
    //    reply must be rejected (NOT truncated) and preserve observed token usage.
    let tuple_workflow = r#"afl 1
schema PairOut {
  pair: (Int, Text)
}
workflow claude_review {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.claude_reviewer
    timeout: 5s
    read_only: true
    result_schema: PairOut
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step paired = agent.run(agent: reviewer, context: candidate, role: "pair")
  outputs { paired: paired }
}
"#;
    let tuple_claude = r#"#!/bin/sh
set -eu
if [ "$*" = 'auth status --json' ]; then
    echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
    exit 0
fi
cat >/dev/null
printf '%s\n' '{"type":"system","subtype":"init","model":"claude-opus-5-6","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}'
reply='{"pair":[1,"ok","extra"]}'
printf '{"type":"assistant","message":{"id":"msg-1","model":"claude-opus-5-6","content":[{"type":"tool_use","id":"call-1","name":"StructuredOutput","input":%s}],"usage":{"input_tokens":6,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":9}}}\n' "$reply"
printf '{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":6,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":9},"modelUsage":{"claude-opus-5-6":{"inputTokens":6,"cacheCreationInputTokens":0,"cacheReadInputTokens":0,"outputTokens":9}},"result":"{}","structured_output":%s}\n' "$reply"
"#;
    let f = Fixture::new();
    f.write("claude-fixture", tuple_claude);
    let executable = f.dir.path().join("claude-fixture").canonicalize().unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("claude-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let pin = enroll(
        &f,
        &Route {
            executable,
            executable_digest: digest(tuple_claude.as_bytes()),
            config_dir: home.canonicalize().unwrap(),
            model: "claude-opus-5-6".into(),
            workflow: tuple_workflow.into(),
            max_attempt_ms: 5000,
            max_input_tokens: 2048,
            max_output_tokens: 128,
            max_stream_bytes: 8192,
        },
    );
    redeclare(
        &f,
        "result_schema",
        toml::Value::try_from(json!({
            "type": "object",
            "required": ["pair"],
            "properties": {"pair": {"type": "array"}}
        }))
        .unwrap(),
    );
    let (run, err) = signed_start(&f, &pin, 3);
    assert!(
        err["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("InvalidResult")),
        "extra tuple element must fail closed: {err}"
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
        Some(json!({"cost_microusd": 0, "tokens": 15}))
    );
}

#[test]
fn claude_admission_rejects_unverified_readonly_workspace_and_invalid_max_readonly_turns() {
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    let baseline = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();

    // Relative, symlink, group-writable, and mutable-parent readonly_workspace are all refused
    // at admission (requester-challenge / planning) before signing any execution binding.
    let good_ws = f.dir.path().join("good-ws");
    fs::create_dir(&good_ws).unwrap();
    fs::set_permissions(&good_ws, fs::Permissions::from_mode(0o755)).unwrap();
    let symlink_ws = f.dir.path().join("link-ws");
    std::os::unix::fs::symlink(good_ws.canonicalize().unwrap(), &symlink_ws).unwrap();
    let writable_ws = f.dir.path().join("writable-ws");
    fs::create_dir(&writable_ws).unwrap();
    fs::set_permissions(&writable_ws, fs::Permissions::from_mode(0o775)).unwrap();
    let mutable_parent = f.dir.path().join("mutable-parent");
    fs::create_dir(&mutable_parent).unwrap();
    fs::set_permissions(&mutable_parent, fs::Permissions::from_mode(0o777)).unwrap();
    let child_ws = mutable_parent.join("ws");
    fs::create_dir(&child_ws).unwrap();
    fs::set_permissions(&child_ws, fs::Permissions::from_mode(0o755)).unwrap();

    for (label, bad_ws) in [
        ("relative", PathBuf::from("relative/ws")),
        ("symlink", symlink_ws),
        ("writable", writable_ws.canonicalize().unwrap()),
        ("mutable_parent", child_ws.canonicalize().unwrap()),
    ] {
        f.write("host.toml", &baseline);
        redeclare(
            &f,
            "readonly_workspace",
            toml::Value::String(bad_ws.to_string_lossy().into_owned()),
        );
        let res = f.json(
            &[
                "auth-challenge",
                &pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            3,
            None,
        );
        assert!(
            res["error"]
                .as_str()
                .is_some_and(|m| m.contains("readonly_workspace")),
            "{label}: {res}"
        );
    }

    // Out-of-range max_readonly_turns (0 and 33) is refused eagerly at admission even though
    // WORKFLOW does not use workspace_access: readonly.
    for bad_turns in [0i64, 33i64] {
        f.write("host.toml", &baseline);
        redeclare(&f, "max_readonly_turns", toml::Value::Integer(bad_turns));
        let res = f.json(
            &[
                "auth-challenge",
                &pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            3,
            None,
        );
        assert!(
            res["error"]
                .as_str()
                .is_some_and(|m| m.contains("max_readonly_turns")),
            "bad_turns={bad_turns}: {res}"
        );
    }
}

#[test]
fn claude_stderr_sanitizes_credentials_challenges_and_escapes_while_retaining_usage() {
    for (mode, forbidden, expected_present) in [
        (
            "stderr_api_key",
            &["API_KEY", "fixture-secret-999"][..],
            Some("<stderr omitted: matched auth-material filter>"),
        ),
        (
            "stderr_multiline_challenge",
            &["ABCD-1234", "claude.ai"][..],
            Some("<stderr omitted: matched auth-material filter>"),
        ),
        (
            "stderr_osc_escape",
            &["\x1b", "\x07", "ZXZpbC1wYXlsb2Fk"][..],
            Some("upstream overloaded"),
        ),
    ] {
        // 1. Verify JSON error output + observed usage retention.
        let f = Fixture::new();
        let pin = configure(&f, mode);
        let (run, error) = signed_start(&f, &pin, 3);
        let msg = error["error"].as_str().unwrap_or("");
        assert!(msg.contains("E_PROVIDER_CLI_EXIT"), "mode={mode} msg={msg}");
        if let Some(needle) = expected_present {
            assert!(
                msg.contains(needle),
                "mode={mode} expected {needle:?} in {msg}"
            );
        }
        for bad in forbidden {
            assert!(
                !msg.contains(bad),
                "mode={mode} leaked forbidden {bad:?} in JSON error: {msg}"
            );
        }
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
            Some(json!({"cost_microusd": 0, "tokens": 18})),
            "mode={mode} must retain observed usage"
        );

        // 2. Verify human stderr output also never leaks credentials or raw escapes.
        let f_human = Fixture::new();
        let pin_human = configure(&f_human, mode);
        let challenge = f_human.requester_challenge(&pin_human);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let proof = sign(&f_human.starter, canonical.as_bytes());
        let human_args = vec![
            "lang".to_owned(),
            "start".to_owned(),
            pin_human,
            "--inputs".to_owned(),
            "inputs.json".to_owned(),
            "--on-behalf-of".to_owned(),
            STARTER.to_owned(),
            "--requester-nonce".to_owned(),
            challenge["nonce"].as_str().unwrap().to_owned(),
            "--requester-signature".to_owned(),
            proof,
        ];
        let out = f_human
            .command(&[])
            .env(
                "AF_TEST_AFL_ARGS",
                serde_json::to_string(&human_args).unwrap(),
            )
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "mode={mode}");
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("E_PROVIDER_CLI_EXIT"),
            "mode={mode} human={combined}"
        );
        for bad in forbidden {
            assert!(
                !combined.contains(bad),
                "mode={mode} leaked forbidden {bad:?} in human output: {combined}"
            );
        }
    }
}

#[test]
fn claude_schema_mismatch_redacts_rejected_and_schema_values_and_surfaces_missing_reply() {
    // 1. Nested credential assignment inside a schema-violating reply is refused without echoing
    // secret text and retains observed usage.
    let f_secret = Fixture::new();
    let pin_secret = configure(&f_secret, "nested_secret_invalid");
    let (run_secret, err_secret) = signed_start(&f_secret, &pin_secret, 3);
    let msg_secret = err_secret["error"].as_str().unwrap_or("");
    assert!(
        msg_secret.contains("E_REDACT_AUTH_MATERIAL"),
        "expected E_REDACT_AUTH_MATERIAL, got: {msg_secret}"
    );
    assert!(
        !msg_secret.contains("hunter2-fixture-secret") && !msg_secret.contains("password"),
        "leaked nested secret in diagnostic: {msg_secret}"
    );
    let db_secret =
        rusqlite::Connection::open(f_secret.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let usage_secret: Option<String> = db_secret
        .query_row(
            "SELECT provider_failure_usage FROM operation_attempts WHERE run_id = ?1",
            [&run_secret],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        usage_secret
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap()),
        Some(json!({"cost_microusd": 0, "tokens": 18}))
    );

    // 2. Non-credential rejected value is never echoed in E_SCHEMA_MISMATCH; reports path + kind.
    let f_custom = Fixture::new();
    let pin_custom = configure(&f_custom, "custom_invalid_value");
    let (_, err_custom) = signed_start(&f_custom, &pin_custom, 3);
    let msg_custom = err_custom["error"].as_str().unwrap_or("");
    assert!(
        msg_custom.contains("E_SCHEMA_MISMATCH")
            && msg_custom.contains("/blockers")
            && msg_custom.contains("expected type `integer`"),
        "expected structured schema mismatch diagnostic: {msg_custom}"
    );
    assert!(
        !msg_custom.contains("custom-value-must-never-echo"),
        "echoed rejected model value in E_SCHEMA_MISMATCH: {msg_custom}"
    );

    // 3. Admitted schema const carrying credential-like text is never disclosed on mismatch.
    let f_const = Fixture::new();
    let pin_const = configure(&f_const, "observed");
    redeclare(
        &f_const,
        "result_schema",
        toml::Value::try_from(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["blockers", "summary"],
            "properties": {
                "blockers": {"type": "integer"},
                "summary": {"type": "string", "const": "API_KEY=schema-const-secret-888"}
            }
        }))
        .unwrap(),
    );
    let (_, err_const) = signed_start(&f_const, &pin_const, 3);
    let msg_const = err_const["error"].as_str().unwrap_or("");
    assert!(
        msg_const.contains("E_SCHEMA_MISMATCH")
            && msg_const.contains("/summary")
            && msg_const.contains("`const`"),
        "expected safe const schema violation diagnostic: {msg_const}"
    );
    assert!(
        !msg_const.contains("schema-const-secret-888") && !msg_const.contains("API_KEY"),
        "disclosed schema const literal in E_SCHEMA_MISMATCH: {msg_const}"
    );

    // 4. Absent structured_output on an otherwise valid turn surfaces E_SCHEMA_MISMATCH (not
    // E_PROVIDER_CLI_EXIT) while retaining observed usage.
    let f_missing = Fixture::new();
    let pin_missing = configure(&f_missing, "missing_structured_output");
    let (run_missing, err_missing) = signed_start(&f_missing, &pin_missing, 3);
    let msg_missing = err_missing["error"].as_str().unwrap_or("");
    assert!(
        msg_missing.contains("E_SCHEMA_MISMATCH") && !msg_missing.contains("E_PROVIDER_CLI_EXIT"),
        "expected E_SCHEMA_MISMATCH for missing structured_output, got: {msg_missing}"
    );
    let db_missing =
        rusqlite::Connection::open(f_missing.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let usage_missing: Option<String> = db_missing
        .query_row(
            "SELECT provider_failure_usage FROM operation_attempts WHERE run_id = ?1",
            [&run_missing],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        usage_missing
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap()),
        Some(json!({"cost_microusd": 0, "tokens": 18}))
    );
}

#[test]
fn claude_oversized_mounted_prompt_returns_e_prompt_too_large_while_missing_stays_mount_unavailable()
 {
    let workflow = r#"afl 1
workflow claude_mount_review {
  inputs { requirements: ArtifactRef }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.claude_reviewer
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: ["Check mounted requirements"]
    mounts: { requirements: in.requirements }
    max_tokens: 1024
    on_overflow: fail
  }
  step critique = agent.run(agent: reviewer, context: candidate, role: "critic")
  outputs { verdict: critique }
}
"#;
    let f = Fixture::new();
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
        .insert("claude_mount_review".into(), scope);
    for key in ["root_signatures", "policy_admin_signatures"] {
        trust.as_table_mut().unwrap().remove(key);
    }
    f.sign_trust(&toml::to_string(&trust).unwrap());
    f.write("env.toml", ENV);
    f.write("claude-fixture", CLAUDE);
    let executable = f.dir.path().join("claude-fixture").canonicalize().unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("claude-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("mode"), "observed").unwrap();
    let artifacts = f.dir.path().join("artifacts");
    fs::create_dir(&artifacts).unwrap();
    let pin = f.pin(workflow, false);
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 4096},
        "claude_subscriptions": {"claude_reviewer": {
            "pin_digest": pin,
            "repository": "local/example",
            "authority_instance_id": "fixture-claude",
            "executable": executable,
            "executable_digest": digest(CLAUDE.as_bytes()),
            "claude_config_dir": home.canonicalize().unwrap(),
            "credential_ref": "claude-profile:fixture",
            "model": "claude-opus-5-6",
            "effort": "low",
            "max_attempts": 1,
            "max_attempt_ms": 5000,
            "max_input_tokens": 1024,
            "max_output_tokens": 128,
            "max_stream_bytes": 8192,
            "max_result_bytes": 1024,
            "max_request_bytes": 8192,
            "artifact_directory": artifacts.canonicalize().unwrap(),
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

    // 1. Oversized valid mount (> 1024 * 4 = 4096 bytes) returns typed E_PROMPT_TOO_LARGE.
    let oversized = vec![b'x'; 4200];
    let oversized_digest = digest(&oversized);
    fs::write(
        artifacts.join(oversized_digest.strip_prefix("sha256:").unwrap()),
        &oversized,
    )
    .unwrap();
    f.write(
        "inputs.json",
        &json!({
            "requirements": format!("artifact:{oversized_digest}@text/plain:{}", oversized.len())
        })
        .to_string(),
    );
    let (_, over_err) = signed_start(&f, &pin, 3);
    assert!(
        over_err["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("E_PROMPT_TOO_LARGE")),
        "expected E_PROMPT_TOO_LARGE for oversized Claude mount: {over_err}"
    );
    assert_eq!(dispatches(&f), "");

    // 2. Missing mount within budget still returns MountUnavailable.
    let missing_digest = digest(b"never-written");
    f.write(
        "inputs.json",
        &json!({
            "requirements": format!("artifact:{missing_digest}@text/plain:13")
        })
        .to_string(),
    );
    let (_, miss_err) = signed_start(&f, &pin, 3);
    assert!(
        miss_err["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("MountUnavailable")),
        "expected MountUnavailable for missing Claude mount: {miss_err}"
    );
}

/// Two short calls on a real claude.ai login, through the same signed lifecycle.
#[test]
#[ignore = "operator-only: calls the installed Claude Code CLI on AF_LIVE_CLAUDE_PROFILE"]
fn claude_live_smoke() {
    let required = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let executable = PathBuf::from(required("AF_LIVE_CLAUDE_EXECUTABLE"))
        .canonicalize()
        .unwrap();
    let f = Fixture::new();
    let pin = enroll(
        &f,
        &Route {
            executable_digest: digest(&fs::read(&executable).unwrap()),
            executable,
            config_dir: PathBuf::from(required("AF_LIVE_CLAUDE_PROFILE"))
                .canonicalize()
                .unwrap(),
            model: required("AF_LIVE_CLAUDE_MODEL"),
            workflow: WORKFLOW
                .replace("max_active_wall: 30s", "max_active_wall: 110s")
                .replace("timeout: 5s", "timeout: 50s"),
            max_attempt_ms: 50_000,
            max_input_tokens: 32_768,
            max_output_tokens: 4096,
            max_stream_bytes: 1 << 20,
        },
    );
    let (run, status) = signed_start(&f, &pin, 0);
    assert!(
        status["outputs"]["verdict"]["blockers"].is_i64(),
        "{status}"
    );
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let (calls, tokens): (i64, i64) = db
        .query_row(
            "SELECT count(*), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(calls, 2);
    // Observed usage settled both calls; the reservation did not stay charged.
    assert!((1..2 * 36_864).contains(&tokens), "{tokens}");
    eprintln!("verdict {} tokens {tokens}", status["outputs"]["verdict"]);
}

#[test]
fn claude_tool_contract_keeps_subscription_modes_separate() {
    use std::{sync::atomic::AtomicBool, time::Duration};

    use afl_engine::reducer::execution::{Allowance, Call, DispatchKind, OperationPin};

    let f = Fixture::new();
    let pin_digest = configure(&f, "observed");
    let dir = f.dir.path();
    let state = State(dir.join("state/afl"));
    let host_bytes = fs::read_to_string(dir.join("host.toml")).unwrap();
    let host: host::Host = toml::from_str(&host_bytes).unwrap();
    let pinned = LoadedPin::reopen(&state, &pin_digest, &host, false).unwrap();
    let host_doc: toml::Value = toml::from_str(&host_bytes).unwrap();
    let route = host_doc["execution"]["claude_subscriptions"]["claude_reviewer"].clone();
    let config: provider::claude_subscription::Configuration = route.clone().try_into().unwrap();

    let trust_bytes = fs::read_to_string(dir.join("trust.toml")).unwrap();
    let denied_trust = host.verify(&trust_bytes, false, now().unwrap()).unwrap().0;
    let mut allowed: toml::Value = toml::from_str(&trust_bytes).unwrap();
    let table = allowed.as_table_mut().unwrap();
    table.remove("root_signatures");
    table.remove("policy_admin_signatures");
    allowed["packages"]["@af/git@1"] = toml::Value::try_from(json!({
        "allowed_ops": ["apply_patch"],
        "allowed_effect_classes": ["cas_mutation"]
    }))
    .unwrap();
    allowed["packages"].as_table_mut().unwrap().insert(
        "@std/exec@1".into(),
        toml::Value::try_from(json!({
            "allowed_ops": ["run"],
            "allowed_effect_classes": ["sandbox_exec"]
        }))
        .unwrap(),
    );
    let apply = local_git::APPLY;
    let check = local_git::CHECK;
    allowed["workflows"]["claude_review"]["allowed_ops"] =
        toml::Value::try_from(json!(["@std/agent@1.run@1", apply, check])).unwrap();
    f.sign_trust(&toml::to_string(&allowed).unwrap());
    let allowed_trust = host
        .verify(
            &fs::read_to_string(dir.join("trust.toml")).unwrap(),
            false,
            now().unwrap(),
        )
        .unwrap()
        .0;

    let declaration = OperationPin {
        adapter_digest: digest(b"fixture"),
        authority_instance_id: "fixture-claude".into(),
        kind: DispatchKind::Provider,
        ceiling: Allowance {
            tokens: 2200,
            cost_microusd: 0,
        },
    };
    let run = RunContext {
        pin_digest,
        trust_digest: digest(b"trust"),
        trust_serial: 1,
        workflow: "claude_review".into(),
        run_id: "fixture-run".into(),
        repository: "local/example".into(),
        inputs_digest: digest(b"inputs"),
        on_behalf_of: STARTER.into(),
        started_by: STARTER.into(),
    };
    let frame = FrameKey::new("fk1:claude-tools").unwrap();
    let args = json!({
        "model": "claude-opus-5-6",
        "role": "implementation",
        "context": {
            "include": ["fixture source"],
            "max_tokens": 2048,
            "mounts": { "source_tree": "current", "requirements": "reqs", "prior_diff": "diff" }
        },
        "input": { "round": 1, "base_sha": "base", "base_tree_ref": "current", "prior_sha": "prior" }
    });
    let result_type = json!({"kind": "schema", "value": ["@af/git@1/PatchCandidate", {}]});
    let cancellation = AtomicBool::new(false);
    let call = Call {
        frame: &frame,
        operation: "@std/agent@1.run@1",
        arguments: &args,
        provider: Some("claude_reviewer"),
        pin: &declaration,
        timeout: Duration::from_secs(5),
        tools: &[],
        memory_bindings: Vec::new(),
        memory_snapshots: Vec::new(),
        read_only: true,
        workspace_access: None,
        result_type: &result_type,
        cancellation: &cancellation,
        placement: None,
        pool_target: None,
        local_launch_lock: None,
    };
    let ordinary = config.adapter("claude_reviewer", &pinned, None).unwrap();
    ordinary.authorize(&allowed_trust, &run, &call).unwrap();
    ordinary
        .authorize(
            &allowed_trust,
            &run,
            &Call {
                workspace_access: Some("readonly"),
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                pool_target: None,
                ..call
            },
        )
        .unwrap();
    assert!(
        ordinary
            .authorize(
                &allowed_trust,
                &run,
                &Call {
                    read_only: false,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: None,
                    ..call
                }
            )
            .is_err()
    );
    let readonly_tool = [json!({"operation": "@af/workspace@1.read_file@1", "path": "README.md"})];
    assert!(
        ordinary
            .authorize(
                &allowed_trust,
                &run,
                &Call {
                    tools: &readonly_tool,
                    workspace_access: Some("readonly"),
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: None,
                    ..call
                }
            )
            .is_err()
    );

    let mut route = route;
    route.as_table_mut().unwrap().insert(
        "implementer".into(),
        toml::Value::try_from(json!({"artifact_directory": dir})).unwrap(),
    );
    let config: provider::claude_subscription::Configuration = route.try_into().unwrap();
    let repo: local_git::Configuration = serde_json::from_value(json!({
        "repository": dir, "git": dir.join("unused-git"),
        "branches": [], "changed_paths": [], "patch_directory": null,
        "profiles": {"task": {"program": dir.join("unused-check"), "arguments": []}}
    }))
    .unwrap();
    let local = local_git::LocalGit {
        config: &repo,
        repository: &run.repository,
        state: &state,
        run: &run.run_id,
    };
    let implementer = config
        .adapter("claude_reviewer", &pinned, Some(local))
        .unwrap();
    assert!(implementer.authorize(&allowed_trust, &run, &call).is_err());

    for (tools, permitted) in [
        (vec![apply, check], true),
        (vec![check, apply], true),
        (vec![], false),
        (vec![apply], false),
        (vec![check], false),
        (vec![apply, apply], false),
        (vec![apply, check, "@af/podcast@1.script_outline@1"], false),
    ] {
        let tools: Vec<_> = tools.into_iter().map(Value::from).collect();
        let call = Call {
            read_only: false,
            tools: &tools,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            pool_target: None,
            ..call
        };
        assert_eq!(
            implementer.authorize(&allowed_trust, &run, &call).is_ok(),
            permitted,
            "{tools:?}"
        );
    }
    let pair = [Value::from(apply), Value::from(check)];
    let mut stale = args.clone();
    stale["input"]["base_tree_ref"] = json!("stale");
    let writable = Call {
        read_only: false,
        tools: &pair,
        ..call
    };
    assert!(
        implementer
            .authorize(&denied_trust, &run, &writable)
            .is_err()
    );
    assert!(
        implementer
            .authorize(
                &allowed_trust,
                &run,
                &Call {
                    arguments: &stale,
                    ..writable
                }
            )
            .is_err()
    );
    assert!(dispatches(&f).is_empty());
}

#[test]
fn claude_subscription_declaration_reports_exact_mismatched_fields() {
    let f = Fixture::new();
    let pin_digest = configure(&f, "observed");
    let dir = f.dir.path();
    let state = State(dir.join("state/afl"));
    let host_bytes = fs::read_to_string(dir.join("host.toml")).unwrap();
    let host: host::Host = toml::from_str(&host_bytes).unwrap();
    let pinned = LoadedPin::reopen(&state, &pin_digest, &host, false).unwrap();
    let host_doc: toml::Value = toml::from_str(&host_bytes).unwrap();
    let mut route = host_doc["execution"]["claude_subscriptions"]["claude_reviewer"].clone();
    route.as_table_mut().unwrap().insert(
        "pin_digest".into(),
        toml::Value::String(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
        ),
    );
    route.as_table_mut().unwrap().insert(
        "model".into(),
        toml::Value::String("claude-sonnet-4-6".into()),
    );
    let config: provider::claude_subscription::Configuration = route.try_into().unwrap();
    let run = RunContext {
        pin_digest,
        trust_digest: digest(b"trust"),
        trust_serial: 1,
        workflow: "claude_review".into(),
        run_id: "fixture-run".into(),
        repository: "other/repo".into(),
        inputs_digest: digest(b"inputs"),
        on_behalf_of: STARTER.into(),
        started_by: STARTER.into(),
    };
    let err = config
        .declaration("claude_reviewer", &run, &pinned, None)
        .unwrap_err();
    assert!(
        err.message.contains("provider `claude_reviewer`")
            && err.message.contains("mismatched:")
            && err.message.contains("pin_digest")
            && err.message.contains("repository")
            && err.message.contains("model"),
        "expected exact mismatched field names: {}",
        err.message
    );
}
