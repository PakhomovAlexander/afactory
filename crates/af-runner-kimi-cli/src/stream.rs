use af_provider_api::{DecodedStreamEvent, HarnessStreamParser};
use af_runner::cli::{CliProtocol, Harness};
use serde_json::Value;

#[derive(Debug)]
pub struct KimiProtocol;

impl CliProtocol<Option<Harness>> for KimiProtocol {
    const HARNESS: Option<Harness> = None;
}

impl HarnessStreamParser for KimiProtocol {
    fn parse(&self, line: &[u8]) -> Option<DecodedStreamEvent> {
        let role = DecodedStreamEvent::decode(line, "role")?;
        match role.kind() {
            "meta" => DecodedStreamEvent::decode(line, "type").or(Some(role)),
            "assistant" | "tool" | "usage" => Some(role),
            _ => None,
        }
    }
}

/// Settlement view of one complete stdout capture. Native tool and resume frames are evidence
/// only. The resume hint never authorizes restoring a transcript.
#[derive(Debug, Default)]
pub struct Turn {
    pub version: Option<String>,
    pub reported_model: Option<String>,
    pub reply: Option<String>,
    pub resume_session: Option<String>,
    pub usage_frames: Vec<Value>,
    pub malformed: bool,
    pub auth_rejected: bool,
    pub tool_events: bool,
}

impl Turn {
    pub fn parse(stdout: &[u8]) -> Self {
        let mut turn = Self::default();
        for line in stdout.split(|byte| *byte == b'\n') {
            if line.trim_ascii().is_empty() {
                continue;
            }
            let Some(event) = KimiProtocol.parse(line) else {
                turn.malformed = true;
                continue;
            };
            let frame = event.frame();
            if let Some(usage) = frame.get("usage") {
                turn.usage_frames.push(usage.clone());
            } else if matches!(event.kind(), "usage" | "turn.usage") {
                let mut usage = frame
                    .as_object()
                    .expect("decoded event is an object")
                    .clone();
                usage.remove("role");
                if event.kind() == "turn.usage" {
                    usage.remove("type");
                }
                turn.usage_frames.push(Value::Object(usage));
            }
            match event.kind() {
                "system.version" => {
                    turn.version = text(frame, "version");
                    if let Some(model) = text(frame, "model") {
                        match &turn.reported_model {
                            Some(previous) if previous != &model => turn.malformed = true,
                            _ => turn.reported_model = Some(model),
                        }
                    }
                }
                "assistant" if frame.get("tool_calls").is_none_or(Value::is_null) => {
                    turn.reply = text(frame, "content");
                    turn.malformed |= turn.reply.is_none();
                }
                "assistant" | "tool" => {
                    turn.reply = None;
                    turn.tool_events = true;
                }
                "session.resume_hint" => turn.resume_session = text(frame, "session_id"),
                "turn.step.retrying" => {
                    turn.auth_rejected |= frame["error_message"].as_str().is_some_and(|message| {
                        let message = message.to_ascii_lowercase();
                        message.contains("authorization grant is invalid")
                            || message.contains("re-login required")
                    });
                }
                _ => {}
            }
        }
        turn
    }
}

fn text(frame: &Value, name: &str) -> Option<String> {
    frame[name]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_final_assistant_text_is_reply_and_native_usage_is_preserved() {
        let turn = Turn::parse(
            br#"
{"role":"meta","type":"system.version","version":"2.7.2"}
{"role":"assistant","content":"Planning"}
{"role":"assistant","content":"Reading","tool_calls":[{"type":"function"}]}
{"role":"tool","content":"tool output"}
{"role":"assistant","content":"final reply"}
{"role":"meta","type":"turn.usage","usage":{"input_tokens":7,"output_tokens":5}}
{"role":"meta","type":"session.resume_hint","session_id":"session","content":"resume me"}
"#,
        );
        assert_eq!(turn.reply.as_deref(), Some("final reply"));
        assert_eq!(turn.version.as_deref(), Some("2.7.2"));
        assert_eq!(turn.resume_session.as_deref(), Some("session"));
        assert_eq!(
            turn.usage_frames,
            [serde_json::json!({"input_tokens":7,"output_tokens":5})]
        );
        assert!(!turn.malformed);
    }

    #[test]
    fn stale_assistant_content_and_broken_frames_cannot_form_a_reply() {
        let turn = Turn::parse(
            br#"{"role":"assistant","content":"planning"}
{"role":"tool","content":"not a reply"}
{"role":
"#,
        );
        assert!(turn.reply.is_none());
        assert!(turn.malformed);
    }

    #[test]
    fn only_native_retry_events_identify_rejected_grants() {
        for (role, kind, message, rejected) in [
            (
                "meta",
                "turn.step.retrying",
                "The provided authorization grant is invalid",
                true,
            ),
            (
                "meta",
                "turn.step.retrying",
                "Stored token was rejected; re-login required.",
                true,
            ),
            ("meta", "turn.step.retrying", "Connection refused", false),
            ("meta", "unrelated", "re-login required", false),
            (
                "assistant",
                "turn.step.retrying",
                "re-login required",
                false,
            ),
        ] {
            let frame = serde_json::json!({"role": role, "type": kind, "error_message": message});
            let turn = Turn::parse(&serde_json::to_vec(&frame).unwrap());
            assert_eq!(turn.auth_rejected, rejected, "{role} {kind} {message}");
        }
    }
}
