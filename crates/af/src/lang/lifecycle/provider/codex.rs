//! One-turn Codex Responses protocol for the signed, tool-free AFL harness.

use std::io::{Read, Write};

use af_connector::{
    Error, InferenceTransportError,
    protocol::{
        AgentMessage, HostMessage, InferenceCall, InferenceMessage, InferenceRequest,
        InferenceResponse, InferenceResult, InferenceRole, InferenceUsage, Protocol, read_frame,
        write_frame,
    },
};
use afl_engine::reducer::execution::Allowance;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::AGENT;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Route {
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) pricing: Pricing,
}

/// Host-admitted standard-tier microdollars per million tokens.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pricing {
    pub(super) input: u64,
    pub(super) cached_input: u64,
    pub(super) output: u64,
}

impl Pricing {
    pub(super) fn valid(&self) -> bool {
        self.input > 0 && self.output > 0 && self.cached_input <= self.input
    }

    pub(super) fn maximum(&self, input: u64, output: u64) -> Option<u64> {
        self.charge(input, 0, output)
    }

    fn charge(&self, input: u64, cached_input: u64, output: u64) -> Option<u64> {
        let tokens = [
            (input.checked_sub(cached_input)?, self.input),
            (cached_input, self.cached_input),
            (output, self.output),
        ];
        let total = tokens.into_iter().try_fold(0u128, |sum, (count, rate)| {
            sum.checked_add(u128::from(count) * u128::from(rate))
        })?;
        u64::try_from(total.div_ceil(1_000_000)).ok()
    }
}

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
    pub(super) fn allowance(&self, prices: &Pricing) -> Option<Allowance> {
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

/// Forward only the confirmed result. The broker carries usage separately from the
/// SSE bytes it screens for credentials, where `input_tokens` looks like a secret assignment.
pub(super) fn broker_response(value: &Value, usage: &Usage) -> InferenceResponse {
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
    InferenceResponse {
        bytes: format!("event: response.completed\ndata: {terminal}\n\n").into_bytes(),
        usage: InferenceUsage::Observed {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        },
    }
}

/// Only a single completed Responses SSE event can confirm a turn. Deltas, refusals,
/// and tool output cannot become a workflow result.
pub(super) fn completed(bytes: &[u8]) -> Result<Value, InferenceTransportError> {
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
                Some("response.completed") if response.is_none() => {
                    response = event.get("response").cloned();
                    if response.as_ref().and_then(|value| value["status"].as_str())
                        != Some("completed")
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

pub(crate) fn harness(input: &mut dyn Read, output: &mut dyn Write) -> Result<(), Error> {
    let HostMessage::Hello(hello) = read_frame(input)? else {
        return Err(Error::ProtocolMismatch);
    };
    write_frame(output, &AgentMessage::Hello(hello.accept(&protocol()?)?))?;
    let HostMessage::Call(call) = read_frame(input)? else {
        return Err(Error::Frame);
    };
    let [permit] = call.permits.as_slice() else {
        return Err(Error::PermitDenied);
    };
    if call.operation != AGENT || !call.mounts.is_empty() {
        return Err(Error::InvalidDeclaration);
    }
    let string = |key: &str| {
        call.arguments[key]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error::InvalidDeclaration)
    };
    let messages = messages(&call.arguments)?;
    let request = InferenceRequest {
        model: string("model")?,
        effort: string("effort")?,
        messages,
        max_output_tokens: call.arguments["max_output_tokens"]
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .ok_or(Error::InvalidDeclaration)?,
    };
    write_frame(
        output,
        &AgentMessage::Inference(InferenceCall {
            permit: permit.clone(),
            request,
        }),
    )?;
    let HostMessage::InferenceResult(InferenceResult::Ok { response }) = read_frame(input)? else {
        return Err(Error::AgentFailed);
    };
    let value = completed(&response.bytes)
        .ok()
        .as_ref()
        .and_then(result)
        .ok_or(Error::InvalidResult)?;
    write_frame(output, &AgentMessage::Result(value))
}

pub(super) fn messages(arguments: &Value) -> Result<Vec<InferenceMessage>, Error> {
    arguments["context"]["include"]
        .as_array()
        .filter(|values| !values.is_empty())
        .ok_or(Error::InvalidDeclaration)?
        .iter()
        .map(|value| {
            Ok(InferenceMessage {
                role: InferenceRole::User,
                content: value.as_str().ok_or(Error::InvalidDeclaration)?.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_telemetry::redact::{carries_auth_material, looks_like_credential};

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
