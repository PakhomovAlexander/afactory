//! Run genuine CLI adapter settlement with no observer and with a queue too small for a frame.

use super::{PROVIDERS, fixture_fs};
use af_contracts::{Arg, Command};
use af_runner::provider::TransportSpec;
use af_runner::task::{WorkerAccess, WorkerModelAdapter};
use af_store::Cas;
use af_telemetry::level::Level;
use af_telemetry::record::{Record, SealExit};
use af_telemetry::segment::writer::{Writer, WriterOptions};
use af_telemetry::subscriber::{TelemetrySubscriber, Typed};
use serde_json::{Value, json};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

#[test]
fn cli_settlement_and_model_refusal_survive_dropped_telemetry() {
    for provider in PROVIDERS {
        let TransportSpec::Cli(cli) = &provider.transport else {
            continue;
        };
        // Codex exec's native stream omits the resolved model. Exercise its observable native
        // refusal, while Claude and Antigravity report the substitute and a nominal success.
        for rejected in [false, true] {
            let root = fixture_fs::tempdir().unwrap();
            let dir = root.path();
            let cas = Cas::open(dir.join("cas")).unwrap();
            let auth = dir.join("auth");
            let work = dir.join("work");
            fixture_fs::create_dir(&auth).unwrap();
            fixture_fs::create_dir(&work).unwrap();
            let (model, frames, exit, reported_charge) = frames(provider.id, rejected);
            let transcript = auth.join("conversations/conformance.pb");
            let program = dir.join(cli.invocation.program);
            let stream = frames
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            fixture_fs::write(
                &program,
                format!(
                    r#"#!/bin/sh
/bin/cat >/dev/null
previous=""
for arg in "$@"; do
    if [ "$previous" = "-o" ]; then printf 'OK' > "$arg"; fi
    previous="$arg"
done
/bin/cat <<'AF_NATIVE_STREAM'
{stream}
AF_NATIVE_STREAM
exit {exit}
"#
                ),
            )
            .unwrap();
            fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();

            let flags = if provider.id == "codex" {
                ["--model", model, "-c", "model_reasoning_effort=\"high\""]
            } else {
                ["--model", model, "--effort", "high"]
            };
            let command = Command::new(program.to_str().unwrap(), flags.map(Arg::literal).into());
            let adapter: Box<dyn WorkerModelAdapter> = match provider.id {
                "claude" => {
                    Box::new(af_runner_claude::task::ClaudeTaskAdapter::new(&command).unwrap())
                }
                "codex" => {
                    Box::new(af_runner_codex::task::CodexTaskAdapter::new(&command).unwrap())
                }
                "antigravity" => Box::new(
                    af_runner_antigravity::task::AntigravityTaskAdapter::new(&command)
                        .unwrap()
                        .with_auth(auth, None, None),
                ),
                "kimi" => {
                    super::write_kimi_profile(&auth);
                    let selector = super::kimi_selector(&auth, model);
                    Box::new(af_runner_kimi_cli::KimiWorker::new(
                        program.to_str().unwrap().into(),
                        auth,
                        selector,
                    ))
                }
                kind => panic!("missing CLI settlement fixture for {kind}"),
            };
            let invoke = || {
                if provider.id == "antigravity" {
                    fixture_fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                    fixture_fs::write(&transcript, "owned by the fixture Attempt").unwrap();
                }
                let result = adapter.invoke(
                    &cas,
                    &work,
                    af_runner::task::provider::PROBE_INPUT.to_vec(),
                    Duration::from_secs(60),
                    WorkerAccess::ReadOnly,
                    None,
                    &[],
                );
                assert!(
                    !transcript.exists(),
                    "Attempt transcript survived settlement"
                );
                result
            };
            let off = invoke();
            // Kimi supplies no Telemetry stream projection. The other CLI fixtures must
            // actually drop frames for this comparison to cover the bounded observer.
            let dropped = with_tiny_observer(dir, provider.id != "kimi", invoke);
            assert_eq!(
                off.message.is_err(),
                rejected,
                "{}: {:?}",
                provider.id,
                off.message
            );
            assert_eq!(
                off.usage
                    .as_ref()
                    .map(|usage| usage.chargeable_tokens.get()),
                reported_charge,
                "{}: {:?}",
                provider.id,
                off.usage
            );
            if rejected && provider.id == "claude" {
                let diagnostic = off.message.as_ref().unwrap_err();
                assert!(diagnostic.contains("model_switched"), "{diagnostic}");
                assert!(
                    dropped
                        .message
                        .as_ref()
                        .unwrap_err()
                        .contains("model_switched")
                );
            } else if rejected {
                assert_eq!(
                    off.native_failure,
                    Some(af_runner::native_failure::NativeFailureKind::ModelUnavailable)
                );
            } else {
                assert_eq!(off.message, dropped.message);
            }
            assert_eq!(off.message.is_ok(), dropped.message.is_ok());
            assert_eq!(off.usage, dropped.usage);
            assert_eq!(off.usage_observation, dropped.usage_observation);
            assert_eq!(off.native_failure, dropped.native_failure);
            assert_eq!(off.raw_artifact_ids, dropped.raw_artifact_ids);
        }
    }
}

fn frames(kind: &str, rejected: bool) -> (&'static str, Vec<Value>, i32, Option<u128>) {
    match kind {
        "claude" => {
            let model = "claude-sonnet-4-6";
            let answered = if rejected { "claude-opus-4-6" } else { model };
            (
                model,
                vec![
                    json!({"type":"system","subtype":"init","session_id":"conformance","model":model}),
                    json!({"type":"result","subtype":"success","is_error":false,"result":"OK",
                    "usage":{"input_tokens":3,"output_tokens":2},
                    "modelUsage":{(answered):{"inputTokens":3,"outputTokens":2}}}),
                ],
                0,
                Some(5),
            )
        }
        "codex" => {
            let finish = if rejected {
                json!({"type":"turn.failed","error":{"message":"model is unavailable"}})
            } else {
                json!({"type":"turn.completed","usage":{"input_tokens":3,"cached_input_tokens":0,
                    "output_tokens":2,"reasoning_output_tokens":0}})
            };
            (
                "gpt-6.2-sol",
                vec![
                    json!({"type":"thread.started","thread_id":"conformance"}),
                    finish,
                ],
                i32::from(rejected),
                (!rejected).then_some(5),
            )
        }
        "antigravity" => {
            let model = "gemini-4-neon-high";
            let answered = if rejected {
                "gemini-3.8-flash-low"
            } else {
                model
            };
            (
                model,
                vec![
                    json!({"event":"init","conversation_id":"conformance","init":{"model":answered}}),
                    json!({"event":"result","result":{"conversation_id":"conformance",
                    "status":"SUCCESS","response":"OK","usage":{"input_tokens":3,
                    "output_tokens":2,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":5}}}),
                ],
                0,
                Some(5),
            )
        }
        "kimi" => {
            let model = super::KIMI_MODEL;
            let answered = if rejected { "different-model" } else { model };
            (
                model,
                vec![
                    json!({"role":"meta","type":"system.version","version":"2.7.2","model":answered}),
                    json!({"role":"assistant","content":"OK"}),
                    json!({"role":"usage","input_tokens":3,"output_tokens":2}),
                ],
                0,
                None,
            )
        }
        _ => panic!("missing frames for {kind}"),
    }
}

fn with_tiny_observer<T>(dir: &Path, expect_drops: bool, invoke: impl FnOnce() -> T) -> T {
    let mut options = WriterOptions::new(dir.join("telemetry"), Level::Spans);
    options.observer_queue_bytes = 1;
    let writer = Writer::new(options).unwrap();
    let dispatch = tracing::Dispatch::new(TelemetrySubscriber::new(writer.clone()));
    let outcome = tracing::dispatcher::with_default(&dispatch, || {
        let store = Typed::identity("7".repeat(64)).unwrap();
        let run = Typed::identity(format!("task:sha256:{}", "3".repeat(64))).unwrap();
        let command = tracing::info_span!("af.command", process.command = "af");
        let _command = command.enter();
        let run = tracing::info_span!(
            "af.run",
            af.store_id = store.field(),
            af.run_id = run.field(),
            af.run.kind = Typed::enumerated("task").field()
        );
        let _run = run.enter();
        invoke()
    });
    writer.flush();
    let recorded = fs::read_to_string(writer.path().unwrap()).unwrap();
    writer.finish(SealExit::Ok).unwrap();
    let dropped = recorded.lines().any(|line| {
        matches!(Record::parse_line(line.as_bytes()).unwrap(), Record::SpanEnd(end)
        if end.attributes.get("dropped_chunks").and_then(Value::as_u64).is_some_and(|drops| drops > 0))
    });
    assert_eq!(
        dropped, expect_drops,
        "unexpected observer frame drop state"
    );
    outcome
}
