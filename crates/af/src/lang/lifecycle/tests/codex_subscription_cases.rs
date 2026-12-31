use super::*;
use std::os::unix::fs::PermissionsExt;

const WORKFLOW: &str =
    include_str!("../../../../../../fixtures/afl-approval/codex-subscription.afl");
const CODEX: &str = r#"#!/bin/sh
set -eu
test -z "${OPENAI_API_KEY+x}${CODEX_API_KEY+x}"
case " $* " in
    *" forced_login_method=\"chatgpt\" "*) ;;
    *) exit 47 ;;
esac
case " $* " in
    *" login status ")
        if [ "$(cat "$CODEX_HOME/mode")" = api ]; then
            echo 'Logged in using an API key' >&2
        else
            echo 'Logged in using ChatGPT' >&2
        fi
        exit 0
        ;;
esac
for expected in '--ephemeral' '--ignore-user-config' '--ignore-rules' '--sandbox read-only' 'features.shell_tool=false' '--ask-for-approval never'; do
    case " $* " in
        *" $expected "*) ;;
        *) exit 48 ;;
    esac
done
prompt=$(cat)
case "$prompt" in
    *'Reviewer role: critic'*) role=critic ;;
    *'Reviewer role: verifier'*'Critic reviewed the excerpt'*) role=verifier ;;
    *) exit 49 ;;
esac
printf '%s\n' "$role" >> "$CODEX_HOME/dispatches"
mode=$(cat "$CODEX_HOME/mode")
case "$mode" in
    interrupted) kill -TERM "$$"; exit 143 ;;
    invalid) reply='{"blockers":"none","summary":"wrong type"}' ;;
    *) if [ "$role" = critic ]; then
           reply='{"blockers":0,"summary":"Critic reviewed the excerpt"}'
       else
           reply='{"blockers":0,"summary":"Verified the critique"}'
       fi ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"fixture"}' '{"type":"turn.started"}'
printf '{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n' "$(printf '%s' "$reply" | sed 's/"/\\"/g')"
case "$mode" in
    unknown) printf '%s\n' '{"type":"turn.completed"}' ;;
    overrun) printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":11,"output_tokens":129}}' ;;
    *) printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":11,"cached_input_tokens":3,"output_tokens":7}}' ;;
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
        .insert("subscription_review".into(), scope);
    for key in ["root_signatures", "policy_admin_signatures"] {
        trust.as_table_mut().unwrap().remove(key);
    }
    let unsigned = toml::to_string(&trust).unwrap();
    f.write("unsigned.toml", &unsigned);
    let canonical = f.run(&["trust-preimage", "unsigned.toml"], None);
    assert!(canonical.status.success());
    assert!(
        canonical
            .stdout
            .ends_with(&VerifiedTrust::signing_bytes(&unsigned).unwrap())
    );
    f.sign_trust(&unsigned);

    f.write(
        "env.toml",
        include_str!("../../../../../../fixtures/afl-approval/codex-subscription.env.toml"),
    );
    f.write(
        "inputs.json",
        include_str!("../../../../../../fixtures/afl-approval/codex-subscription.inputs.json"),
    );
    f.write("codex-fixture", CODEX);
    let binary = f.dir.path().join("codex-fixture").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("codex-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("mode"), mode).unwrap();

    let pin = f.pin(WORKFLOW, false);
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 4352},
        "codex_subscriptions": {"personal": {
            "pin_digest": pin, "repository":"local/example",
            "authority_instance_id":"fixture-subscription",
            "executable": binary, "executable_digest": digest(CODEX.as_bytes()),
            "codex_home": home.canonicalize().unwrap(), "credential_ref":"codex-profile:fixture",
            "model":"gpt-6.2-sol", "effort":"low",
            "max_attempts":2, "max_attempt_ms":5000,
            "max_input_tokens":2048, "max_output_tokens":128,
            "max_stream_bytes":8192, "max_result_bytes":1024,
            "result_schema":{
                "type":"object", "additionalProperties":false,
                "required":["blockers","summary"],
                "properties":{"blockers":{"type":"integer"},"summary":{"type":"string"}}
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
    fs::read_to_string(f.dir.path().join("codex-home/dispatches")).unwrap_or_default()
}

#[test]
fn exact_pin_runs_critic_then_typed_verifier_with_observed_or_reserved_usage() {
    for (mode, tokens) in [("observed", 36), ("unknown", 4352)] {
        let f = Fixture::new();
        let pin = configure(&f, mode);
        let (run, status) = signed_start(&f, &pin, 0);
        assert_eq!(
            status["outputs"]["verdict"],
            json!({
                "blockers": 0, "summary": "Verified the critique"
            })
        );
        assert_eq!(dispatches(&f), "critic\nverifier\n");
        let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
        let totals: (i64, i64, i64) = db.query_row(
            "SELECT count(*), sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(totals, (2, 0, tokens));
        f.json(&["resume", &run], 0, None);
        assert_eq!(dispatches(&f), "critic\nverifier\n");
    }
}

#[test]
fn host_pin_mismatch_refuses_requester_challenge_before_dispatch() {
    let f = Fixture::new();
    let original_pin = configure(&f, "observed");
    let unsigned = fs::read_to_string(f.dir.path().join("unsigned.toml")).unwrap();
    f.sign_trust(&unsigned.replace("serial = 1", "serial = 2"));
    let other_pin = f.pin(WORKFLOW, false);
    assert_ne!(other_pin, original_pin);
    let refused = f.json(
        &[
            "auth-challenge",
            &other_pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ],
        3,
        None,
    );
    assert!(
        refused
            .to_string()
            .contains("differs from the admitted Pin")
    );
    assert_eq!(dispatches(&f), "");
}

#[test]
fn schema_refusal_and_interruption_reconcile_without_second_launch() {
    for (mode, observed) in [
        ("invalid", Some(18)),
        ("overrun", Some(140)),
        ("interrupted", None),
    ] {
        let f = Fixture::new();
        let pin = configure(&f, mode);
        let (run, _) = signed_start(&f, &pin, 3);
        assert_eq!(dispatches(&f), "critic\n");
        f.json(&["resume", &run], 3, None);
        assert_eq!(dispatches(&f), "critic\n");
        let store = State(f.dir.path().join("state/afl")).store(false).unwrap();
        let effects = store.list_run_effects(&run).unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(
            store
                .provider_failure_usage(&effects[0].request.key)
                .unwrap()
                .map(|usage| usage.tokens),
            observed
        );
    }
}

// Exercise the admitted subprocess and its complete usage on hosts where Store
// admission or atomic filesystem operations also need separate qualification.
#[test]
fn admitted_transport_invokes_the_cli_and_validates_the_typed_turn() {
    for (mode, dispatch_log) in [
        ("observed", "critic\nverifier\n"),
        ("unknown", "critic\nverifier\n"),
        ("invalid", "critic\n"),
        ("overrun", "critic\n"),
        ("interrupted", "critic\n"),
        ("api", ""),
    ] {
        let f = Fixture::new();
        let pin = configure(&f, mode);
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lang::lifecycle::tests::codex_subscription_cases::transport_fixture_process",
                "--nocapture",
            ])
            .current_dir(f.dir.path())
            .env("XDG_STATE_HOME", f.dir.path().join("state"))
            .env("AF_TEST_AFL_HOST_FILE", f.dir.path().join("host.toml"))
            .env("AF_TEST_AFL_SUBSCRIPTION_PIN", &pin)
            .output()
            .unwrap();
        assert!(output.status.success(), "{mode}: {output:?}");
        assert_eq!(dispatches(&f), dispatch_log, "{mode}");
    }
}

#[test]
fn transport_fixture_process() {
    use afl_engine::{
        reducer::execution::{Call, Host, Observation},
        storage::{ConsumerBinding, EffectKey, EffectRequest, FrameKey},
    };
    use std::time::Duration;

    let Ok(id) = std::env::var("AF_TEST_AFL_SUBSCRIPTION_PIN") else {
        return;
    };
    let host = host::Host::load().unwrap();
    let state = State::locate(false).unwrap();
    let loaded = LoadedPin::reopen(&state, &id, &host, false).unwrap();
    let input = Inputs::parse(read_text(Path::new("inputs.json")).unwrap()).unwrap();
    let mut run = loaded.context(&id, &input, &host, Some(STARTER)).unwrap();
    execution::BoundExecution::bind(&state, &mut run, &loaded, &host).unwrap();
    let bound = execution::BoundExecution::open(&state, &run)
        .unwrap()
        .unwrap();
    let runtime = bound.runtime(&state, &host, &loaded, &run, None).unwrap();
    let pin = &bound.policy().providers["personal"];
    let frame = FrameKey::new("fk1:critique").unwrap();
    let operation = "@std/agent@1.run@1";
    let arguments = json!({
        "provider":"personal", "role":"critic",
        "context":{"include":[input.values["excerpt"]], "mounts":{}, "max_tokens":2048}
    });
    let call = Call {
        frame: &frame,
        operation,
        arguments: &arguments,
        provider: Some("personal"),
        pin,
        timeout: Duration::from_secs(5),
        tools: &[],
        memory_bindings: vec![],
        memory_snapshots: vec![],
        read_only: true,
        result_type: &json!({"kind":"schema","value":["@std/agent@1/ReviewReport"]}),
        cancellation: runtime.cancellation(),
        placement: None,
        pool_target: None,
        local_launch_lock: None,
        workspace_access: None,
    };
    assert!(runtime.authorize(&run, &call).is_ok());
    // Memory is captured within the same limit that this adapter applies to the call.
    assert_eq!(runtime.memory_snapshot_limit(&call), 2048);
    let (adapter, live) = runtime.adapter(&call).unwrap();
    assert_eq!(live, pin);
    assert!(adapter.uses_token_only_budget());
    let effect = |call: &Call<'_>| EffectRequest {
        key: EffectKey {
            authority_instance_id: pin.authority_instance_id.clone(),
            effect_id: call.frame.as_str().into(),
        },
        run_id: run.run_id.clone(),
        frame: call.frame.clone(),
        idempotency_key: call.frame.as_str().into(),
        consumer: ConsumerBinding {
            op_id: operation.into(),
            args_jcs: serde_json::to_vec(call.arguments).unwrap(),
        },
    };
    let mode = fs::read_to_string("codex-home/mode").unwrap();
    let critique = effect(&call);
    let result = adapter.dispatch_with_usage(&call, &critique);
    let observed = match mode.as_str() {
        "invalid" => Some(18),
        "overrun" => Some(140),
        "api" | "interrupted" => None,
        _ => {
            let (criticism, usage) = result.unwrap();
            let expected = (mode == "observed").then_some(18);
            assert_eq!(usage.map(|usage| usage.tokens), expected);
            let arguments = json!({
                "provider":"personal", "role":"verifier", "input": criticism,
                "context":call.arguments["context"]
            });
            let frame = FrameKey::new("fk1:verdict").unwrap();
            let verify = Call {
                arguments: &arguments,
                frame: &frame,
                ..call
            };
            runtime.authorize(&run, &verify).unwrap();
            let (verdict, usage) = adapter
                .dispatch_with_usage(&verify, &effect(&verify))
                .unwrap();
            assert_eq!(
                verdict,
                json!({"blockers":0,"summary":"Verified the critique"})
            );
            assert_eq!(usage.map(|usage| usage.tokens), expected);
            return;
        }
    };
    match result.unwrap_err() {
        afl_engine::reducer::Error::ObservedProviderUsage { usage, .. } => {
            assert_eq!(Some(usage.tokens), observed);
        }
        _ => assert_eq!(observed, None),
    }
    assert!(matches!(
        adapter.reconcile(&call, &critique).unwrap(),
        Observation::Unknown
    ));
}

#[test]
fn bounded_for_each_branch_critic_verifier_audit_and_bounds() {
    let workflow = r#"afl 1

agent template audit_reviewer {
  provider: env.personal
  read_only: true
  timeout: 5s
  retries: 0
  result_schema: "@std/agent@1/EvalVerdict"
}

workflow bounded_subscription_audit {
  inputs {
    items: List<Text>
  }

  limits {
    max_active_wall: 5m
    max_wall: 5m
    max_cost_usd: 1
  }

  agent critic from audit_reviewer {
    role: "audit-critic"
  }

  agent verifier from audit_reviewer {
    role: "audit-verifier"
  }

  step assessments = for_each item in in.items with (max_items: 12, parallel: 1) {
    context step_ctx {
      include: [item]
      max_tokens: 1024
      on_overflow: fail
    }

    step first = agent.run(
      agent: critic
      context: step_ctx
    )

    step second = branch first.accepted {
      true => {
        context verify_ctx {
          include: [item, first.reason]
          max_tokens: 1024
          on_overflow: fail
        }
        step gate = agent.run(
          agent: verifier
          context: verify_ctx
        )
        emit gate
      }
      else => {
        emit first
      }
    }

    yield second
  }

  outputs {
    coverage: assessments
  }
}
"#;

    let codex_audit = r#"#!/bin/sh
set -eu
case " $* " in
    *" login status "*)
        printf 'Logged in using ChatGPT\n'
        exit 0
        ;;
esac
prompt=$(cat)
case "$prompt" in
    *'Reviewer role: audit-critic'*'keep-item'*)
        printf 'critic-keep\n' >> "$CODEX_HOME/dispatches"
        reply='{"accepted":true,"reason":"kept"}'
        ;;
    *'Reviewer role: audit-critic'*'drop-item'*)
        printf 'critic-drop\n' >> "$CODEX_HOME/dispatches"
        reply='{"accepted":false,"reason":"dropped"}'
        ;;
    *'Reviewer role: audit-verifier'*'keep-item'*)
        printf 'verifier-keep\n' >> "$CODEX_HOME/dispatches"
        reply='{"accepted":true,"reason":"verified-keep"}'
        ;;
    *) exit 49 ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"fixture"}' '{"type":"turn.started"}'
printf '{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n' "$(printf '%s' "$reply" | sed 's/"/\\"/g')"
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":11,"output_tokens":7}}'
"#;

    let setup = |max_attempts: usize| -> (Fixture, String) {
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
            .insert("bounded_subscription_audit".into(), scope);
        for key in ["root_signatures", "policy_admin_signatures"] {
            trust.as_table_mut().unwrap().remove(key);
        }
        f.sign_trust(&toml::to_string(&trust).unwrap());
        f.write(
            "env.toml",
            include_str!("../../../../../../fixtures/afl-approval/codex-subscription.env.toml"),
        );
        f.write("inputs.json", r#"{"items":["keep-item","drop-item"]}"#);
        f.write("codex-fixture", codex_audit);
        let binary = f.dir.path().join("codex-fixture").canonicalize().unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let home = f.dir.path().join("codex-home");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let pin = f.pin(workflow, false);
        let mut host: toml::Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        let execution = toml::Value::try_from(json!({
            "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
            "run_ceiling": {"cost_microusd": 0, "tokens": 52224},
            "codex_subscriptions": {"personal": {
                "pin_digest": pin, "repository":"local/example",
                "authority_instance_id":"fixture-subscription",
                "executable": binary, "executable_digest": digest(codex_audit.as_bytes()),
                "codex_home": home.canonicalize().unwrap(), "credential_ref":"codex-profile:fixture",
                "model":"gpt-6.2-sol", "effort":"low",
                "max_attempts": max_attempts, "max_attempt_ms":5000,
                "max_input_tokens":2048, "max_output_tokens":128,
                "max_stream_bytes":8192, "max_result_bytes":1024,
                "result_schema":{
                    "type":"object", "additionalProperties":false,
                    "required":["accepted","reason"],
                    "properties":{"accepted":{"type":"boolean"},"reason":{"type":"string"}}
                }
            }}
        }))
        .unwrap();
        host.as_table_mut()
            .unwrap()
            .insert("execution".into(), execution);
        f.write("host.toml", &toml::to_string(&host).unwrap());
        (f, pin)
    };

    // 12-item worst-case bound is 12 * (1 critic + max(1 verifier, 0)) = 24.
    // max_attempts=23 must refuse before any dispatch.
    let (f_refused, pin_refused) = setup(23);
    let refused = f_refused.json(
        &[
            "auth-challenge",
            &pin_refused,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ],
        3,
        None,
    );
    assert!(
        refused
            .to_string()
            .contains("exceeds the admitted attempt count"),
        "{refused}"
    );
    assert_eq!(dispatches(&f_refused), "");

    // max_attempts=24 admits the 12-item bound; 2 input items run critic twice and verifier once.
    let (f, pin) = setup(24);
    let (run, status) = signed_start(&f, &pin, 0);
    assert_eq!(
        status["outputs"]["coverage"],
        json!([
            {"accepted": true, "reason": "verified-keep"},
            {"accepted": false, "reason": "dropped"}
        ])
    );
    assert_eq!(dispatches(&f), "critic-keep\nverifier-keep\ncritic-drop\n");
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let totals: (i64, i64, i64) = db
        .query_row(
            "SELECT count(*), sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(totals, (3, 0, 54));
    f.json(&["resume", &run], 0, None);
    assert_eq!(dispatches(&f), "critic-keep\nverifier-keep\ncritic-drop\n");
}

#[test]
fn codex_subscription_mounts_artifact_directory() {
    let workflow = r#"afl 1
workflow mount_subscription_review {
  inputs { requirements: ArtifactRef }
  limits { max_wall: 5m, max_active_wall: 4m, max_cost_usd: 1 }
  agent reviewer {
    read_only: true
    provider: env.personal
    model: "gpt-6.2-sol"
    role: "Artifact reviewer"
    result_schema: "@std/agent@1/EvalVerdict"
    timeout: 5s
  }
  context ctx {
    include: ["Check requirements"]
    mounts: { requirements: in.requirements }
    max_tokens: 1024
    on_overflow: fail
  }
  step verdict = agent.run(agent: reviewer, context: ctx, input: { check: true }, timeout: 5s)
  outputs { verdict: verdict }
}
"#;
    let codex_script = r#"#!/bin/sh
set -eu
case " $* " in
    *" login status ") echo 'Logged in using ChatGPT' >&2; exit 0 ;;
esac
prompt=$(cat)
case "$prompt" in
    *'Context artifact requirements:'*'Must verify mounted spec'*) ;;
    *) exit 61 ;;
esac
echo '{"type":"item.completed","item":{"type":"agent_message","text":"{\"accepted\":true,\"reason\":\"mounted\"}"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":30,"output_tokens":10}}'
"#;
    let f = Fixture::new();
    let mut trust: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
    let scope: toml::Value = toml::from_str(
        r#"
repositories = ["local/example"]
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
        .insert("mount_subscription_review".into(), scope);
    for key in ["root_signatures", "policy_admin_signatures"] {
        trust.as_table_mut().unwrap().remove(key);
    }
    f.sign_trust(&toml::to_string(&trust).unwrap());
    f.write(
        "env.toml",
        include_str!("../../../../../../fixtures/afl-approval/codex-subscription.env.toml"),
    );
    let requirements = b"Must verify mounted spec";
    let requirements_digest = digest(requirements);
    let artifacts = f.dir.path().join("artifacts");
    fs::create_dir(&artifacts).unwrap();
    fs::write(
        artifacts.join(requirements_digest.strip_prefix("sha256:").unwrap()),
        requirements,
    )
    .unwrap();
    let req_ref = format!(
        "artifact:{requirements_digest}@text/plain:{}",
        requirements.len()
    );
    f.write("inputs.json", &json!({"requirements": req_ref}).to_string());
    f.write("codex-fixture", codex_script);
    let binary = f.dir.path().join("codex-fixture").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("codex-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let pin = f.pin(workflow, false);
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 4096},
        "codex_subscriptions": {"personal": {
            "pin_digest": pin, "repository": "local/example",
            "authority_instance_id": "fixture-subscription",
            "executable": binary, "executable_digest": digest(codex_script.as_bytes()),
            "codex_home": home.canonicalize().unwrap(), "credential_ref": "codex-profile:fixture",
            "model": "gpt-6.2-sol", "effort": "low",
            "max_attempts": 1, "max_attempt_ms": 5000,
            "max_input_tokens": 1024, "max_output_tokens": 128,
            "max_stream_bytes": 8192, "max_result_bytes": 1024,
            "max_request_bytes": 8192,
            "artifact_directory": artifacts.canonicalize().unwrap(),
            "result_schema": {
                "type": "object", "additionalProperties": false,
                "required": ["accepted", "reason"],
                "properties": {"accepted": {"type": "boolean"}, "reason": {"type": "string"}}
            }
        }}
    }))
    .unwrap();
    host.as_table_mut()
        .unwrap()
        .insert("execution".into(), execution);
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (run, status) = signed_start(&f, &pin, 0);
    assert_eq!(
        status["outputs"]["verdict"],
        json!({"accepted": true, "reason": "mounted"})
    );
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let totals: (i64, i64) = db
        .query_row(
            "SELECT sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (0, 40));

    // max_request_bytes above context.max_tokens * MAX_BYTES_PER_INPUT_TOKEN must never bypass
    // the pre-dispatch input_tokens byte bound (1024 * 4 = 4096 bytes < 4200 < max_request_bytes=8192).
    let oversized = vec![b'x'; 4200];
    let oversized_digest = digest(&oversized);
    fs::write(
        artifacts.join(oversized_digest.strip_prefix("sha256:").unwrap()),
        &oversized,
    )
    .unwrap();
    let oversized_ref = format!("artifact:{oversized_digest}@text/plain:{}", oversized.len());
    f.write(
        "inputs.json",
        &json!({"requirements": oversized_ref}).to_string(),
    );
    let (_, failed) = signed_start(&f, &pin, 1);
    // Refused before the provider process started, so the run ends.
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(
        failed["reason"]
            .as_str()
            .is_some_and(|msg| msg.contains("E_PROMPT_TOO_LARGE")),
        "expected typed E_PROMPT_TOO_LARGE for oversized mount: {failed}"
    );

    // Missing mount within budget still returns MountUnavailable.
    let missing_digest = digest(b"absent-artifact");
    f.write(
        "inputs.json",
        &json!({
            "requirements": format!("artifact:{missing_digest}@text/plain:15")
        })
        .to_string(),
    );
    let (_, missing_err) = signed_start(&f, &pin, 3);
    assert!(
        missing_err["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("MountUnavailable")),
        "expected MountUnavailable for missing mount: {missing_err}"
    );
}

#[test]
fn codex_prompt_oversize_and_auth_material_return_typed_diagnostics() {
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    // Prompt containing a literal auth-material marker fails with [E_REDACT_AUTH_MATERIAL] before launch.
    let marker = format!("Do not emit {}", "refresh_token");
    f.write("inputs.json", &json!({"excerpt": marker}).to_string());
    let (_, auth_err) = signed_start(&f, &pin, 1);
    assert_eq!(auth_err["status"], "failed", "{auth_err}");
    assert!(
        auth_err["reason"]
            .as_str()
            .is_some_and(|msg| msg.contains("E_REDACT_AUTH_MATERIAL")),
        "expected E_REDACT_AUTH_MATERIAL, got: {auth_err}"
    );
    assert_eq!(dispatches(&f), "");

    // Prompt exceeding request_limit fails with [E_PROMPT_TOO_LARGE] before launch.
    let huge = "a".repeat(20_000);
    f.write("inputs.json", &json!({"excerpt": huge}).to_string());
    let (_, size_err) = signed_start(&f, &pin, 1);
    assert_eq!(size_err["status"], "failed", "{size_err}");
    assert!(
        size_err["reason"]
            .as_str()
            .is_some_and(|msg| msg.contains("E_PROMPT_TOO_LARGE")),
        "expected E_PROMPT_TOO_LARGE, got: {size_err}"
    );
    assert_eq!(dispatches(&f), "");
}

#[test]
fn codex_login_exit_127_and_shebang_diagnostics_are_distinct_from_auth() {
    // 1. Login status exit 127 surfaces bounded stderr + native binary hint (not ChatGPT sign-in).
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    let shim_login = "#!/bin/sh\necho 'env: node: No such file or directory' >&2\nexit 127\n";
    f.write("codex-fixture", shim_login);
    let binary = f.dir.path().join("codex-fixture").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["codex_subscriptions"]["personal"]["executable_digest"] =
        toml::Value::String(digest(shim_login.as_bytes()));
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (_, failed) = signed_start(&f, &pin, 3);
    let text = failed["error"].as_str().unwrap_or("");
    assert!(text.contains("exit 127"), "expected exit 127: {text}");
    assert!(
        text.contains("missing interpreter `node`"),
        "expected safe interpreter diagnostic: {text}"
    );
    assert!(
        text.contains("native `codex` binary"),
        "expected native binary hint: {text}"
    );
    assert!(
        !text.contains("ChatGPT sign-in"),
        "must not misdiagnose exit 127 as sign-in failure: {text}"
    );

    // 2. Recognized auth material, secret assignments, unlabelled secrets, and unmarked secrets in
    // the env command position on exit-126/127 stderr are all withheld.
    for (exit_code, stderr_line, forbidden) in [
        (
            127,
            "Authorization: Bearer sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "sk-ant-api03",
        ),
        (126, "API_KEY=hunter2", "hunter2"),
        (
            127,
            "unlabelled-secret-payload-9f8e7d6c5b4a",
            "unlabelled-secret-payload-9f8e7d6c5b4a",
        ),
        (127, "env: hunter2: No such file or directory", "hunter2"),
    ] {
        let f2 = Fixture::new();
        let pin2 = configure(&f2, "observed");
        let script = format!("#!/bin/sh\necho '{stderr_line}' >&2\nexit {exit_code}\n");
        f2.write("codex-fixture", &script);
        let binary2 = f2.dir.path().join("codex-fixture").canonicalize().unwrap();
        fs::set_permissions(&binary2, fs::Permissions::from_mode(0o700)).unwrap();
        let mut host2: toml::Value =
            toml::from_str(&fs::read_to_string(f2.dir.path().join("host.toml")).unwrap()).unwrap();
        host2["execution"]["codex_subscriptions"]["personal"]["executable_digest"] =
            toml::Value::String(digest(script.as_bytes()));
        f2.write("host.toml", &toml::to_string(&host2).unwrap());
        let (_, failed2) = signed_start(&f2, &pin2, 3);
        let text2 = failed2["error"].as_str().unwrap_or("");
        assert!(
            text2.contains(&format!("exit {exit_code}")),
            "expected exit {exit_code}: {text2}"
        );
        assert!(
            !text2.contains(forbidden) && !text2.contains("API_KEY"),
            "leaked stderr secret ({forbidden}): {text2}"
        );
    }

    // 3. Unresolvable `#!/usr/bin/env <missing>` shebang is refused at installation check.
    let f3 = Fixture::new();
    let pin3 = configure(&f3, "observed");
    let missing_interp = "#!/usr/bin/env nonexistent_afl_node_interp_999\nconsole.log('hi');\n";
    f3.write("codex-fixture", missing_interp);
    let binary3 = f3.dir.path().join("codex-fixture").canonicalize().unwrap();
    fs::set_permissions(&binary3, fs::Permissions::from_mode(0o700)).unwrap();
    let mut host3: toml::Value =
        toml::from_str(&fs::read_to_string(f3.dir.path().join("host.toml")).unwrap()).unwrap();
    host3["execution"]["codex_subscriptions"]["personal"]["executable_digest"] =
        toml::Value::String(digest(missing_interp.as_bytes()));
    f3.write("host.toml", &toml::to_string(&host3).unwrap());
    let (_, failed3) = signed_start(&f3, &pin3, 3);
    let text3 = failed3["error"].as_str().unwrap_or("");
    assert!(
        text3.contains("`/usr/bin/env` shebang")
            && text3.contains("PATH=/usr/bin:/bin")
            && !text3.contains("nonexistent_afl_node_interp_999"),
        "expected shebang diagnostic without echoing unknown token: {text3}"
    );
}

#[test]
fn codex_home_mode_and_non_canonical_path_diagnostics_are_actionable() {
    let f = Fixture::new();
    let pin = configure(&f, "observed");
    let home = f.dir.path().join("codex-home").canonicalize().unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
    let (_, mode_err) = signed_start(&f, &pin, 3);
    let mode_text = mode_err["error"].as_str().unwrap_or("");
    assert!(
        mode_text.contains("0755") && mode_text.contains("chmod 700"),
        "expected mode + chmod hint: {mode_text}"
    );

    // Non-canonical symlink path prints the exact canonical target.
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let link = f.dir.path().join("codex-home-link");
    std::os::unix::fs::symlink(&home, &link).unwrap();
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["codex_subscriptions"]["personal"]["codex_home"] =
        toml::Value::String(link.display().to_string());
    // Also verify lifecycle::host::Host accepts simulation_repositories without deny_unknown_fields refusal.
    host.as_table_mut().unwrap().insert(
        "simulation_repositories".into(),
        toml::Value::Array(Vec::new()),
    );
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (_, canon_err) = signed_start(&f, &pin, 3);
    let canon_text = canon_err["error"].as_str().unwrap_or("");
    assert!(
        canon_text.contains("is not canonical; use")
            && canon_text.contains(&home.display().to_string()),
        "expected canonical path hint: {canon_text}"
    );
}

#[test]
fn parallel_unavailable_adapter_fails_fast_without_dispatching_blocking_sibling_and_resumes_cleanly()
 {
    // Platform-independent regression test mirroring `review_handoff()` in
    // `local_git_cases::frozen_issue_opens_one_pr_after_signed_approval`:
    // `parallel(max_concurrency: 2, fail_fast: false)` has one arm (`sol`) backed
    // by a configured provider that would block for 60s if dispatched, and a second
    // arm (`carbon`) whose provider is declared in `env.toml` but unconfigured in
    // `host.toml`. `af lang start` must fail immediately (exit 1, status=failed,
    // AdapterUnavailable) without dispatching `sol` or leaking unsettled effects,
    // and `af lang resume` must return the exact same exit-1 status.
    let workflow = r#"afl 1

workflow parallel_missing_adapter {
  limits {
    max_active_wall: 2h
    max_wall: 2h
    max_cost_usd: 1
  }

  agent sol {
    provider: env.personal
    read_only: true
    timeout: 60s
    retries: 0
    result_schema: "@std/agent@1/EvalVerdict"
  }

  agent carbon {
    provider: env.unconfigured_peer
    read_only: true
    timeout: 60s
    retries: 0
    result_schema: "@std/agent@1/EvalVerdict"
  }

  context review_ctx {
    include: ["diff"]
    max_tokens: 1024
    on_overflow: fail
  }

  step panel = parallel(max_concurrency: 2, fail_fast: false) {
    sol: agent.run(agent: sol, context: review_ctx)
    carbon: agent.run(agent: carbon, context: review_ctx)
  }

  outputs {
    ok: panel.sol.accepted
  }
}
"#;
    let blocking_codex = r#"#!/bin/sh
set -eu
case " $* " in
    *" login status "*)
        printf 'Logged in using ChatGPT\n'
        exit 0
        ;;
esac
printf 'dispatched\n' >> "$CODEX_HOME/sol-dispatched"
sleep 60
exit 1
"#;
    let env_toml = concat!(
        include_str!("../../../../../../fixtures/afl-approval/codex-subscription.env.toml"),
        "\n\n[providers.unconfigured_peer]\n",
        "backend = \"antigravity-main\"\n",
        "endpoint = \"https://antigravity.googleapis.com/v1\"\n",
        "model = \"gemini-4-carbon-high\"\n",
        "reasoning_effort = \"high\"\n",
        "max_attempt_cost_usd = 1.50\n",
        "budget_enforcement = \"hard\"\n",
        "credential_ref = \"keychain://af/antigravity-main\"\n",
    );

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
        .insert("parallel_missing_adapter".into(), scope);
    for key in ["root_signatures", "policy_admin_signatures"] {
        trust.as_table_mut().unwrap().remove(key);
    }
    f.sign_trust(&toml::to_string(&trust).unwrap());
    f.write("env.toml", env_toml);
    f.write("inputs.json", "{}");
    f.write("codex-blocking", blocking_codex);
    let binary = f.dir.path().join("codex-blocking").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("codex-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let pin = f.pin(workflow, false);
    let mut host: toml::Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = toml::Value::try_from(json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 52224},
        "codex_subscriptions": {"personal": {
            "pin_digest": pin, "repository":"local/example",
            "authority_instance_id":"fixture-subscription",
            "executable": binary, "executable_digest": digest(blocking_codex.as_bytes()),
            "codex_home": home.canonicalize().unwrap(), "credential_ref":"codex-profile:fixture",
            "model":"gpt-6.2-sol", "effort":"low",
            "max_attempts": 1, "max_attempt_ms":60000,
            "max_input_tokens":2048, "max_output_tokens":128,
            "max_stream_bytes":8192, "max_result_bytes":1024,
            "result_schema":{
                "type":"object", "additionalProperties":false,
                "required":["accepted","reason"],
                "properties":{"accepted":{"type":"boolean"},"reason":{"type":"string"}}
            }
        }}
    }))
    .unwrap();
    host.as_table_mut()
        .unwrap()
        .insert("execution".into(), execution);
    f.write("host.toml", &toml::to_string(&host).unwrap());

    let started = std::time::Instant::now();
    let (run, status) = signed_start(&f, &pin, 1);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "start must fail immediately via adapter preflight rather than blocking 60s on sol"
    );
    assert_eq!(status["workflow_id"], "parallel_missing_adapter");
    assert_eq!(status["status"], "failed");
    assert_eq!(
        status["reason"],
        "required AFL adapter unavailable for @std/agent@1.run@1"
    );
    assert_eq!(status["pending_decisions"], json!([]));
    assert!(
        !home.join("sol-dispatched").exists(),
        "blocking sibling sol must never be dispatched"
    );
    assert_eq!(f.json(&["status", &run], 0, None), status);
    let resume_started = std::time::Instant::now();
    assert_eq!(f.json(&["resume", &run], 1, None), status);
    assert!(resume_started.elapsed() < std::time::Duration::from_secs(10));
    assert!(!home.join("sol-dispatched").exists());
}
