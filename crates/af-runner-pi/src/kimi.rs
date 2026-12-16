//! The pinned Pi Kimi Coding Chat Completions wire contract for a tool-free turn.

use serde::Deserialize;
use serde_json::{Value, json};

pub const BACKEND: &str = "kimi-coding";
pub const MODEL: &str = "kimi-for-coding";
pub const MAX_OUTPUT_TOKENS: u32 = 32_768;

pub fn supports(model: &str, effort: &str) -> bool {
    model == MODEL && matches!(effort, "low" | "high" | "max")
}

pub fn request(effort: &str, max_tokens: u32, messages: Vec<Value>, schema: &Value) -> Value {
    let mut prompt = vec![json!({
        "role": "system",
        "content": format!("Return one JSON value matching this schema without Markdown: {schema}")
    })];
    // The signed AFL harness only supplies user messages.
    prompt.extend(messages);
    json!({
        "model": MODEL,
        "messages": prompt,
        "reasoning_effort": effort,
        "max_tokens": max_tokens,
        "stream": true,
        "stream_options": {"include_usage": true},
    })
}

#[derive(Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    total_tokens: Option<u64>,
    prompt_cache_hit_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptDetails>,
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CompletionDetails {
    reasoning_tokens: Option<u64>,
}

impl Usage {
    pub fn cached_input(&self) -> Option<u64> {
        self.prompt_cache_hit_tokens.or(self
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens))
    }

    pub fn tokens(&self) -> Option<u64> {
        let total = self.prompt_tokens.checked_add(self.completion_tokens)?;
        (total <= 9_007_199_254_740_991 && self.total_tokens.is_none_or(|count| count == total))
            .then_some(total)
    }

    fn valid(&self) -> bool {
        let details = self.prompt_tokens_details.as_ref();
        let cached = details.and_then(|details| details.cached_tokens);
        let written = details.and_then(|details| details.cache_write_tokens);
        self.tokens().is_some()
            && self
                .prompt_cache_hit_tokens
                .zip(cached)
                .is_none_or(|(a, b)| a == b)
            && self
                .cached_input()
                .unwrap_or(0)
                .checked_add(written.unwrap_or(0))
                .is_some_and(|cache| cache <= self.prompt_tokens)
            && self
                .completion_tokens_details
                .as_ref()
                .and_then(|details| details.reasoning_tokens)
                .is_none_or(|tokens| tokens <= self.completion_tokens)
    }
}

/// Confirm one ordinary Pi/Kimi stream. A text delta, EOF or even a stop without
/// the final observed usage and SSE terminator cannot settle a turn.
pub fn completed(bytes: &[u8]) -> Option<(Value, Usage)> {
    let (result, usage) = completed_with_usage(bytes)?;
    Some((result?, usage))
}

/// Preserve usage from a confirmed terminal stream whose reply is invalid JSON.
pub fn completed_with_usage(bytes: &[u8]) -> Option<(Option<Value>, Usage)> {
    let mut data = String::new();
    let mut text = String::new();
    let mut stopped = false;
    let mut accepted = true;
    let mut done = false;
    let mut usage = None;
    let mut turn_id = None;
    for line in std::str::from_utf8(bytes).ok()?.lines() {
        if let Some(payload) = line.strip_prefix("data:") {
            data.push_str(payload.strip_prefix(' ').unwrap_or(payload));
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            if done {
                return None;
            }
            if data.trim_end() == "[DONE]" {
                done = true;
                data.clear();
                continue;
            }
            let event: Value = serde_json::from_str(&data).ok()?;
            data.clear();
            if event["object"] != "chat.completion.chunk"
                || event["model"] != MODEL
                || !event["error"].is_null()
                || usage.is_some()
            {
                return None;
            }
            let id = event["id"].as_str().filter(|id| !id.is_empty())?;
            if turn_id.get_or_insert_with(|| id.to_owned()) != id {
                return None;
            }
            match event["choices"].as_array()?.as_slice() {
                [] => {}
                [choice] if !stopped => {
                    let delta = choice["delta"].as_object()?;
                    if choice["index"].as_u64() != Some(0)
                        || delta
                            .get("role")
                            .is_some_and(|role| !role.is_null() && role != "assistant")
                    {
                        return None;
                    }
                    accepted &= ["tool_calls", "function_call", "refusal"]
                        .into_iter()
                        .all(|key| choice["delta"][key].is_null());
                    let content = &choice["delta"]["content"];
                    if !content.is_null() {
                        if let Some(content) = content.as_str() {
                            text.push_str(content);
                        } else {
                            accepted = false;
                        }
                    }
                    match &choice["finish_reason"] {
                        Value::Null => {}
                        Value::String(reason) => {
                            stopped = true;
                            accepted &= reason == "stop";
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            }
            if !event["usage"].is_null() {
                if !stopped {
                    return None;
                }
                usage = Some(serde_json::from_value::<Usage>(event["usage"].clone()).ok()?);
            }
        }
    }
    let usage = usage?;
    if !done || !data.is_empty() || !usage.valid() {
        return None;
    }
    Some((
        accepted.then(|| serde_json::from_str(&text).ok()).flatten(),
        usage,
    ))
}
