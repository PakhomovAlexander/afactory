//! Host-registered inference harnesses using the signed connector broker.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use af_connector::protocol::InvocationMode;
use af_connector::{
    Connector, Error, HttpsInference, InferenceBinding, InferenceChallenge, InferenceContext,
    InferenceEndpoint, InferenceTransport, InferenceTransportError, Invocation, ReleasePoint,
    protocol::{
        AgentMessage, EffectClass, HostMessage, InferenceCall, InferenceMessage, InferenceRequest,
        InferenceResponse, InferenceResult, InferenceRole, InferenceUsage, read_frame, write_frame,
    },
    schema_digest,
};
use af_runner_pi::kimi;
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    pool::{RemoteDispatchRequest, WorkerCallError, WorkerCallHandler, WorkerOutcome},
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::{EffectRequest, FrameKey, MemoryScopeKey, ProviderStatus},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    LoadedPin, Result, digest, execution::ConnectorConfiguration, local_git::LocalGit, refused,
};
use crate::lang::config::{BudgetEnforcement, Provider};
use crate::lang::managed::Access;

pub(super) mod antigravity;
pub(super) mod claude_subscription;
mod codex;
pub(super) mod codex_subscription;
mod context;
mod filesystem;
mod implementer;
pub(super) mod kimi_cli;
mod pi;
pub(super) mod readonly_workspace;
#[cfg(all(test, target_os = "linux"))]
pub(super) use codex::{completion_bytes as codex_completion_bytes, protocol as codex_protocol};
#[cfg(all(test, target_os = "linux"))]
pub(super) use pi::protocol as pi_protocol;

pub(super) const AGENT: &str = "@std/agent@1.run@1";

fn require_mediated_tools(call: &Call<'_>) -> reducer::Result<()> {
    if call.arguments["context"].get("filesystem").is_some() {
        return Err(Error::AgentDiagnostic(
            "[tools.contract_required] filesystem mounts alone cannot authorize native provider tools; use explicit mediated workspace operations".into(),
        ).into());
    }
    Ok(())
}

#[derive(Clone)]
pub(in crate::lang::lifecycle) struct LiveGrantBinding {
    pub(in crate::lang::lifecycle) grant_id: String,
    pub(in crate::lang::lifecycle) run_id: String,
    pub(in crate::lang::lifecycle) repository: String,
    pub(in crate::lang::lifecycle) provider_backend: String,
    pub(in crate::lang::lifecycle) strict_token_ceiling: bool,
}

impl LiveGrantBinding {
    pub(in crate::lang::lifecycle) fn verify_active(&self, call: &Call<'_>) -> reducer::Result<()> {
        let required_mode = readonly_workspace::required_grant_mode(
            call.read_only,
            call.workspace_access,
            call.tools,
        );
        crate::auth::verify_bound_grant_active(
            &self.grant_id,
            &self.run_id,
            std::slice::from_ref(&self.provider_backend),
            Some(&self.repository),
            required_mode,
        )
        .map_err(reducer::Error::Reference)
    }
}

/// Deterministically derive a closed JSON Schema from a compiled AFL IR `result_type` value.
///
/// Maps `Type::Schema` and `Type::Record` to closed JSON objects (`additionalProperties: false`,
/// all fields required), `Type::Optional` to nullable `anyOf: [T, null]`, and scalar/domain
/// types to their JSON wire representations.
pub(super) fn json_schema_from_ir_type(ty: &Value) -> std::result::Result<Value, String> {
    let kind = ty
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "compiled IR result_type is missing `kind`".to_string())?;
    let spec = &ty["value"];
    match kind {
        "scalar" => {
            let name = spec
                .as_str()
                .ok_or_else(|| "compiled IR scalar type has non-string name".to_string())?;
            match name {
                "Bool" => Ok(serde_json::json!({"type": "boolean"})),
                "Int" | "Duration" | "Timestamp" => Ok(serde_json::json!({"type": "integer"})),
                "Text"
                | "Uri"
                | "Identifier"
                | "Principal"
                | "Digest"
                | "ArtifactRef"
                | "@af/git@1.RepoSlug"
                | "@af/git@1.Sha"
                | "@af/git@1.Branch"
                | "@std/types@1.Url"
                | "@std/types@1.Slug"
                | "@std/types@1.DateIso"
                | "@std/types@1.Email" => Ok(serde_json::json!({"type": "string"})),
                other => Err(format!(
                    "AFL IR scalar `{other}` is not representable in provider JSON Schema"
                )),
            }
        }
        "list" => {
            let item = json_schema_from_ir_type(spec)?;
            Ok(serde_json::json!({
                "type": "array",
                "items": item,
            }))
        }
        "optional" => {
            let inner = json_schema_from_ir_type(spec)?;
            Ok(serde_json::json!({
                "anyOf": [inner, {"type": "null"}]
            }))
        }
        "tuple" => {
            let items = spec
                .as_array()
                .ok_or_else(|| "compiled IR tuple type has non-array value".to_string())?;
            let prefix_items: Vec<Value> = items
                .iter()
                .map(json_schema_from_ir_type)
                .collect::<std::result::Result<_, _>>()?;
            Ok(serde_json::json!({
                "type": "array",
                "prefixItems": prefix_items,
                "minItems": prefix_items.len(),
                "maxItems": prefix_items.len(),
            }))
        }
        "record" | "schema" => {
            let fields_val = if kind == "schema" { &spec[1] } else { spec };
            let fields = fields_val
                .as_object()
                .ok_or_else(|| "compiled IR record/schema has non-object fields".to_string())?;
            let mut properties = serde_json::Map::new();
            let mut required = Vec::with_capacity(fields.len());
            for (field_name, field_ty) in fields {
                properties.insert(field_name.clone(), json_schema_from_ir_type(field_ty)?);
                required.push(Value::String(field_name.clone()));
            }
            Ok(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": required,
                "properties": properties,
            }))
        }
        other => Err(format!(
            "AFL IR type kind `{other}` is not representable in provider JSON Schema"
        )),
    }
}

/// A lower bound for the encoded result, including every mandatory AFL
/// field. Domain strings may require more bytes, as may the configured
/// JSON Schema. These placeholders are only for sizing and never returned.
fn minimum_result_shape(ty: &Value, bare_nullable: bool) -> Value {
    let spec = &ty["value"];
    match ty["kind"].as_str() {
        Some("schema" | "record") => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            Value::Object(
                fields
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, field)| (key.clone(), minimum_result_shape(field, bare_nullable)))
                    .collect(),
            )
        }
        Some("tuple") => Value::Array(
            spec.as_array()
                .into_iter()
                .flatten()
                .map(|item| minimum_result_shape(item, bare_nullable))
                .collect(),
        ),
        Some("list") => Value::Array(Vec::new()),
        Some("optional") => {
            // A bare value (e.g. 0) can be shorter than null on the wire.
            // A normalized {"some":...} cannot. Prefer null on ties so
            // escaping the embedded JSON never overstates the lower bound.
            if bare_nullable {
                let inner = minimum_result_shape(spec, true);
                if inner.to_string().len() < 4 {
                    return inner;
                }
            }
            Value::Null
        }
        Some("scalar") => match spec.as_str() {
            Some("Bool") => Value::Bool(true),
            Some("Int" | "Duration" | "Timestamp") => Value::from(0),
            _ => Value::String(String::new()),
        },
        _ => Value::from(0),
    }
}

/// Wire representation used by a provider schema for `Optional<T>` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OptionalWireFormat {
    /// Derived schema (`json_schema_from_ir_type`) or Kimi read-only schema:
    /// `Optional<T>` is always encoded on the wire as `null` or bare `T` (never pre-wrapped
    /// in `{"some": T}`). A record/schema whose sole field is named `some` is decoded as the
    /// bare inner record and wrapped once into `{"some": {"some": ...}}`.
    BareNullable,
    /// Host-configured explicit `result_schema`: may emit either AFL-wrapped `{"some": T}`
    /// or bare nullable `T`. Distinguishes bare single-`some`-field records from already-wrapped
    /// AFL optionals by nesting depth.
    Configured,
}

fn single_some_record_depth(ty: &Value) -> usize {
    let Some(kind) = ty.get("kind").and_then(Value::as_str) else {
        return 0;
    };
    let spec = &ty["value"];
    match kind {
        "record" | "schema" => {
            let fields_val = if kind == "schema" { &spec[1] } else { spec };
            let Some(fields) = fields_val.as_object() else {
                return 0;
            };
            if fields.len() == 1
                && let Some(field_ty) = fields.get("some")
            {
                1 + single_some_record_depth(field_ty)
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn single_some_object_depth(mut value: &Value) -> usize {
    let mut depth = 0;
    while let Some(obj) = value.as_object() {
        if obj.len() == 1
            && let Some(inner) = obj.get("some")
        {
            depth += 1;
            value = inner;
        } else {
            break;
        }
    }
    depth
}

/// Normalize provider JSON outputs into `afl-engine` bindable representation for `Optional<T>`,
/// while enforcing exact AFL tuple arity so extra elements are never silently discarded.
///
/// Providers naturally return `null` or bare `T` for nullable JSON Schema fields, whereas
/// `afl-engine` represents `Optional<T>` as `null` or `{"some": T}`.
pub(super) fn normalize_optional_fields(
    ty: &Value,
    value: Value,
    wire_format: OptionalWireFormat,
) -> std::result::Result<Value, String> {
    let Some(kind) = ty.get("kind").and_then(Value::as_str) else {
        return Ok(value);
    };
    let spec = &ty["value"];
    match kind {
        "optional" => {
            if value.is_null() {
                Ok(Value::Null)
            } else if wire_format == OptionalWireFormat::Configured
                && let Some(obj) = value.as_object()
                && obj.len() == 1
                && obj.contains_key("some")
                && single_some_object_depth(&value) > single_some_record_depth(spec)
            {
                let inner = obj.get("some").cloned().unwrap_or(Value::Null);
                Ok(serde_json::json!({
                    "some": normalize_optional_fields(spec, inner, wire_format)?
                }))
            } else {
                Ok(serde_json::json!({
                    "some": normalize_optional_fields(spec, value, wire_format)?
                }))
            }
        }
        "list" => match value {
            Value::Array(items) => {
                let normalized = items
                    .into_iter()
                    .map(|item| normalize_optional_fields(spec, item, wire_format))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(Value::Array(normalized))
            }
            other => Ok(other),
        },
        "tuple" => match (spec.as_array(), value) {
            (Some(types), Value::Array(items)) => {
                if items.len() != types.len() {
                    return Err(format!(
                        "tuple arity mismatch: expected {} element(s), got {}",
                        types.len(),
                        items.len()
                    ));
                }
                let normalized = types
                    .iter()
                    .zip(items)
                    .map(|(item_ty, item)| normalize_optional_fields(item_ty, item, wire_format))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(Value::Array(normalized))
            }
            (Some(_), _) => Err("tuple value must be a JSON array".to_string()),
            (None, other) => Ok(other),
        },
        "record" | "schema" => {
            let fields_val = if kind == "schema" { &spec[1] } else { spec };
            let Some(fields) = fields_val.as_object() else {
                return Ok(value);
            };
            match value {
                Value::Object(mut obj) => {
                    for (field_name, field_ty) in fields {
                        if let Some(field_val) = obj.remove(field_name) {
                            obj.insert(
                                field_name.clone(),
                                normalize_optional_fields(field_ty, field_val, wire_format)?,
                            );
                        }
                    }
                    Ok(Value::Object(obj))
                }
                other => Ok(other),
            }
        }
        _ => Ok(value),
    }
}

pub(super) fn alias(arg: &Value) -> Option<&str> {
    arg["expression"]["ref"].as_str()?.strip_prefix("env.")
}

/// Strip ANSI CSI, OSC, DCS/SOS/PM/APC, C1, and other terminal escape sequences while
/// preserving `\n` so multi-line captures can still be screened line-by-line.
pub(super) fn strip_terminal_escapes_preserving_newlines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\u{07}' || ch == '\u{9c}' {
                            break;
                        }
                        if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\u{9b}' => {
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                while let Some(ch) = chars.next() {
                    if ch == '\u{07}' || ch == '\u{9c}' {
                        break;
                    }
                    if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            '\n' => out.push('\n'),
            ch if ch.is_control() => out.push(' '),
            ch => out.push(ch),
        }
    }
    out
}

/// Screen a COMPLETE CLI stderr capture for auth/credential material before selecting any
/// excerpt, stripping terminal escapes and bounding the first non-empty line via the shared
/// credential-aware CLI sanitizer.
pub(super) fn sanitize_cli_stderr(stderr: &[u8]) -> Option<String> {
    if stderr.is_empty() {
        return None;
    }
    if af_telemetry::redact::carries_auth_material(stderr) {
        return Some("<stderr omitted: matched auth-material filter>".into());
    }
    let raw_text = String::from_utf8_lossy(stderr);
    let stripped = strip_terminal_escapes_preserving_newlines(&raw_text);
    if af_telemetry::redact::carries_auth_material(stripped.as_bytes()) {
        return Some("<stderr omitted: matched auth-material filter>".into());
    }
    if raw_text
        .lines()
        .any(af_telemetry::redact::looks_like_credential)
        || stripped.lines().any(|line| {
            af_telemetry::redact::looks_like_credential(line)
                || af_telemetry::redact::bounded_cli_line(line)
                    == af_telemetry::redact::WITHHELD_LINE
        })
    {
        return Some("<stderr omitted: matched auth-material filter>".into());
    }
    let first = stripped.lines().map(str::trim).find(|l| !l.is_empty())?;
    let bounded = af_telemetry::redact::bounded_cli_line(first);
    if bounded.is_empty() {
        return None;
    }
    if bounded == af_telemetry::redact::WITHHELD_LINE {
        return Some("<stderr omitted: matched auth-material filter>".into());
    }
    Some(bounded)
}

/// Format a JSON Schema validation error using only a screened, bounded structural instance path
/// and a safe validation category. Never interpolates `err.to_string()`, rejected instance
/// values, unexpected property names, or schema `const`/`enum`/`pattern` literals.
pub(super) fn format_schema_violation(
    validator: &jsonschema::Validator,
    value: &Value,
) -> Option<String> {
    let err = validator.iter_errors(value).next()?;
    let raw_path = err.instance_path().to_string();
    let label = if raw_path.is_empty() {
        "<root>".to_owned()
    } else if af_telemetry::redact::carries_auth_material(raw_path.as_bytes())
        || af_telemetry::redact::looks_like_credential(&raw_path)
    {
        "<redacted-path>".to_owned()
    } else {
        let stripped = strip_terminal_escapes_preserving_newlines(&raw_path);
        if af_telemetry::redact::carries_auth_material(stripped.as_bytes())
            || af_telemetry::redact::looks_like_credential(&stripped)
        {
            "<redacted-path>".to_owned()
        } else {
            let safe = af_telemetry::redact::bounded_cli_line(&stripped);
            if safe.is_empty() || safe == af_telemetry::redact::WITHHELD_LINE {
                "<redacted-path>".to_owned()
            } else {
                safe
            }
        }
    };
    let category = match err.kind() {
        jsonschema::error::ValidationErrorKind::Type { kind } => match kind {
            jsonschema::error::TypeKind::Single(ty) => format!("expected type `{ty}`"),
            jsonschema::error::TypeKind::Multiple(types) => {
                let names: Vec<_> = types.iter().map(|t| t.to_string()).collect();
                format!("expected one of types [{}]", names.join(", "))
            }
        },
        jsonschema::error::ValidationErrorKind::Required { .. } => {
            "missing required property".to_owned()
        }
        jsonschema::error::ValidationErrorKind::AdditionalProperties { .. }
        | jsonschema::error::ValidationErrorKind::UnevaluatedProperties { .. } => {
            "unexpected additional property".to_owned()
        }
        jsonschema::error::ValidationErrorKind::AdditionalItems { .. }
        | jsonschema::error::ValidationErrorKind::UnevaluatedItems { .. } => {
            "unexpected additional item".to_owned()
        }
        jsonschema::error::ValidationErrorKind::Constant { .. } => {
            "did not match schema `const` constraint".to_owned()
        }
        jsonschema::error::ValidationErrorKind::Enum { .. } => {
            "did not match schema `enum` constraint".to_owned()
        }
        other => {
            let kw = strip_terminal_escapes_preserving_newlines(other.keyword());
            let safe_kw = af_telemetry::redact::bounded_cli_line(&kw);
            if safe_kw.is_empty() || safe_kw == af_telemetry::redact::WITHHELD_LINE {
                "violated schema constraint".to_owned()
            } else {
                format!("violated `{safe_kw}` constraint")
            }
        }
    };
    Some(format!("at `{label}`: {category}"))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    harness: ConnectorConfiguration,
    environment_digest: String,
    endpoint: InferenceEndpoint,
    credential_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bearer_file: Option<PathBuf>,
    minisign_secret_key: PathBuf,
    minisign_public_key: String,
    max_request_bytes: usize,
    max_response_bytes: usize,
    max_output_tokens: u32,
    // The independently admitted route must enforce this per-request price.
    #[serde(default, skip_serializing_if = "is_zero")]
    hard_cost_cap_microusd: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_artifact_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_implementer: Option<implementer::Configuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pi: Option<pi::Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kimi_cli: Option<kimi_cli::Configuration>,
    #[cfg(test)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixture_socket: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Route {
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) pricing: Pricing,
}

/// Host-admitted microdollars per million tokens.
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

    pub(super) fn charge(&self, input: u64, cached_input: u64, output: u64) -> Option<u64> {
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

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Configuration {
    fn has_declared_context(&self, arguments: &Value) -> bool {
        self.model_route().is_some()
            && (arguments.get("role").is_some_and(Value::is_string)
                || arguments.get("input").is_some()
                || arguments["context"]["mounts"]
                    .as_object()
                    .is_some_and(|mounts| !mounts.is_empty()))
    }

    fn model_route(&self) -> Option<&Route> {
        self.codex
            .as_ref()
            .or(self.pi.as_ref().map(|pi| &pi.binding))
            .or(self.kimi_cli.as_ref().map(|cli| &cli.binding))
    }

    pub(super) fn applies(&self, repository: &str) -> bool {
        self.harness.repositories.contains(repository)
    }

    /// A protected effect needs a single direct turn with observed usage.
    /// The generic HTTPS broker returns no usage even with a hard reservation.
    pub(super) fn supports_managed(&self, provider: &Provider) -> bool {
        provider.backend == "codex-personal"
            && matches!(provider.budget_enforcement, BudgetEnforcement::Hard)
            && self.hard_cost_cap_microusd > 0
            && self.codex.is_some()
            && self.codex_implementer.is_none()
            && self.pi.is_none()
            && self.kimi_cli.is_none()
    }

    pub(super) fn supports_context_budget(&self, tokens: u64) -> bool {
        let remaining = self.harness.ceiling.tokens.saturating_sub(tokens);
        let output = remaining.min(u64::from(self.max_output_tokens));
        tokens > 0
            && output > 0
            && self
                .model_route()
                .and_then(|route| route.pricing.maximum(tokens, output))
                .is_some_and(|amount| amount <= self.hard_cost_cap_microusd)
    }

    /// Check the actual serialized single-turn request before spending the
    /// one-use job. The adapter repeats these checks on the live invocation.
    pub(super) fn check_fixed_request(
        &self,
        id: &str,
        mut arguments: Value,
        result_type: &Value,
    ) -> reducer::Result<()> {
        let route = self.codex.as_ref().ok_or(Error::InvalidDeclaration)?;
        if !super::protected::supports_resolved_context(&arguments["context"]) {
            return Err(Error::InvalidArguments.into());
        }
        let input = arguments["context"]["max_tokens"]
            .as_u64()
            .ok_or(afl_engine::storage::Error::Budget)?;
        let ceiling = self.harness.ceiling;
        let output = output_capacity(ceiling, input, self.max_output_tokens)?;
        arguments["model"] = Value::String(route.model.clone());
        arguments["effort"] = Value::String(route.effort.clone());
        arguments["max_output_tokens"] = Value::from(output);
        if self.has_declared_context(&arguments) {
            // Protected contexts cannot have mounts or workspace access.
            context::prepare(None, &mut arguments, self.max_request_bytes, None)?;
        }
        let derived;
        let schema = match self.harness.result_schema.as_ref() {
            Some(schema) => schema,
            None => {
                derived =
                    json_schema_from_ir_type(result_type).map_err(|_| Error::InvalidDeclaration)?;
                &derived
            }
        };
        af_connector::Operation::new(self.harness.operation.clone(), schema)?
            .validate_arguments(&arguments)?;
        // Independent limits cover the raw result and the broker envelope.
        // Derived schemas additionally bound the normalized AFL result.
        // The permit's response cap already reserves framing overhead for
        // every byte encoded as a JSON integer in the return RPC.
        let minimum = minimum_result_shape(result_type, true);
        let result_limit = self.harness.operation.max_result_bytes;
        if minimum.to_string().len() > result_limit
            || codex::completion_bytes(&minimum).len() > self.max_response_bytes
            || (self.harness.result_schema.is_none()
                && minimum_result_shape(result_type, false).to_string().len() > result_limit)
        {
            return Err(Error::InvalidDeclaration.into());
        }
        let request = inference_request(&arguments)?;
        let body = bounded_model_body(&request, schema, false, self.max_request_bytes, input)?;
        check_worst_case_budget(
            &route.pricing,
            body.len() as u64,
            input,
            u64::from(output),
            1,
            ceiling,
            Some(self.hard_cost_cap_microusd),
        )?;
        // The RPC retains role/input alongside their rendered messages.
        // Validate both frames with the real static binding. A live deadline
        // and challenge are created only when the adapter actually dispatches.
        self.inference_binding(id, &arguments, &route.model, &route.effort, output, 0)?
            .check_managed_call(arguments, request)?;
        Ok(())
    }

    pub(super) fn check_managed_confinement(&self) -> std::result::Result<(), Error> {
        #[cfg(test)]
        if std::env::var_os("AF_TEST_MISSING_CONFINEMENT_LAUNCHER").is_some() {
            return Err(Error::ConfinementUnavailable);
        }
        af_connector::check_inference_confinement(&self.harness.executable)
    }

    fn inference_binding(
        &self,
        id: &str,
        arguments: &Value,
        model: &str,
        effort: &str,
        max_output_tokens: u32,
        deadline_unix_ms: u64,
    ) -> reducer::Result<InferenceBinding> {
        Ok(InferenceBinding {
            operation: AGENT.into(),
            resource: id.into(),
            arguments_digest: schema_digest(arguments)?,
            harness_digest: self.harness.executable_digest.clone(),
            provider: id.into(),
            endpoint: self.endpoint.clone(),
            environment_digest: self.environment_digest.clone(),
            model: model.into(),
            effort: effort.into(),
            max_request_bytes: self.max_request_bytes,
            max_response_bytes: self.max_response_bytes,
            max_output_tokens,
            deadline_unix_ms,
            attempts: 1,
        })
    }

    pub(super) fn declaration(
        &self,
        id: &str,
        pin: &LoadedPin,
        repository: Option<&super::local_git::Configuration>,
    ) -> Result<OperationPin> {
        let provider = pin
            .environment
            .provider(id)
            .ok_or_else(|| refused("AFL provider is absent from the pinned environment"))?;
        let concrete = match (
            &self.codex,
            &self.pi,
            &self.kimi_cli,
            provider.backend.as_str(),
        ) {
            (Some(route), None, None, "codex-personal")
                if route.backend == provider.backend
                    && self.harness.protocol == codex::protocol().map_err(refused)? =>
            {
                Some((route, "/responses"))
            }
            (None, Some(route), None, "pi-personal")
                if route.binding.backend == kimi::BACKEND
                    && kimi::supports(&route.binding.model, &route.binding.effort)
                    && self.harness.protocol == pi::protocol().map_err(refused)?
                    && matches!(
                        provider.budget_enforcement,
                        BudgetEnforcement::SoftPerAttempt
                    ) =>
            {
                Some((&route.binding, "/chat/completions"))
            }
            (None, None, Some(cli), "kimi-cli") => {
                cli.admit(provider, self)?;
                Some((&cli.binding, "/chat/completions"))
            }
            (None, None, None, "afl-https-inference") => None,
            _ => {
                return Err(refused(
                    "AFL provider transport unavailable: the pinned backend has no signed inference broker route",
                ));
            }
        };
        let endpoint = &self.endpoint;
        let port = if endpoint.port == 443 {
            String::new()
        } else {
            format!(":{}", endpoint.port)
        };
        let route = format!("https://{}{port}{}", endpoint.hostname, endpoint.path);
        let expected_route = concrete.map_or_else(
            || provider.endpoint.clone(),
            |(_, suffix)| format!("{}{suffix}", provider.endpoint.trim_end_matches('/')),
        );
        let hard = matches!(provider.budget_enforcement, BudgetEnforcement::Hard);
        let cost = (provider.max_attempt_cost_usd.get_ref() * 1_000_000.0).ceil();
        let mismatch = match () {
            () if self.codex_artifact_directory.is_some() && self.codex.is_none() => {
                "codex_artifact_directory"
            }
            () if self.codex_implementer.is_some() && self.codex.is_none() => "codex_implementer",
            () if self.bearer_file.is_none() != self.kimi_cli.is_some() => "bearer_file",
            () if self.harness.operation.name != AGENT => "harness.operation.name",
            () if self.harness.operation.effect_class != EffectClass::Inference => {
                "harness.operation.effect_class"
            }
            () if self
                .harness
                .result_schema
                .as_ref()
                .is_some_and(|schema| !schema.is_object()) =>
            {
                "harness.result_schema"
            }
            () if self.harness.authority_instance_id.is_empty() => "harness.authority_instance_id",
            () if expected_route != route => "endpoint route",
            () if concrete.is_none() && !hard => "budget_enforcement",
            () if concrete.is_some_and(|(route, _)| route.model != provider.model) => "model",
            () if concrete.is_some_and(|(route, _)| route.effort != provider.reasoning_effort) => {
                "effort"
            }
            () if concrete.is_some_and(|(route, _)| !route.pricing.valid()) => "pricing",
            () if self.pi.is_some() && self.hard_cost_cap_microusd != 0 => "hard_cost_cap_microusd",
            () if self.pi.is_some() && self.max_output_tokens > kimi::MAX_OUTPUT_TOKENS => {
                "max_output_tokens"
            }
            () if provider.credential_ref != self.credential_ref => "credential_ref",
            () if pin.pin.environment_digest != self.environment_digest => "environment_digest",
            () if cost >= i64::MAX as f64 => "max_attempt_cost_usd",
            () if (hard && self.hard_cost_cap_microusd == 0)
                || self.hard_cost_cap_microusd > cost as u64 =>
            {
                "hard_cost_cap_microusd"
            }
            () if self.harness.ceiling.cost_microusd != cost as u64 => {
                "harness.ceiling.cost_microusd"
            }
            () if self.harness.ceiling.tokens == 0 => "harness.ceiling.tokens",
            () if self.max_output_tokens == 0 => "max_output_tokens",
            () if !(1..=af_connector::protocol::MAX_FRAME_BYTES - 1024)
                .contains(&self.max_request_bytes) =>
            {
                "max_request_bytes"
            }
            () if !(1..=(af_connector::protocol::MAX_FRAME_BYTES - 1024) / 4)
                .contains(&self.max_response_bytes) =>
            {
                "max_response_bytes"
            }
            () => "",
        };
        if !mismatch.is_empty() {
            return Err(refused(format!(
                "AFL provider route or ceiling differs from the pinned environment: {mismatch}"
            )));
        }
        let bytes = if self.kimi_cli.is_some() {
            serde_json::to_vec(&("afl/kimi-cli@1", self, repository)).map_err(refused)?
        } else if let Some(implementer) = &self.codex_implementer {
            implementer.admit(id, provider, self)?;
            let repository =
                repository.ok_or_else(|| refused("missing AFL implementer repository"))?;
            serde_json::to_vec(&("afl/codex-implementer@1", self, repository)).map_err(refused)?
        } else if self.harness.result_schema.is_none() {
            serde_json::to_vec(&("afl/provider-ir-schema@1", self, &pin.pin.ir_digest))
                .map_err(refused)?
        } else {
            serde_json::to_vec(self).map_err(refused)?
        };
        Ok(OperationPin {
            adapter_digest: digest(&bytes),
            authority_instance_id: self.harness.authority_instance_id.clone(),
            kind: DispatchKind::Provider,
            ceiling: self.harness.ceiling,
        })
    }

    pub(super) fn worker_handler<'a>(
        &'a self,
        id: &'a str,
        pin: &'a LoadedPin,
    ) -> Result<(OperationPin, impl WorkerCallHandler + 'a)> {
        let declaration = self.declaration(id, pin, None)?;
        let adapter = self.adapter(id, pin, None)?;
        Ok((
            declaration.clone(),
            ProviderWorkerHandler {
                adapter,
                declaration,
                ir: pin.program.ir(),
            },
        ))
    }

    pub(super) fn adapter<'a>(
        &'a self,
        id: &'a str,
        pin: &'a LoadedPin,
        local_git: Option<LocalGit<'a>>,
    ) -> Result<ProviderAdapter<'a>> {
        let settings = pin
            .environment
            .provider(id)
            .ok_or_else(|| refused("AFL provider is absent from the pinned environment"))?;
        if self.codex.is_some() || self.pi.is_some() {
            #[cfg(not(test))]
            self.harness.verify_running_af()?;
        }
        if let Some(route) = &self.pi {
            route.check_artifact_directory()?;
        }
        if let Some(directory) = &self.codex_artifact_directory {
            context::check_artifact_directory(directory)?;
        }
        let connector = match &self.harness.result_schema {
            Some(schema) => Some(self.harness.connector_with_result(schema)?),
            None => {
                self.harness.verify_executable_and_descriptor()?;
                None
            }
        };
        check_host_file(&self.minisign_secret_key)?;

        let key_bytes = zeroize::Zeroizing::new(super::read_text(&self.minisign_secret_key)?);
        let key = minisign::SecretKeyBox::from_string(&key_bytes)
            .map_err(|_| refused(Error::PermitDenied))?;
        let signer = minisign::SecretKey::from_unencrypted_box(key)
            .map_err(|_| refused(Error::PermitDenied))?;
        let trusted_key = minisign::PublicKeyBox::from_string(&self.minisign_public_key)
            .and_then(minisign::PublicKeyBox::into_public_key)
            .map_err(|_| refused(Error::PermitDenied))?;
        if minisign::PublicKey::from_secret_key(&signer)
            .map_err(|_| refused(Error::PermitDenied))?
            != trusted_key
        {
            return Err(refused(Error::PermitDenied));
        }
        let bearer = match &self.bearer_file {
            Some(path) => {
                check_host_file(path)?;
                super::read_text(path)?.trim_end().to_owned()
            }
            None => String::new(),
        };
        let adapter = ProviderAdapter {
            id,
            config: self,
            settings,
            local_git,
            connector,
            bearer,
            signer,
            managed: None,
        };
        if let Some(cli) = &self.kimi_cli {
            cli.verify(settings)?;
        } else {
            drop(adapter.https().map_err(refused)?);
        }
        Ok(adapter)
    }
}

fn check_host_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    super::host::require_canonical(path, "AFL provider authority file")?;
    #[cfg(not(test))]
    super::host::check_root_directories(path)?;
    let metadata = super::open_regular(path)?.metadata().map_err(refused)?;
    if !cfg!(test) && metadata.uid() != 0 {
        return Err(refused(format!(
            "AFL provider authority requires host-controlled private files: '{}' is owned by uid {}, expected uid 0",
            path.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o027 != 0 {
        return Err(refused(format!(
            "AFL provider authority requires host-controlled private files: '{}' has mode {:04o} (group writable or world accessible)",
            path.display(),
            metadata.mode() & 0o7777
        )));
    }
    Ok(())
}

pub(super) struct ProviderAdapter<'a> {
    id: &'a str,
    config: &'a Configuration,
    settings: &'a Provider,
    local_git: Option<LocalGit<'a>>,
    connector: Option<Connector>,
    bearer: String,
    signer: minisign::SecretKey,
    managed: Option<Arc<ManagedInvocation>>,
}

struct ManagedInvocation {
    access: Access,
    run: RunContext,
    trust: VerifiedTrust,
}

impl ManagedInvocation {
    fn acquire(&self, point: ReleasePoint, blocked: &AtomicBool) -> Option<Box<dyn Send + Sync>> {
        let point = match point {
            ReleasePoint::Check => "check",
            ReleasePoint::Harness => "harness",
            ReleasePoint::Provider => "provider",
        };
        match super::protected::checked_release_at(&self.access, &self.run, &self.trust, point) {
            Ok(lock) => Some(Box::new(lock)),
            Err(afl_engine::approval::Error::Trust("E_OWNER_DENIED")) => None,
            Err(_) => {
                blocked.store(true, Ordering::Release);
                None
            }
        }
    }
}

// Never share a delivery observation across calls on the same provider.
#[derive(Default)]
struct ManagedAttempt {
    sent: bool,
    blocked: Arc<AtomicBool>,
}

impl ManagedAttempt {
    fn classify(&self, cause: reducer::Error) -> reducer::Error {
        if self.sent
            || matches!(
                cause,
                reducer::Error::ProviderTerminal { .. }
                    | reducer::Error::ObservedProviderUsage { .. }
            )
        {
            return cause;
        }
        // A confirmed denial is a refusal. A withdrawn job still blocks
        // publication of that refusal at the claim-bound release check.
        let status = if self.blocked.load(Ordering::Acquire)
            || cause
                .managed_authority_block()
                .is_some_and(|code| code != "E_OWNER_DENIED")
        {
            ProviderStatus::Blocked
        } else {
            ProviderStatus::NotSent
        };
        reducer::Error::ProviderTerminal {
            status,
            usage: None,
        }
    }
}

struct ProviderWorkerHandler<'a> {
    adapter: ProviderAdapter<'a>,
    declaration: OperationPin,
    ir: &'a afl_ir::Ir,
}

impl WorkerCallHandler for ProviderWorkerHandler<'_> {
    fn execute(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> std::result::Result<WorkerOutcome, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Execute, None)
    }

    fn reconcile(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> std::result::Result<Option<WorkerOutcome>, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Reconcile, None)
            .map(Some)
    }

    fn execute_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: &af_connector::WorkerFence,
    ) -> std::result::Result<WorkerOutcome, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Execute, Some(fence))
    }

    fn reconcile_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: &af_connector::WorkerFence,
    ) -> std::result::Result<Option<WorkerOutcome>, WorkerCallError> {
        self.invoke(
            request,
            cancellation,
            InvocationMode::Reconcile,
            Some(fence),
        )
        .map(Some)
    }
}

impl ProviderWorkerHandler<'_> {
    fn resolve_result_type(&self, frame: &FrameKey) -> Option<&Value> {
        resolve_pinned_call_result_type(self.ir, self.adapter.id, frame)
    }

    fn invoke(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        mode: InvocationMode,
        fence: Option<&af_connector::WorkerFence>,
    ) -> std::result::Result<WorkerOutcome, WorkerCallError> {
        let adapter = &self.adapter;
        if request.adapter_digest != self.declaration.adapter_digest
            || !request.read_only
            || !request.tools.is_empty()
            || request.operation != AGENT
            || request.provider.as_deref() != Some(adapter.id)
            || request.ceiling != Some(self.declaration.ceiling.into())
            || request.arguments["model"].as_str() != Some(adapter.settings.model.as_str())
        {
            return Err("request outside host provider scope".into());
        }
        let frame = FrameKey::new(&request.frame).map_err(|error| error.to_string())?;
        let result_type = self
            .resolve_result_type(&frame)
            .ok_or_else(|| "request frame does not match an admitted pinned call".to_owned())?;
        let timeout = Duration::from_millis(request.timeout_ms);
        let call = Call {
            frame: &frame,
            operation: AGENT,
            arguments: &request.arguments,
            provider: Some(adapter.id),
            pin: &self.declaration,
            timeout,
            tools: &[],
            memory_bindings: vec![],
            memory_snapshots: vec![],
            read_only: true,
            result_type,
            cancellation,
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let output = adapter
            .output_tokens(&call)
            .map_err(|error| error.to_string())?;
        if let Some(route) = adapter.config.model_route() {
            if call.arguments["effort"].as_str() != Some(adapter.settings.reasoning_effort.as_str())
                || call.arguments["max_output_tokens"].as_u64() != Some(u64::from(output))
            {
                return Err("request differs from host provider limits".into());
            }
            adapter
                .check_price(route, &call, output)
                .map_err(|error| error.to_string())?;
        }
        let identity = request.invocation_identity()?;
        adapter
            .turn_with_transport(
                &call,
                request.arguments.clone(),
                Instant::now() + timeout,
                output,
                None,
                adapter
                    .https()
                    .and_then(|transport| transport.with_invocation(identity, mode))
                    .map_err(|error| error.to_string())?,
                fence,
                None,
            )
            .map(|(value, usage)| (value, usage.map(Into::into)))
            .map_err(|error| match error {
                reducer::Error::ObservedProviderUsage { source, usage } => {
                    WorkerCallError::observed_usage(source.to_string(), usage.into())
                }
                other => WorkerCallError::from(other.to_string()),
            })
    }
}

impl ProviderAdapter<'_> {
    pub(super) fn max_request_bytes(&self) -> usize {
        self.config.max_request_bytes
    }

    pub(super) fn authorize(
        &self,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        if call.operation != AGENT
            || call.provider != Some(self.id)
            || call.pin.kind != DispatchKind::Provider
            || !self.config.applies(&run.repository)
            || call
                .arguments
                .get("model")
                .is_some_and(|model| model.as_str() != Some(self.settings.model.as_str()))
        {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        require_mediated_tools(call)?;
        if let Some(implementer) = &self.config.codex_implementer {
            return implementer.authorize(self, trust, run, call);
        }
        if !call.memory_bindings.iter().all(|binding| {
            binding.read_only
                && MemoryScopeKey::parse(&binding.scope_key).is_ok()
                && matches!(binding.kind.as_str(), "key_value" | "event_log")
        }) {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        if self.config.kimi_cli.is_some() {
            kimi_cli::authorize(self, trust, run, call)?;
        } else if !call.read_only
            || !call.tools.is_empty()
            || !call.arguments["context"]["mounts"]
                .as_object()
                .is_some_and(|mounts| mounts.is_empty() || self.config.model_route().is_some())
        {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        let output = self.output_tokens(call)?;
        if let Some(route) = self.config.model_route() {
            messages(
                call.arguments,
                self.config.has_declared_context(call.arguments)
                    || !call.memory_bindings.is_empty(),
            )?;
            self.check_price(route, call, output)?;
        }
        Ok(())
    }

    fn check_price(&self, route: &Route, call: &Call<'_>, output: u32) -> reducer::Result<()> {
        let input = call.arguments["context"]["max_tokens"]
            .as_u64()
            .ok_or(afl_engine::storage::Error::Budget)?;
        let maximum = route.pricing.maximum(input, u64::from(output));
        let ceiling = if matches!(self.settings.budget_enforcement, BudgetEnforcement::Hard) {
            self.config.hard_cost_cap_microusd
        } else {
            call.pin.ceiling.cost_microusd
        };
        if maximum.is_none_or(|amount| amount > ceiling) {
            return Err(afl_engine::storage::Error::Budget.into());
        }
        Ok(())
    }

    fn output_tokens(&self, call: &Call<'_>) -> reducer::Result<u32> {
        let input = call.arguments["context"]["max_tokens"]
            .as_u64()
            .ok_or(afl_engine::storage::Error::Budget)?;
        output_capacity(call.pin.ceiling, input, self.config.max_output_tokens)
    }

    fn https(&self) -> std::result::Result<HttpsInference, Error> {
        HttpsInference::new(
            self.id.into(),
            self.config.endpoint.clone(),
            self.config.environment_digest.clone(),
            self.bearer.clone(),
        )
    }
}

impl ProviderAdapter<'_> {
    fn dispatch_attempt(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        attempt: Option<&mut ManagedAttempt>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        if let Some(guard) = &self.managed {
            if effect.run_id != guard.run.run_id
                || call.pool_target.is_some()
                || !super::protected::supports_resolved_context(&call.arguments["context"])
            {
                return Err(reducer::Error::Invalid("E_PROTECTED_ROUTE_UNAVAILABLE"));
            }
            guard
                .access
                .check_effect(effect)
                .map_err(reducer::Error::Invalid)?;
        }
        let start = Instant::now();
        let mut arguments = call.arguments.clone();
        arguments["model"] = Value::String(self.settings.model.clone());
        let deadline = start
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        if self.config.model_route().is_some() {
            arguments["effort"] = Value::String(self.settings.reasoning_effort.clone());
        }
        if let Some(target) = call.pool_target.as_ref()
            && target.dispatch_mode == afl_engine::pool::PoolDispatchMode::Remote
        {
            if self.config.codex_implementer.is_none() {
                if let Some(route) = &self.config.pi {
                    route.prepare_context(
                        &mut arguments,
                        self.config.max_request_bytes,
                        self.local_git.as_ref(),
                    )?;
                } else if self.config.has_declared_context(call.arguments) {
                    context::prepare(
                        self.config.codex_artifact_directory.as_deref(),
                        &mut arguments,
                        self.config.max_request_bytes,
                        self.local_git.as_ref(),
                    )?;
                }
                self.materialize_memory_context(call, &mut arguments)?;
                let output = self.output_tokens(call)?;
                if self.config.model_route().is_some() {
                    arguments["max_output_tokens"] = Value::from(output);
                }
            }
            let (value, usage) = afl_engine::pool::dispatch_remote_pool_call_with_usage(
                target,
                call,
                effect,
                Some(arguments),
            )?;
            return Ok((value, usage.map(Into::into)));
        }
        if let Some(implementer) = &self.config.codex_implementer {
            return implementer.dispatch(self, call, arguments, deadline);
        }
        if let Some(cli) = &self.config.kimi_cli {
            return cli.dispatch(self, call, arguments, deadline);
        }
        if let Some(route) = &self.config.pi {
            route.prepare_context(
                &mut arguments,
                self.config.max_request_bytes,
                self.local_git.as_ref(),
            )?;
        } else if self.config.has_declared_context(call.arguments) {
            context::prepare(
                self.config.codex_artifact_directory.as_deref(),
                &mut arguments,
                self.config.max_request_bytes,
                self.local_git.as_ref(),
            )?;
        }
        let output = self.output_tokens(call)?;
        if self.config.model_route().is_some() {
            arguments["max_output_tokens"] = Value::from(output);
        }
        self.turn(call, arguments, deadline, output, None, attempt)
    }
}

impl Adapter for ProviderAdapter<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        self.dispatch_with_usage(call, effect)
            .map(|(value, _)| value)
    }

    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        if self.managed.is_none() {
            return self.dispatch_attempt(call, effect, None);
        }
        let mut attempt = ManagedAttempt::default();
        self.dispatch_attempt(call, effect, Some(&mut attempt))
            .map_err(|cause| attempt.classify(cause))
    }

    fn reconcile(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> reducer::Result<reducer::execution::Observation> {
        self.reconcile_with_usage(call, effect).map(|(obs, _)| obs)
    }

    fn reconcile_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> reducer::Result<(reducer::execution::Observation, Option<Allowance>)> {
        if let Some(target) = call.pool_target.as_ref()
            && target.dispatch_mode == afl_engine::pool::PoolDispatchMode::Remote
        {
            return match afl_engine::pool::reconcile_remote_pool_call(target, call, effect)? {
                Some((value, usage)) => Ok((
                    reducer::execution::Observation::Completed(value),
                    usage.map(Into::into),
                )),
                None => Ok((reducer::execution::Observation::Unknown, None)),
            };
        }
        Ok((reducer::execution::Observation::Unknown, None))
    }
}

impl ProviderAdapter<'_> {
    pub(super) fn with_managed(
        mut self,
        access: Option<&Access>,
        run: &RunContext,
        trust: &VerifiedTrust,
    ) -> Result<Self> {
        if let Some(access) = access {
            if !self.config.supports_managed(self.settings) {
                return Err(refused("E_PROTECTED_ROUTE_UNAVAILABLE"));
            }
            self.managed = Some(Arc::new(ManagedInvocation {
                access: access.clone(),
                run: run.clone(),
                trust: trust.clone(),
            }));
        }
        Ok(self)
    }

    pub(super) fn materialize_memory_context(
        &self,
        call: &Call<'_>,
        arguments: &mut Value,
    ) -> reducer::Result<()> {
        context::append_captured_memory_snapshots(
            arguments,
            &call.memory_bindings,
            &call.memory_snapshots,
            self.config.max_request_bytes,
        )?;
        Ok(())
    }

    fn inference_permit(
        &self,
        arguments: &Value,
        deadline: Instant,
        max_output_tokens: u32,
        attempt: Option<&ManagedAttempt>,
    ) -> reducer::Result<af_connector::InferencePermit> {
        let mut deadline_unix_ms = super::now()
            .ok()
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| {
                ms.checked_add(
                    u64::try_from(deadline.checked_duration_since(Instant::now())?.as_millis())
                        .ok()?,
                )
            })
            .ok_or(reducer::Error::Deadline)?;
        if let Some(guard) = &self.managed {
            deadline_unix_ms = deadline_unix_ms.min(
                u64::try_from(guard.access.job.expires_at_ms)
                    .map_err(|_| reducer::Error::Deadline)?,
            );
        }
        let challenge = InferenceChallenge::new(self.config.inference_binding(
            self.id,
            arguments,
            &self.settings.model,
            &self.settings.reasoning_effort,
            max_output_tokens,
            deadline_unix_ms,
        )?)?;
        let grant = challenge.grant().clone();
        let signature = minisign::sign(
            None,
            &self.signer,
            grant.signing_bytes()?.as_slice(),
            None,
            None,
        )
        .map_err(|_| Error::PermitDenied)?;
        let permit = challenge.authorize(
            &grant,
            &signature.into_string(),
            &self.config.minisign_public_key,
        )?;
        if let Some(guard) = self.managed.clone() {
            let blocked = attempt.ok_or(Error::PermitDenied)?.blocked.clone();
            return Ok(permit.with_release_guard_at(move |point| guard.acquire(point, &blocked))?);
        }
        Ok(permit)
    }

    fn turn(
        &self,
        call: &Call<'_>,
        arguments: Value,
        deadline: Instant,
        max_output_tokens: u32,
        result_schema: Option<&Value>,
        attempt: Option<&mut ManagedAttempt>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let https = self.https()?;
        call.with_local_worker_fence_usage(|fence| {
            self.turn_with_transport(
                call,
                arguments,
                deadline,
                max_output_tokens,
                result_schema,
                https,
                fence,
                attempt,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn turn_with_transport(
        &self,
        call: &Call<'_>,
        mut arguments: Value,
        deadline: Instant,
        max_output_tokens: u32,
        result_schema: Option<&Value>,
        mut https: HttpsInference,
        fence: Option<&af_connector::WorkerFence>,
        attempt: Option<&mut ManagedAttempt>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        self.materialize_memory_context(call, &mut arguments)?;
        let derived_schema = match result_schema {
            Some(_) => None,
            None if self.config.harness.result_schema.is_none() => {
                Some(json_schema_from_ir_type(call.result_type).map_err(|msg| {
                    Error::AgentDiagnostic(format!(
                        "[E_SCHEMA_MISMATCH] cannot derive provider JSON Schema for `{}`: {msg}",
                        self.id
                    ))
                })?)
            }
            None => None,
        };
        let effective_override = result_schema.or(derived_schema.as_ref());
        let schema = effective_override
            .or(self.config.harness.result_schema.as_ref())
            .ok_or(Error::InvalidDeclaration)?;
        let pi = self.config.pi.is_some();
        let turns = if self.config.codex_implementer.is_some() {
            implementer::TURNS
        } else {
            1u64
        };
        let hard_cap = matches!(self.settings.budget_enforcement, BudgetEnforcement::Hard)
            .then_some(self.config.hard_cost_cap_microusd);
        let preflight = self
            .config
            .model_route()
            .map(|route| {
                let input_limit = arguments["context"]["max_tokens"]
                    .as_u64()
                    .ok_or(afl_engine::storage::Error::Budget)?;
                let request = inference_request(&arguments)?;
                let body = bounded_model_body(
                    &request,
                    schema,
                    pi,
                    self.config.max_request_bytes,
                    input_limit,
                )?;
                // Prove before dispatch that even the conservative 1-byte-per-token
                // upper bound (body.len()) fits within the attempt's authorized
                // token and cost ceilings (including the route's hard cost cap when
                // hard enforcement is configured), so provider spend cannot exceed
                // reserved or hard-capped limits on high-entropy inputs.
                check_worst_case_budget(
                    &route.pricing,
                    body.len() as u64,
                    input_limit,
                    u64::from(request.max_output_tokens),
                    turns,
                    call.pin.ceiling,
                    hard_cap,
                )?;
                Ok::<_, reducer::Error>((input_limit, body))
            })
            .transpose()?;
        let scoped_connector = effective_override
            .map(|schema| self.config.harness.connector_with_result(schema))
            .transpose()
            .map_err(|error| reducer::Error::Reference(error.message))?;
        let active_connector = scoped_connector
            .as_ref()
            .or(self.connector.as_ref())
            .ok_or(Error::InvalidDeclaration)?;
        let should_normalize = result_schema.is_none() && derived_schema.is_some();
        let max_result_bytes = self.config.harness.operation.max_result_bytes;
        let normalize_if_derived = |val: Value| -> std::result::Result<Value, Error> {
            if should_normalize {
                let normalized = normalize_optional_fields(
                    call.result_type,
                    val,
                    OptionalWireFormat::BareNullable,
                )
                .map_err(|_| Error::InvalidResult)?;
                if serde_json::to_vec(&normalized)
                    .map_err(|_| Error::InvalidResult)?
                    .len()
                    > max_result_bytes
                {
                    return Err(Error::InvalidResult);
                }
                Ok(normalized)
            } else {
                Ok(val)
            }
        };
        let permit =
            self.inference_permit(&arguments, deadline, max_output_tokens, attempt.as_deref())?;
        let invocation = Invocation {
            operation: AGENT,
            arguments,
            mounts: vec![],
            resource: Some(self.id),
            permit: None,
            timeout: deadline.saturating_duration_since(Instant::now()),
            cancellation: call.cancellation,
        };
        if let Some((route, (input_limit, expected_body))) =
            self.config.model_route().zip(preflight)
        {
            let mut transport = ModelTransport {
                adapter: self,
                https,
                pricing: &route.pricing,
                schema,
                input_limit,
                turns,
                ceiling: call.pin.ceiling,
                hard_cost_cap_microusd: hard_cap,
                expected_body,
                usage: None,
                managed_terminal: None,
                #[cfg(test)]
                fixture_sent: false,
            };
            let result = active_connector
                .invoke_inference_fenced(invocation, vec![], permit, &mut transport, fence)
                .and_then(normalize_if_derived);
            if let Some(attempt) = attempt {
                attempt.sent = transport.https.managed_request_sent();
                #[cfg(test)]
                {
                    attempt.sent |= transport.fixture_sent;
                }
            }
            if let Some(status) = transport.managed_terminal
                && (status != ProviderStatus::Completed
                    || transport.usage.is_none()
                    || result.is_err())
            {
                return Err(reducer::Error::ProviderTerminal {
                    status,
                    usage: transport.usage,
                });
            }
            return with_observed_usage(result.map_err(Into::into), transport.usage);
        }
        #[cfg(test)]
        if let Some(socket) = &self.config.fixture_socket {
            let value = active_connector
                .invoke_inference_fenced(
                    invocation,
                    vec![],
                    permit,
                    &mut FixtureTransport {
                        path: socket,
                        https: &https,
                    },
                    fence,
                )
                .and_then(normalize_if_derived)?;
            return Ok((value, None));
        }
        let value = active_connector
            .invoke_inference_fenced(invocation, vec![], permit, &mut https, fence)
            .and_then(normalize_if_derived)?;
        Ok((value, None))
    }
}

fn resolve_pinned_call_result_type<'a>(
    ir: &'a afl_ir::Ir,
    provider_id: &str,
    frame: &FrameKey,
) -> Option<&'a Value> {
    let raw = frame.as_str().strip_prefix("fk1:")?;
    let (is_hook, body_raw) = match raw.split_once("/$hook/") {
        Some((trigger, body)) => {
            if trigger.is_empty() || body.is_empty() || body.contains("/$hook/") {
                return None;
            }
            (true, body)
        }
        None => (false, raw),
    };
    let mut canonical = String::new();
    let mut segments = body_raw.split('/').peekable();
    while let Some(segment) = segments.next() {
        let (component, epoch) = match segment.split_once('@') {
            Some((name, epoch_str)) => {
                let idx = epoch_str.parse::<u64>().ok()?;
                if idx.to_string() != epoch_str {
                    return None;
                }
                (name, Some(idx))
            }
            None => (segment, None),
        };
        if component.is_empty() || component == "$hook" || component.contains('#') {
            return None;
        }
        if !canonical.is_empty() {
            canonical.push('/');
        }
        canonical.push_str(component);
        if let Some(idx) = epoch {
            segments.peek()?;
            let owner = ir.opcodes.iter().find(|op| {
                op.path == canonical
                    && matches!(op.op.as_str(), "revise" | "for_each" | "bench" | "monitor")
            })?;
            if let Some(max) = owner.operands["upper_bound"].as_u64()
                && idx >= max
            {
                return None;
            }
        }
    }
    let in_hook = ir.opcodes.iter().any(|op| {
        op.op == "hook"
            && canonical
                .strip_prefix(&op.path)
                .is_some_and(|tail| tail.starts_with('/'))
    });
    if in_hook != is_hook {
        return None;
    }
    let op = ir.opcodes.iter().find(|op| {
        op.path == canonical
            && op.op == "call"
            && op.operands["harness"] == "afl-harness@1"
            && alias(&op.operands["args"]["provider"]) == Some(provider_id)
            && op.operands["read_only"].as_bool().unwrap_or(false)
            && op.operands["tools"].as_array().is_none_or(Vec::is_empty)
    })?;
    op.operands.get("result_type").filter(|v| !v.is_null())
}

fn with_observed_usage(
    result: reducer::Result<Value>,
    usage: Option<Allowance>,
) -> reducer::Result<(Value, Option<Allowance>)> {
    match (result, usage) {
        (Ok(value), usage) => Ok((value, usage)),
        (Err(source), Some(usage)) => Err(reducer::Error::ObservedProviderUsage {
            source: Box::new(source),
            usage,
        }),
        (Err(source), None) => Err(source),
    }
}

struct ModelTransport<'a> {
    adapter: &'a ProviderAdapter<'a>,
    https: HttpsInference,
    pricing: &'a Pricing,
    schema: &'a Value,
    input_limit: u64,
    turns: u64,
    ceiling: Allowance,
    hard_cost_cap_microusd: Option<u64>,
    expected_body: String,
    usage: Option<Allowance>,
    managed_terminal: Option<ProviderStatus>,
    #[cfg(test)]
    fixture_sent: bool,
}

fn discarded_turn(
    bytes: &[u8],
    model: &str,
    pricing: &Pricing,
) -> Option<(ProviderStatus, Option<Allowance>)> {
    let observed = codex::observe(bytes, model, pricing).ok()?;
    Some((observed.status, observed.meter.map(|(_, charge)| charge)))
}

impl ModelTransport<'_> {
    fn post(
        &mut self,
        context: InferenceContext<'_>,
        body: &str,
        model: &str,
    ) -> std::result::Result<Vec<u8>, InferenceTransportError> {
        // A screened reply can still settle the turn. Use the ordinary
        // authenticated-stream parser and retain only typed observations.
        let observe_discard = |bytes: &[u8]| {
            if self.adapter.managed.is_some()
                && let Some((status, usage)) = discarded_turn(bytes, model, self.pricing)
            {
                self.managed_terminal = Some(status);
                self.usage = usage;
            }
        };
        #[cfg(test)]
        if let Some(socket) = &self.adapter.config.fixture_socket {
            if self.adapter.managed.is_some() {
                let bytes = FixtureTransport::post(socket, context, body, &mut self.fixture_sent)?;
                return self.https.screen_managed_response(bytes, observe_discard);
            }
            return FixtureTransport {
                path: socket,
                https: &self.https,
            }
            .exchange(context, body);
        }
        self.https.post_json_stream_observed(
            context,
            body,
            af_connector::MAX_STREAM_RESPONSE_BYTES,
            observe_discard,
        )
    }
}

impl InferenceTransport for ModelTransport<'_> {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> std::result::Result<InferenceResponse, InferenceTransportError> {
        let pi = self.adapter.config.pi.is_some();
        let body = bounded_model_body(
            request,
            self.schema,
            pi,
            context.binding.max_request_bytes,
            self.input_limit,
        )
        .map_err(|_| InferenceTransportError)?;
        // Bind the dispatched wire body to the exact preflight-authorized body and
        // re-verify the 1-byte/token worst-case budget against the kernel-owned
        // attempt ceiling and hard cap before any HTTPS egress.
        if body != self.expected_body {
            return Err(InferenceTransportError);
        }
        check_worst_case_budget(
            self.pricing,
            body.len() as u64,
            self.input_limit,
            u64::from(request.max_output_tokens),
            self.turns,
            self.ceiling,
            self.hard_cost_cap_microusd,
        )
        .map_err(|_| InferenceTransportError)?;
        let bytes = self.post(context, &body, &request.model)?;
        if pi {
            // Screen the public value, including escapes decoded by the native parser.
            let (value, usage) =
                kimi::completed_with_usage(&bytes).ok_or(InferenceTransportError)?;
            self.usage = Some(pi::allowance(&usage, self.pricing).ok_or(InferenceTransportError)?);
            let value = value.ok_or(InferenceTransportError)?;
            if !context.is_active()
                || value.to_string().contains(&self.adapter.bearer)
                || usage.prompt_tokens > self.input_limit
                || usage.completion_tokens > u64::from(request.max_output_tokens)
            {
                return Err(InferenceTransportError);
            }
            let response = pi::broker_response(&value, &usage);
            if response.bytes.len() > context.binding.max_response_bytes {
                return Err(InferenceTransportError);
            }
            return Ok(response);
        }
        let observed = codex::observe(&bytes, &request.model, self.pricing)?;
        if self.adapter.managed.is_some() {
            self.managed_terminal = Some(observed.status);
        }
        let (usage, charge) = observed.meter.ok_or(InferenceTransportError)?;
        self.usage = Some(charge);
        let response = observed.response;
        if !context.is_active()
            || observed.status != ProviderStatus::Completed
            || serde_json::to_string(&response)
                .map_err(|_| InferenceTransportError)?
                .contains(&self.adapter.bearer)
            || usage.input_tokens > self.input_limit
            || usage.output_tokens > u64::from(request.max_output_tokens)
        {
            return Err(InferenceTransportError);
        }
        let value = codex::result(&response).ok_or(InferenceTransportError)?;
        if value.to_string().contains(&self.adapter.bearer) {
            return Err(InferenceTransportError);
        }
        let response = codex::broker_response(&value, &usage);
        if response.bytes.len() > context.binding.max_response_bytes {
            return Err(InferenceTransportError);
        }
        Ok(response)
    }
}

pub(crate) fn inference_harness(
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> std::result::Result<(), Error> {
    let HostMessage::Hello(hello) = read_frame(input)? else {
        return Err(Error::ProtocolMismatch);
    };
    let pi = hello.protocol == pi::protocol()?;
    let protocol = if pi {
        pi::protocol()?
    } else {
        codex::protocol()?
    };
    write_frame(output, &AgentMessage::Hello(hello.accept(&protocol)?))?;
    let HostMessage::Call(call) = read_frame(input)? else {
        return Err(Error::Frame);
    };
    let [permit] = call.permits.as_slice() else {
        return Err(Error::PermitDenied);
    };
    if call.operation != AGENT || !call.mounts.is_empty() {
        return Err(Error::InvalidDeclaration);
    }
    let request = inference_request(&call.arguments)?;
    if pi && !kimi::supports(&request.model, &request.effort) {
        return Err(Error::InvalidDeclaration);
    }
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
    let value = if pi {
        if !matches!(response.usage, InferenceUsage::Observed { .. }) {
            return Err(Error::InvalidResult);
        }
        serde_json::from_slice(&response.bytes).map_err(|_| Error::InvalidResult)?
    } else {
        codex::completed(&response.bytes)
            .ok()
            .as_ref()
            .and_then(codex::result)
            .ok_or(Error::InvalidResult)?
    };
    write_frame(output, &AgentMessage::Result(value))
}

fn inference_request(arguments: &Value) -> std::result::Result<InferenceRequest, Error> {
    let string = |key: &str| {
        arguments[key]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error::InvalidDeclaration)
    };
    let messages = messages(arguments, false)?;
    Ok(InferenceRequest {
        model: string("model")?,
        effort: string("effort")?,
        messages,
        max_output_tokens: arguments["max_output_tokens"]
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .ok_or(Error::InvalidDeclaration)?,
    })
}

fn output_capacity(ceiling: Allowance, input: u64, max_output_tokens: u32) -> reducer::Result<u32> {
    let remaining = ceiling
        .tokens
        .checked_sub(input)
        .filter(|remaining| *remaining > 0)
        .ok_or(afl_engine::storage::Error::Budget)?;
    Ok(remaining.min(u64::from(max_output_tokens)) as u32)
}

fn check_worst_case_budget(
    pricing: &Pricing,
    body_bytes: u64,
    input_limit: u64,
    output_tokens: u64,
    turns: u64,
    ceiling: Allowance,
    hard_cost_cap_microusd: Option<u64>,
) -> reducer::Result<()> {
    let worst_case_input = body_bytes.max(input_limit);
    let worst_case_tokens = worst_case_input
        .checked_add(output_tokens)
        .and_then(|tokens| tokens.checked_mul(turns))
        .ok_or(afl_engine::storage::Error::Budget)?;
    let worst_case_cost = pricing
        .maximum(worst_case_input, output_tokens)
        .and_then(|cost| cost.checked_mul(turns))
        .ok_or(afl_engine::storage::Error::Budget)?;
    let effective_cost_ceiling =
        hard_cost_cap_microusd.map_or(ceiling.cost_microusd, |cap| ceiling.cost_microusd.min(cap));
    if worst_case_tokens > ceiling.tokens || worst_case_cost > effective_cost_ceiling {
        return Err(afl_engine::storage::Error::Budget.into());
    }
    Ok(())
}

pub(super) const MAX_BYTES_PER_INPUT_TOKEN: u64 = 4;

// Pre-flight check on serialized UTF-8 bytes before sending. The provider-reported
// usage.input_tokens / usage.prompt_tokens is still strictly enforced against
// input_limit after the response completes.
fn bounded_model_body(
    request: &InferenceRequest,
    schema: &Value,
    pi: bool,
    byte_limit: usize,
    input_limit: u64,
) -> reducer::Result<String> {
    let body = if pi {
        kimi::request(
            &request.effort,
            request.max_output_tokens,
            request
                .messages
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<_>>()?,
            schema,
        )
    } else {
        codex::body(request, schema)
    };
    let body = serde_json::to_string(&body)?;
    if body.len() > byte_limit
        || body.len() as u64 > input_limit.saturating_mul(MAX_BYTES_PER_INPUT_TOKEN)
    {
        return Err(afl_engine::storage::Error::Budget.into());
    }
    Ok(body)
}

#[test]
fn screening_withholds_the_stream_and_keeps_only_valid_terminal_observations() {
    use serde_json::json;
    let transport = HttpsInference::new(
        "fixture".into(),
        InferenceEndpoint {
            hostname: "fixture.invalid".into(),
            address: std::net::Ipv4Addr::LOCALHOST.into(),
            port: 443,
            path: "/inference".into(),
        },
        digest(b"fixture"),
        "fixture-bearer".into(),
    )
    .unwrap();
    let pricing = Pricing {
        input: 2_000_000,
        cached_input: 1_000_000,
        output: 5_000_000,
    };
    let screen = |event: &str| {
        let bytes = format!(
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"fixture-bearer\"}}\n\n{event}"
        );
        let mut observation = None;
        let result = transport.screen_managed_response(bytes.into_bytes(), |discarded| {
            observation = discarded_turn(discarded, "fixture-model", &pricing);
        });
        assert!(result.is_err());
        observation
    };
    let terminal = |status: &str, model: &str, total: u64| {
        let event = json!({
            "type": format!("response.{status}"),
            "response": {
                "status": status, "model": model, "service_tier":"default",
                "usage": {"input_tokens":36,"input_tokens_details":{"cached_tokens":4},
                    "output_tokens":16,"total_tokens":total}
            }
        });
        format!("data: {event}\n\n")
    };
    let charge = Some(Allowance {
        cost_microusd: 148,
        tokens: 52,
    });
    for (status, expected) in [
        ("completed", ProviderStatus::Completed),
        ("failed", ProviderStatus::Failed),
        ("incomplete", ProviderStatus::Incomplete),
    ] {
        let event = terminal(status, "fixture-model", 52);
        assert_eq!(screen(&event), Some((expected, charge)));
        assert_eq!(
            screen(&terminal(status, "other-model", 52)),
            Some((expected, None))
        );
        assert_eq!(
            screen(&terminal(status, "fixture-model", 51)),
            Some((expected, None))
        );
        assert_eq!(screen(&event.repeat(2)), None);
    }
    assert_eq!(screen(""), None);
    assert_eq!(screen("data: {\n\n"), None);
    assert_eq!(
        transport
            .screen_managed_response(b"clean".to_vec(), |_| panic!())
            .unwrap(),
        b"clean"
    );
}

#[cfg(test)]
#[test]
fn minimum_result_shape_counts_required_keys_and_nullable_wire_values() {
    use serde_json::json;
    let integer = json!({"kind":"scalar","value":"Int"});
    let text = json!({"kind":"scalar","value":"Text"});
    let ty = json!({"kind":"schema","value":["fixture",{
        "fields":{"kind":"tuple","value":[
            {"kind":"optional","value":integer},
            {"kind":"optional","value":{"kind":"tuple","value":[text]}},
            {"kind":"list","value":text},
            {"kind":"record","value":{"ok":{"kind":"scalar","value":"Bool"}}}
        ]}
    }]});
    let wire = minimum_result_shape(&ty, true);
    assert_eq!(wire, json!({"fields":[0,null,[],{"ok":true}]}));
    assert_eq!(
        minimum_result_shape(&ty, false),
        json!({"fields":[null,null,[],{"ok":true}]})
    );
    // [""] and null tie in raw JSON, but quoting the former takes more space.
    let alternative = json!({"fields":[0,[""],[],{"ok":true}]});
    assert_eq!(wire.to_string().len(), alternative.to_string().len());
    assert!(codex::completion_bytes(&wire).len() < codex::completion_bytes(&alternative).len());
}

#[cfg(test)]
#[test]
fn unsent_refusal_and_transient_block_never_replace_wire_evidence() {
    use reducer::Error::ProviderTerminal;
    let mut attempt = ManagedAttempt::default();
    let refused = || reducer::Error::Connector(Error::PermitDenied);
    assert!(matches!(
        attempt.classify(afl_engine::storage::Error::Budget.into()),
        ProviderTerminal {
            status: ProviderStatus::NotSent,
            usage: None
        }
    ));
    attempt.blocked.store(true, Ordering::Release);
    assert!(matches!(
        attempt.classify(refused()),
        ProviderTerminal {
            status: ProviderStatus::Blocked,
            usage: None
        }
    ));
    // The same error after a positive request write goes to the reducer's
    // unresolved dispatch path. A provider terminal always takes precedence.
    attempt.sent = true;
    assert!(matches!(
        attempt.classify(refused()),
        reducer::Error::Connector(Error::PermitDenied)
    ));
    let completed = ProviderTerminal {
        status: ProviderStatus::Completed,
        usage: None,
    };
    assert!(matches!(
        attempt.classify(completed),
        ProviderTerminal {
            status: ProviderStatus::Completed,
            usage: None
        }
    ));
}

#[cfg(test)]
#[test]
fn shared_model_request_checks_both_limits_after_rendering_memory() {
    use afl_engine::reducer::execution::{
        AgentMemoryBinding, AgentMemorySnapshot, memory_snapshot_digest,
    };
    use serde_json::json;

    let mut arguments = json!({
        "model": "fixture", "effort": "low", "max_output_tokens": 20,
        "context": { "include": [] }
    });
    assert!(inference_request(&arguments).is_err());
    let scope_key = MemoryScopeKey::for_run("fixture")
        .unwrap()
        .as_str()
        .to_owned();
    let binding = AgentMemoryBinding {
        name: "notes".into(),
        scope_key,
        kind: "key_value".into(),
        min_trust: "TaskOutput".into(),
        read_only: true,
    };
    let entries = vec![json!({"key": "note", "value": "Ω".repeat(512)})];
    let snapshot = AgentMemorySnapshot {
        digest: memory_snapshot_digest(
            &binding.name,
            &binding.scope_key,
            &binding.kind,
            &binding.min_trust,
            true,
            &entries,
        )
        .unwrap(),
        name: binding.name.clone(),
        scope_key: binding.scope_key.clone(),
        kind: binding.kind.clone(),
        min_trust: binding.min_trust.clone(),
        read_only: true,
        entries,
    };
    context::append_captured_memory_snapshots(&mut arguments, &[binding], &[snapshot], 4096)
        .unwrap();
    let request = inference_request(&arguments).unwrap();
    let schema = json!({"type": "object", "additionalProperties": false});
    for pi in [false, true] {
        let body = bounded_model_body(&request, &schema, pi, 4096, 4096).unwrap();
        assert!(body.contains("Read-only memory notes"));
        let min_tokens = (body.len() as u64).div_ceil(MAX_BYTES_PER_INPUT_TOKEN);
        assert!(bounded_model_body(&request, &schema, pi, body.len(), min_tokens).is_ok());
        assert!(bounded_model_body(&request, &schema, pi, body.len() - 1, 4096).is_err());
        assert!(bounded_model_body(&request, &schema, pi, 4096, min_tokens - 1).is_err());
    }
    // Realistic multi-file source prompt (> 64 KiB bytes, < 64k tokens) fits within 64k max_tokens.
    let large_args = json!({
        "model": "gpt-6.2-sol", "effort": "medium", "max_output_tokens": 4096,
        "context": { "include": ["x".repeat(180_000)] }
    });
    let large_req = inference_request(&large_args).unwrap();
    assert!(bounded_model_body(&large_req, &schema, false, 262_144, 64_000).is_ok());
    assert!(bounded_model_body(&large_req, &schema, false, 262_144, 40_000).is_err());

    // Hard-cap enforcement: declared input_limit (1000) fits hard_cost_cap (3000 microusd),
    // and body_bytes (2500) fits the attempt ceiling (10000 microusd), but the byte-based
    // worst-case cost (5100 microusd) exceeds hard_cost_cap and must be refused before dispatch.
    let pricing = Pricing {
        input: 2_000_000,
        cached_input: 500_000,
        output: 5_000_000,
    };
    let attempt_ceiling = Allowance {
        cost_microusd: 10_000,
        tokens: 10_000,
    };
    assert!(
        check_worst_case_budget(&pricing, 1_000, 1_000, 20, 1, attempt_ceiling, Some(3_000))
            .is_ok()
    );
    assert!(
        check_worst_case_budget(&pricing, 2_500, 1_000, 20, 1, attempt_ceiling, Some(3_000))
            .is_err()
    );
    assert!(check_worst_case_budget(&pricing, 2_500, 1_000, 20, 1, attempt_ceiling, None).is_ok());

    // Harness-submitted larger message: preflight body fits 1100-token ceiling, while
    // a substituted 2000-byte body passes the 4x byte bound for 1000 tokens but exceeds
    // the 1100-token worst-case ceiling and must be refused before dispatch.
    let tight_ceiling = Allowance {
        cost_microusd: 10_000,
        tokens: 1_100,
    };
    let preflight_args = json!({
        "model": "gpt-6.2-sol", "effort": "medium", "max_output_tokens": 100,
        "context": { "include": ["a".repeat(200)] }
    });
    let preflight_req = inference_request(&preflight_args).unwrap();
    let preflight_body = bounded_model_body(&preflight_req, &schema, false, 4096, 1_000).unwrap();
    assert!(
        check_worst_case_budget(
            &pricing,
            preflight_body.len() as u64,
            1_000,
            100,
            1,
            tight_ceiling,
            None,
        )
        .is_ok()
    );
    let larger_args = json!({
        "model": "gpt-6.2-sol", "effort": "medium", "max_output_tokens": 100,
        "context": { "include": ["a".repeat(2_000)] }
    });
    let larger_req = inference_request(&larger_args).unwrap();
    let larger_body = bounded_model_body(&larger_req, &schema, false, 4096, 1_000).unwrap();
    assert_ne!(larger_body, preflight_body);
    assert!(
        check_worst_case_budget(
            &pricing,
            larger_body.len() as u64,
            1_000,
            100,
            1,
            tight_ceiling,
            None,
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn normalize_optional_fields_handles_single_some_field_record_and_tuple_arity() {
    use serde_json::json;

    // 1. Optional<Record { some: Text }> under BareNullable (derived schema):
    //    bare {"some": "value"} must wrap once into {"some": {"some": "value"}}.
    let single_some_record_opt = json!({
        "kind": "optional",
        "value": {
            "kind": "schema",
            "value": [
                "local/Wrapper",
                {"some": {"kind": "scalar", "value": "Text"}}
            ]
        }
    });
    assert_eq!(
        normalize_optional_fields(
            &single_some_record_opt,
            json!({"some": "value"}),
            OptionalWireFormat::BareNullable,
        )
        .unwrap(),
        json!({"some": {"some": "value"}})
    );
    assert_eq!(
        normalize_optional_fields(
            &single_some_record_opt,
            Value::Null,
            OptionalWireFormat::BareNullable,
        )
        .unwrap(),
        Value::Null
    );

    // 2. Under Configured mode: bare {"some": "value"} wraps once, while already-wrapped
    //    {"some": {"some": "value"}} is preserved without double-wrapping.
    assert_eq!(
        normalize_optional_fields(
            &single_some_record_opt,
            json!({"some": "value"}),
            OptionalWireFormat::Configured,
        )
        .unwrap(),
        json!({"some": {"some": "value"}})
    );
    assert_eq!(
        normalize_optional_fields(
            &single_some_record_opt,
            json!({"some": {"some": "value"}}),
            OptionalWireFormat::Configured,
        )
        .unwrap(),
        json!({"some": {"some": "value"}})
    );

    // 3. Regular Optional<Int> and nested Optional<Optional<Int>>.
    let opt_int = json!({"kind": "optional", "value": {"kind": "scalar", "value": "Int"}});
    assert_eq!(
        normalize_optional_fields(&opt_int, json!(7), OptionalWireFormat::BareNullable).unwrap(),
        json!({"some": 7})
    );
    assert_eq!(
        normalize_optional_fields(&opt_int, json!({"some": 7}), OptionalWireFormat::Configured)
            .unwrap(),
        json!({"some": 7})
    );
    let nested_opt = json!({"kind": "optional", "value": opt_int});
    assert_eq!(
        normalize_optional_fields(&nested_opt, json!(7), OptionalWireFormat::BareNullable).unwrap(),
        json!({"some": {"some": 7}})
    );

    // 4. Tuple arity enforcement: exact length succeeds; extra or missing elements fail.
    let tuple_ty = json!({
        "kind": "tuple",
        "value": [
            {"kind": "scalar", "value": "Int"},
            {"kind": "optional", "value": {"kind": "scalar", "value": "Text"}}
        ]
    });
    assert_eq!(
        normalize_optional_fields(
            &tuple_ty,
            json!([1, "ok"]),
            OptionalWireFormat::BareNullable
        )
        .unwrap(),
        json!([1, {"some": "ok"}])
    );
    assert_eq!(
        normalize_optional_fields(&tuple_ty, json!([1, null]), OptionalWireFormat::Configured)
            .unwrap(),
        json!([1, null])
    );
    let extra_err = normalize_optional_fields(
        &tuple_ty,
        json!([1, "ok", "extra"]),
        OptionalWireFormat::Configured,
    )
    .expect_err("extra tuple elements must not be silently discarded");
    assert!(extra_err.contains("tuple arity mismatch"), "{extra_err}");
    assert!(
        normalize_optional_fields(&tuple_ty, json!([1]), OptionalWireFormat::Configured).is_err()
    );
    assert!(
        normalize_optional_fields(
            &tuple_ty,
            json!("not-array"),
            OptionalWireFormat::Configured
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn resolve_pinned_call_result_type_resolves_frames_loops_and_hooks_and_rejects_forged() {
    use serde_json::json;

    let triage_ty = json!({
        "kind": "schema",
        "value": [
            "local/Triage",
            {"severity": {"kind": "scalar", "value": "Text"}}
        ]
    });
    let hook_ty = json!({
        "kind": "record",
        "value": {"note": {"kind": "optional", "value": {"kind": "scalar", "value": "Text"}}}
    });
    let ir: afl_ir::Ir = serde_json::from_value(json!({
        "schema": "afl/ir@5",
        "afl_version": 1,
        "workflow_id": "remote_test",
        "inputs": [],
        "outputs": [],
        "edges": [],
        "ir_digest": "sha256:test",
        "opt_mode": "none",
        "opcodes": [
            {
                "path": "triage",
                "op": "call",
                "operands": {
                    "harness": "afl-harness@1",
                    "args": {"provider": {"expression": {"ref": "env.fixture"}}},
                    "read_only": true,
                    "tools": [],
                    "result_type": triage_ty
                }
            },
            {
                "path": "loop",
                "op": "revise",
                "operands": {"upper_bound": 3}
            },
            {
                "path": "loop/review",
                "op": "call",
                "operands": {
                    "harness": "afl-harness@1",
                    "args": {"provider": {"expression": {"ref": "env.fixture"}}},
                    "read_only": true,
                    "tools": [],
                    "result_type": triage_ty
                }
            },
            {
                "path": "on_vote",
                "op": "hook",
                "operands": {"event": "on_decision_requested"}
            },
            {
                "path": "on_vote/summarize",
                "op": "call",
                "operands": {
                    "harness": "afl-harness@1",
                    "args": {"provider": {"expression": {"ref": "env.fixture"}}},
                    "read_only": true,
                    "tools": [],
                    "result_type": hook_ty
                }
            },
            {
                "path": "writer",
                "op": "call",
                "operands": {
                    "harness": "afl-harness@1",
                    "args": {"provider": {"expression": {"ref": "env.fixture"}}},
                    "read_only": false,
                    "tools": [],
                    "result_type": triage_ty
                }
            }
        ]
    }))
    .unwrap();

    assert_eq!(
        resolve_pinned_call_result_type(&ir, "fixture", &FrameKey::new("fk1:triage").unwrap()),
        Some(&triage_ty)
    );
    assert_eq!(
        resolve_pinned_call_result_type(
            &ir,
            "fixture",
            &FrameKey::new("fk1:loop@2/review").unwrap()
        ),
        Some(&triage_ty)
    );
    // Out-of-bounds loop epoch is rejected.
    assert!(
        resolve_pinned_call_result_type(
            &ir,
            "fixture",
            &FrameKey::new("fk1:loop@3/review").unwrap()
        )
        .is_none()
    );
    // Hook call resolves only with /$hook/ trigger framing.
    assert_eq!(
        resolve_pinned_call_result_type(
            &ir,
            "fixture",
            &FrameKey::new("fk1:vote/$hook/on_vote/summarize").unwrap()
        ),
        Some(&hook_ty)
    );
    assert!(
        resolve_pinned_call_result_type(
            &ir,
            "fixture",
            &FrameKey::new("fk1:on_vote/summarize").unwrap()
        )
        .is_none()
    );
    // Different provider, non-read-only call, or unknown frame are rejected.
    assert!(
        resolve_pinned_call_result_type(&ir, "other", &FrameKey::new("fk1:triage").unwrap())
            .is_none()
    );
    assert!(
        resolve_pinned_call_result_type(&ir, "fixture", &FrameKey::new("fk1:writer").unwrap())
            .is_none()
    );
    assert!(
        resolve_pinned_call_result_type(&ir, "fixture", &FrameKey::new("fk1:missing").unwrap())
            .is_none()
    );
}

fn messages(
    arguments: &Value,
    allow_empty: bool,
) -> std::result::Result<Vec<InferenceMessage>, Error> {
    arguments["context"]["include"]
        .as_array()
        .filter(|values| allow_empty || !values.is_empty())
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
struct FixtureTransport<'a> {
    path: &'a Path,
    https: &'a HttpsInference,
}

#[cfg(test)]
impl InferenceTransport for FixtureTransport<'_> {
    fn infer(
        &mut self,
        context: af_connector::InferenceContext<'_>,
        request: &af_connector::protocol::InferenceRequest,
    ) -> std::result::Result<
        af_connector::protocol::InferenceResponse,
        af_connector::InferenceTransportError,
    > {
        let body = serde_json::to_string(request).map_err(|_| InferenceTransportError)?;
        Ok(InferenceResponse {
            bytes: self.exchange(context, &body)?,
            usage: af_connector::protocol::InferenceUsage::Unknown {},
        })
    }
}

#[cfg(test)]
impl FixtureTransport<'_> {
    fn exchange(
        &self,
        context: InferenceContext<'_>,
        body: &str,
    ) -> std::result::Result<Vec<u8>, InferenceTransportError> {
        let Some((identity, mode)) = self.https.invocation() else {
            return Self::post(self.path, context, body, &mut false);
        };
        let request = match mode {
            InvocationMode::Execute => {
                serde_json::json!({"method":"POST", "identity":identity, "body":body})
            }
            InvocationMode::Reconcile => serde_json::json!({"method":"GET", "identity":identity}),
        };
        let bytes = Self::post(self.path, context, &request.to_string(), &mut false)?;
        match mode {
            InvocationMode::Execute => Ok(bytes),
            InvocationMode::Reconcile => af_connector::recovered_response(&bytes, identity),
        }
    }

    fn post(
        path: &Path,
        context: InferenceContext<'_>,
        body: &str,
        sent: &mut bool,
    ) -> std::result::Result<Vec<u8>, InferenceTransportError> {
        use std::{
            io::{self, Read, Write},
            net::Shutdown,
            os::unix::net::UnixStream,
        };

        super::tests::protected_cases::change_authority_at("fixture-provider-send");
        if !context.is_active() || !context.binding.endpoint.address.is_loopback() {
            return Err(InferenceTransportError);
        }
        let mut socket = UnixStream::connect(path).map_err(|_| InferenceTransportError)?;
        let remaining = Some(context.deadline.saturating_duration_since(Instant::now()));
        socket
            .set_write_timeout(remaining)
            .map_err(|_| InferenceTransportError)?;
        socket
            .set_read_timeout(Some(std::time::Duration::from_millis(50)))
            .map_err(|_| InferenceTransportError)?;
        let mut bytes = body.as_bytes();
        while !bytes.is_empty() {
            let _guard = context
                .acquire_release()
                .map_err(|_| InferenceTransportError)?;
            let n = socket.write(bytes).map_err(|_| InferenceTransportError)?;
            if n == 0 {
                return Err(InferenceTransportError);
            }
            *sent = true;
            bytes = &bytes[n..];
        }
        socket
            .shutdown(Shutdown::Write)
            .map_err(|_| InferenceTransportError)?;
        let limit = context.binding.max_response_bytes;
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        while context.is_active() && bytes.len() <= limit {
            match socket.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return Err(InferenceTransportError),
            }
        }
        if bytes.len() > limit || !context.is_active() {
            return Err(InferenceTransportError);
        }
        Ok(bytes)
    }
}
