//! One-turn Codex Responses protocol for the signed, tool-free AFL harness.

use af_connector::{
    Error, InferenceTransportError,
    protocol::{InferenceRequest, InferenceResponse, InferenceUsage, Protocol},
};
use afl_engine::{reducer::execution::Allowance, storage::ProviderStatus};
use serde::Deserialize;

use super::Pricing;
use serde_json::{Value, json};

pub(in crate::lang::lifecycle) fn protocol() -> Result<Protocol, Error> {
    Protocol::rc1(
        super::digest(b"afl-codex-responses/1:hello,call,inference,result"),
        super::digest(b"afl-codex-responses/1:no-wit"),
    )
}

pub(super) fn body(request: &InferenceRequest, schema: &Value) -> Value {
    json!({
        "model": request.model,
        "reasoning": {"effort": request.effort},
        "max_output_tokens": request.max_output_tokens,
        "input": request.messages,
        "tools": [],
        "tool_choice": "none",
        "parallel_tool_calls": false,
        "store": false,
        "stream": true,
        "service_tier": "default",
        "text": {"format": {"type": "json_schema", "name": "afl_result", "strict": true, "schema": schema}},
    })
}

#[derive(Deserialize)]
pub(super) struct Usage {
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    total_tokens: u64,
    input_tokens_details: InputDetails,
}

#[derive(Deserialize)]
struct InputDetails {
    cached_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
}

impl Usage {
    fn allowance(&self, prices: &Pricing) -> Option<Allowance> {
        if self.input_tokens.checked_add(self.output_tokens)? != self.total_tokens
            || self.input_tokens_details.cache_write_tokens != 0
        {
            return None;
        }
        Some(Allowance {
            cost_microusd: prices.charge(
                self.input_tokens,
                self.input_tokens_details.cached_tokens,
                self.output_tokens,
            )?,
            tokens: self.total_tokens,
        })
    }
}

pub(super) struct Observation {
    pub(super) response: Value,
    pub(super) status: ProviderStatus,
    pub(super) meter: Option<(Usage, Allowance)>,
}

/// A valid terminal event is conclusive even if its meter is absent or unusable.
/// Only price usage for the exact route approved before dispatch.
pub(super) fn observe(
    bytes: &[u8],
    model: &str,
    pricing: &Pricing,
) -> Result<Observation, InferenceTransportError> {
    let response = terminal(bytes)?;
    let status = match response["status"].as_str() {
        Some("completed") => ProviderStatus::Completed,
        Some("failed") => ProviderStatus::Failed,
        Some("incomplete") => ProviderStatus::Incomplete,
        _ => return Err(InferenceTransportError),
    };
    let meter = if response["service_tier"] == "default" && response["model"] == model {
        serde_json::from_value::<Usage>(response["usage"].clone())
            .ok()
            .and_then(|usage| usage.allowance(pricing).map(|charge| (usage, charge)))
    } else {
        None
    };
    Ok(Observation {
        response,
        status,
        meter,
    })
}

/// Forward only the confirmed result. The broker carries usage separately from the
/// SSE bytes it screens for credentials, where `input_tokens` looks like a secret assignment.
pub(super) fn broker_response(value: &Value, usage: &Usage) -> InferenceResponse {
    InferenceResponse {
        bytes: completion_bytes(value),
        usage: InferenceUsage::Observed {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        },
    }
}

/// The response limit applies to the re-encoded event, including the JSON
/// escaping of the result inside output_text. Usage travels separately.
pub(in crate::lang::lifecycle) fn completion_bytes(value: &Value) -> Vec<u8> {
    let terminal = json!({
        "type": "response.completed",
        "response": {
            "status": "completed",
            "output": [{
                "type": "message", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": value.to_string()}]
            }]
        }
    });
    format!("event: response.completed\ndata: {terminal}\n\n").into_bytes()
}

/// Only a single completed Responses SSE event can confirm a turn. Deltas, refusals,
/// and tool output cannot become a workflow result.
pub(super) fn completed(bytes: &[u8]) -> Result<Value, InferenceTransportError> {
    let response = terminal(bytes)?;
    (response["status"] == "completed")
        .then_some(response)
        .ok_or(InferenceTransportError)
}

/// Return a single authenticated-stream terminal response for usage extraction.
fn terminal(bytes: &[u8]) -> Result<Value, InferenceTransportError> {
    let stream = std::str::from_utf8(bytes).map_err(|_| InferenceTransportError)?;
    let mut data = String::new();
    let mut response = None;
    for line in stream.lines() {
        if let Some(payload) = line.strip_prefix("data:") {
            data.push_str(payload.strip_prefix(' ').unwrap_or(payload));
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            let event: Value = serde_json::from_str(&data).map_err(|_| InferenceTransportError)?;
            data.clear();
            match event["type"].as_str() {
                Some(kind @ ("response.completed" | "response.failed" | "response.incomplete"))
                    if response.is_none() =>
                {
                    response = event.get("response").cloned();
                    if response.as_ref().and_then(|value| value["status"].as_str())
                        != kind.strip_prefix("response.")
                    {
                        return Err(InferenceTransportError);
                    }
                }
                Some(
                    "response.completed" | "response.failed" | "response.incomplete" | "error",
                )
                | None => return Err(InferenceTransportError),
                _ => {}
            }
        }
    }
    if !data.is_empty() {
        return Err(InferenceTransportError);
    }
    response.ok_or(InferenceTransportError)
}

pub(super) fn result(response: &Value) -> Option<Value> {
    let mut text = None;
    for item in response["output"].as_array()? {
        if item["type"] == "reasoning" {
            continue;
        }
        if item["type"] != "message" || item["role"] != "assistant" || item["status"] != "completed"
        {
            return None;
        }
        for content in item["content"].as_array()? {
            if text.is_some() || content["type"] != "output_text" {
                return None;
            }
            text = content["text"].as_str();
        }
    }
    serde_json::from_str(text?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_telemetry::redact::{carries_auth_material, looks_like_credential};

    #[test]
    fn authenticated_status_and_meter_are_independent() {
        let pricing = Pricing {
            input: 1_000_000,
            cached_input: 0,
            output: 2_000_000,
        };
        let parse = |status: &str, usage: Option<Value>| {
            let mut response = json!({"status":status,"service_tier":"default","model":"fixture"});
            if let Some(meter) = usage {
                response["usage"] = meter;
            }
            let event = json!({"type":format!("response.{status}"),"response":response});
            let observed =
                observe(format!("data: {event}\n\n").as_bytes(), "fixture", &pricing).unwrap();
            (observed.status, observed.meter.map(|(_, charge)| charge))
        };
        assert!(observe(b"", "fixture", &pricing).is_err());
        assert_eq!(parse("completed", None), (ProviderStatus::Completed, None));
        assert_eq!(
            parse("completed", Some(json!({}))),
            (ProviderStatus::Completed, None)
        );
        let usage = |tokens| {
            json!({"input_tokens":tokens,"output_tokens":0,"total_tokens":tokens,
            "input_tokens_details":{"cached_tokens":0}})
        };
        assert_eq!(
            parse("failed", Some(usage(17))),
            (
                ProviderStatus::Failed,
                Some(Allowance {
                    cost_microusd: 17,
                    tokens: 17
                })
            )
        );
        assert_eq!(
            parse("completed", Some(usage(0))),
            (
                ProviderStatus::Completed,
                Some(Allowance {
                    cost_microusd: 0,
                    tokens: 0
                })
            )
        );
    }

    #[test]
    fn incomplete_response_preserves_usage_without_confirming_output() {
        let stream = b"data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"usage\":{\"input_tokens\":36,\"output_tokens\":16,\"total_tokens\":52,\"input_tokens_details\":{\"cached_tokens\":4}}}}\n\n";
        assert!(completed(stream).is_err());
        let usage: Usage =
            serde_json::from_value(terminal(stream).unwrap()["usage"].clone()).unwrap();
        assert_eq!(usage.total_tokens, 52);
    }

    #[test]
    fn broker_response_separates_usage_from_screened_result() {
        let usage = json!({
            "input_tokens": 36, "output_tokens": 16, "total_tokens": 52,
            "input_tokens_details": {"cached_tokens": 4}
        });
        assert!(looks_like_credential(&usage.to_string()));
        let usage = serde_json::from_value(usage).unwrap();
        let value = json!({"blockers": 7, "summary": "Codex fixture"});
        let response = broker_response(&value, &usage);
        let text = std::str::from_utf8(&response.bytes).unwrap();
        assert!(!carries_auth_material(&response.bytes));
        assert!(!text.lines().any(looks_like_credential));
        assert_eq!(result(&completed(&response.bytes).unwrap()), Some(value));
        assert_eq!(
            response.usage,
            InferenceUsage::Observed {
                input_tokens: 36,
                output_tokens: 16,
            }
        );

        let value = json!({"blockers": 7, "summary": "API_KEY=fixture-secret"});
        let response = broker_response(&value, &usage);
        let text = std::str::from_utf8(&response.bytes).unwrap();
        assert!(text.lines().any(looks_like_credential));
    }
}
