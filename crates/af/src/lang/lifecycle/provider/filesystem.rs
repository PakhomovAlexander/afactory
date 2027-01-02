//! Ephemeral read-only filesystem materialization for `context.filesystem`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};
#[cfg(target_os = "linux")]
use std::{
    io::{ErrorKind, Write},
    net::{IpAddr, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use af_connector::Error;
use afl_engine::reducer;
use afl_ir::value::ArtifactRef;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{LocalGit, digest};
use crate::lang::lifecycle::{io_unavailable, open_regular};

const REPO_TREE_MEDIA: &str = "application/vnd.afl.local-tree+json";
const DIR_REF_MEDIA: &str = "application/vnd.afl.fs-dir+json";

pub(super) struct MaterializedWorkspace {
    _root: TempDir,
    pub(super) root_path: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) cwd: PathBuf,
    expected_digest: String,
}

/// The tree is read-only while an agent runs. Its directories must be writable again before
/// `TempDir` can remove them, or a full copy of the repository stays behind.
#[cfg(unix)]
impl Drop for MaterializedWorkspace {
    fn drop(&mut self) {
        let _ = make_directories_writable(&self.root_path);
    }
}

/// Fail-closed pre-dispatch probe verifying kernel-enforced, credential-free,
/// network-denied execution namespace availability using the exact dispatch wrapper.
pub(super) fn probe_kernel_confinement(
    workspace: &MaterializedWorkspace,
    scratch: &Path,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    {
        // 1. Positive probe: confined command executes inside the exact workspace namespace.
        let mut ok_cmd = build_confined_command_raw(Path::new("/bin/true"), workspace, scratch)?;
        let out = af_process::run_supervised_captured_bounded_until(
            &mut ok_cmd,
            None,
            deadline,
            af_process::ExitPolicy::KillProcessGroup,
            Some(cancellation),
            1024,
        );
        if !out.status.is_ok_and(|s| s.success()) {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: Linux bwrap kernel confinement admission probe failed"
                    .into(),
            ));
        }

        // 2. Negative write probe: writing inside the kernel read-only mount MUST fail.
        let probe_file = workspace.root_path.join(".af-ro-probe");
        let mut ro_cmd = build_confined_command_raw(Path::new("/bin/sh"), workspace, scratch)?;
        ro_cmd.args([
            "-c",
            "touch \"$1\" 2>/dev/null && exit 0 || exit 1",
            "af-ro-probe",
            &probe_file.to_string_lossy(),
        ]);
        let ro_out = af_process::run_supervised_captured_bounded_until(
            &mut ro_cmd,
            None,
            deadline,
            af_process::ExitPolicy::KillProcessGroup,
            Some(cancellation),
            1024,
        );
        if ro_out.status.is_ok_and(|s| s.success()) {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: read-only bind mount accepted a write during probe"
                    .into(),
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (workspace, scratch, deadline, cancellation);
        Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: kernel confinement admission probe is not verified on this OS"
                .into(),
        ))
    }
}

/// Build a strictly credential-free, network-denied Linux `bwrap` command that exposes ONLY
/// `<attempt_root>` via a kernel read-only bind mount (`--ro-bind`), a private writable
/// `$TMPDIR`, and minimal system runtime binaries/libs. Zero provider homes, auth sockets,
/// or network namespaces are shared with the confined process or its descendants.
#[cfg(test)]
pub(super) fn build_confined_command(
    program: &Path,
    workspace: &MaterializedWorkspace,
    scratch: &Path,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> Result<std::process::Command, Error> {
    probe_kernel_confinement(workspace, scratch, deadline, cancellation)?;
    build_confined_command_raw(program, workspace, scratch)
}

/// Build a fail-closed OS-confined Linux `bwrap` command for native subscription CLIs
/// (`codex-cli`, `agy-cli`) executing directly inside the materialized read-only workspace.
///
/// Enforces:
/// - `--unshare-all --unshare-net --die-with-parent`: ZERO direct external network access
///   for the CLI or any descendant command (direct TCP/UDP/DNS fails with `ENETUNREACH`).
/// - AF-owned host-side `EgressAllowlistProxy` over a private Unix socket (`0600`) bridged
///   to loopback inside the sandbox via `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`, allowing ONLY
///   `CONNECT <admitted_model_host>:443` and rejecting all non-admitted hosts, IP literals,
///   non-443 ports, and non-global resolved IPs with `403 Forbidden`.
/// - `<attempt_root>` kernel `--ro-bind`.
/// - Minimal persistent CLI auth/config files kernel `--ro-bind`ed into private per-attempt
///   ephemeral storage (`ro_bind_mappings`); persistent provider homes are NEVER bound writable.
/// - Pre-dispatch fail-closed negative probes verifying workspace RO, persistent profile RO,
///   direct external network block, and arbitrary-host CONNECT proxy rejection.
// Host-side credential-mediating boundary for native CLI model requests.
// Keeps real persistent provider credentials strictly outside the sandbox mount namespace
// and injects authentication only on the host side via private stdin pipes for pinned
// (path_prefix, upstream_host) routes, requiring a random per-attempt bearer nonce and
// enforcing strict per-attempt request/byte/token accounting.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) enum MediatedPathMatch {
    /// Exact normalized path match (no descendant segments allowed).
    Exact(&'static str),
    /// Single-segment Gemini model inference action: `<prefix><model>:<action>`
    /// where `<model>` contains only `[A-Za-z0-9._-]` (no `/`, `..`, or `%`)
    /// and `<action>` is in the explicit allowed actions list.
    GeminiModelAction {
        prefix: &'static str,
        actions: &'static [&'static str],
    },
}

impl MediatedPathMatch {
    #[cfg(target_os = "linux")]
    fn matches(&self, path: &str) -> bool {
        match *self {
            Self::Exact(exact) => path == exact,
            Self::GeminiModelAction { prefix, actions } => {
                let Some(rest) = path.strip_prefix(prefix) else {
                    return false;
                };
                let Some((model, action)) = rest.split_once(':') else {
                    return false;
                };
                !model.is_empty()
                    && !model.contains("..")
                    && model
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                    && actions.contains(&action)
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct MediatedRoute {
    pub(super) method: &'static str,
    pub(super) path: MediatedPathMatch,
    pub(super) upstream_host: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BrokerUsageSnapshot {
    pub(super) total_tokens: u64,
    pub(super) unknown_usage: bool,
    pub(super) budget_exceeded: bool,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct BrokerBudgetState {
    settled_tokens: u64,
    reserved_tokens: u64,
    unknown_usage: bool,
    budget_exceeded: bool,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct BrokerTokenUsage {
    state: std::sync::Mutex<BrokerBudgetState>,
}

#[cfg(target_os = "linux")]
impl BrokerTokenUsage {
    fn snapshot(&self) -> BrokerUsageSnapshot {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        BrokerUsageSnapshot {
            total_tokens: s.settled_tokens,
            unknown_usage: s.unknown_usage,
            budget_exceeded: s.budget_exceeded,
        }
    }

    fn try_reserve(&self, max_tokens: u64) -> Option<u64> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.budget_exceeded || s.unknown_usage {
            s.budget_exceeded = true;
            return None;
        }
        let committed = s.settled_tokens.saturating_add(s.reserved_tokens);
        let remaining = max_tokens.saturating_sub(committed);
        if remaining == 0 {
            if s.settled_tokens >= max_tokens {
                s.budget_exceeded = true;
            }
            return None;
        }
        s.reserved_tokens = s.reserved_tokens.saturating_add(remaining);
        Some(remaining)
    }

    fn release_unused(&self, reserved: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.reserved_tokens = s.reserved_tokens.saturating_sub(reserved);
    }

    fn settle_verified(&self, reserved: u64, observed_tokens: u64, max_tokens: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.reserved_tokens = s.reserved_tokens.saturating_sub(reserved);
        s.settled_tokens = s.settled_tokens.saturating_add(observed_tokens);
        if s.settled_tokens > max_tokens {
            s.budget_exceeded = true;
        }
    }

    fn settle_unknown(&self, _reserved: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Retain the full outstanding reservation so later requests fail closed and
        // never spend budget that an unverified/cancelled call may have consumed.
        s.unknown_usage = true;
    }
}

#[cfg(target_os = "linux")]
struct BrokerReservationGuard {
    usage: Arc<BrokerTokenUsage>,
    reserved: u64,
    max_tokens: u64,
    dispatched: bool,
    settled: bool,
}

#[cfg(target_os = "linux")]
impl BrokerReservationGuard {
    fn mark_dispatched(&mut self) {
        self.dispatched = true;
    }

    fn settle_verified(mut self, observed_tokens: u64) {
        self.usage
            .settle_verified(self.reserved, observed_tokens, self.max_tokens);
        self.settled = true;
    }

    fn settle_unknown(mut self) {
        self.usage.settle_unknown(self.reserved);
        self.settled = true;
    }
}

#[cfg(target_os = "linux")]
impl Drop for BrokerReservationGuard {
    fn drop(&mut self) {
        if !self.settled {
            if self.dispatched {
                self.usage.settle_unknown(self.reserved);
            } else {
                self.usage.release_unused(self.reserved);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn is_non_inference_setup_route(path_only: &str) -> bool {
    path_only == "/v1internal:loadCodeAssist"
}

#[cfg(target_os = "linux")]
fn validate_setup_request_body(body: &[u8]) -> std::result::Result<(), ()> {
    if body.len() > 64 * 1024 {
        return Err(());
    }
    if body.is_empty() {
        return Ok(());
    }
    let parsed: Value = serde_json::from_slice(body).map_err(|_| ())?;
    if parsed.is_object() { Ok(()) } else { Err(()) }
}

/// Reject non-text, multimodal, remote-URL, cached-content, or server-side indirect input
/// references whose provider-side token cost cannot be conservatively bounded from the
/// serialized JSON request byte length.
#[cfg(target_os = "linux")]
fn contains_unbounded_input_modality(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(contains_unbounded_input_modality),
        Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "image_url"
                        | "input_image"
                        | "input_audio"
                        | "input_video"
                        | "audio"
                        | "video"
                        | "image"
                        | "document"
                        | "file_id"
                        | "file_data"
                        | "inlinedata"
                        | "inline_data"
                        | "filedata"
                        | "fileuri"
                        | "file_uri"
                        | "previous_response_id"
                        | "cachedcontent"
                        | "cached_content"
                        | "googlesearch"
                        | "google_search"
                        | "urlcontext"
                        | "url_context"
                ) {
                    return true;
                }
                if kl == "prompt"
                    && v.as_object()
                        .is_some_and(|p| p.contains_key("id") || p.contains_key("version"))
                {
                    return true;
                }
                if kl == "type"
                    && let Some(t) = v.as_str()
                {
                    let tl = t.to_ascii_lowercase();
                    if matches!(
                        tl.as_str(),
                        "image_url"
                            | "input_image"
                            | "input_audio"
                            | "input_file"
                            | "image"
                            | "audio"
                            | "video"
                            | "file"
                            | "document"
                            | "web_search"
                            | "web_search_preview"
                            | "web_search_preview_2025_03_11"
                            | "file_search"
                            | "code_interpreter"
                            | "computer_use_preview"
                    ) {
                        return true;
                    }
                }
                if contains_unbounded_input_modality(v) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// Conservatively upper-bound the input tokens of a text-only JSON request body (every UTF-8
/// byte is at most 1 BPE token, plus fixed protocol framing overhead), reject unbounded
/// multimodal or remote/indirect inputs, and enforce that
/// `input_upper_bound + aggregate_output_tokens <= remaining_tokens` across all choices or
/// candidates for every admitted inference POST route.
#[cfg(target_os = "linux")]
fn constrain_inference_request_body(
    path_only: &str,
    body: &[u8],
    remaining_tokens: u64,
) -> std::result::Result<Vec<u8>, ()> {
    const INPUT_FRAMING_OVERHEAD_TOKENS: u64 = 32;
    if remaining_tokens == 0 || body.is_empty() {
        return Err(());
    }
    let input_upper_bound = (body.len() as u64).saturating_add(INPUT_FRAMING_OVERHEAD_TOKENS);
    let max_aggregate_output = remaining_tokens
        .checked_sub(input_upper_bound)
        .filter(|&v| v > 0)
        .ok_or(())?;
    let mut parsed: Value = serde_json::from_slice(body).map_err(|_| ())?;
    if contains_unbounded_input_modality(&parsed) {
        return Err(());
    }
    let obj = parsed.as_object_mut().ok_or(())?;
    if path_only == "/v1/responses" || path_only == "/backend-api/codex/responses" {
        match obj.get("max_output_tokens") {
            Some(v) => {
                let n = v.as_u64().ok_or(())?;
                if n == 0 || n > max_aggregate_output {
                    return Err(());
                }
            }
            None => {
                obj.insert(
                    "max_output_tokens".into(),
                    Value::from(max_aggregate_output),
                );
            }
        }
    } else if path_only == "/v1/chat/completions" {
        let choices = match obj.get("n") {
            Some(v) => {
                let n = v.as_u64().ok_or(())?;
                if n == 0 || n > 128 {
                    return Err(());
                }
                n
            }
            None => 1,
        };
        let per_choice_max = max_aggregate_output / choices;
        if per_choice_max == 0 {
            return Err(());
        }
        let mut had_cap = false;
        for key in ["max_completion_tokens", "max_tokens"] {
            if let Some(v) = obj.get(key) {
                let n = v.as_u64().ok_or(())?;
                if n == 0 || n > per_choice_max {
                    return Err(());
                }
                had_cap = true;
            }
        }
        if !had_cap {
            obj.insert("max_completion_tokens".into(), Value::from(per_choice_max));
        }
    } else if path_only.ends_with(":generateContent")
        || path_only.ends_with(":streamGenerateContent")
    {
        let target_obj = if path_only.starts_with("/v1internal:") && obj.contains_key("request") {
            obj.get_mut("request")
                .and_then(Value::as_object_mut)
                .ok_or(())?
        } else {
            obj
        };
        if target_obj.contains_key("generationConfig")
            && target_obj.contains_key("generation_config")
        {
            return Err(());
        }
        if let Some(snake_cfg) = target_obj.remove("generation_config") {
            target_obj.insert("generationConfig".into(), snake_cfg);
        }
        let cfg = target_obj
            .entry("generationConfig")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        let cfg_obj = cfg.as_object_mut().ok_or(())?;
        if cfg_obj.contains_key("candidateCount") && cfg_obj.contains_key("candidate_count") {
            return Err(());
        }
        if let Some(snake_cc) = cfg_obj.remove("candidate_count") {
            cfg_obj.insert("candidateCount".into(), snake_cc);
        }
        if cfg_obj.contains_key("maxOutputTokens") && cfg_obj.contains_key("max_output_tokens") {
            return Err(());
        }
        if let Some(snake_mot) = cfg_obj.remove("max_output_tokens") {
            cfg_obj.insert("maxOutputTokens".into(), snake_mot);
        }
        let candidates = match cfg_obj.get("candidateCount") {
            Some(v) => {
                let c = v.as_u64().ok_or(())?;
                if c == 0 || c > 128 {
                    return Err(());
                }
                c
            }
            None => 1,
        };
        let per_candidate_max = max_aggregate_output / candidates;
        if per_candidate_max == 0 {
            return Err(());
        }
        match cfg_obj.get("maxOutputTokens") {
            Some(v) => {
                let n = v.as_u64().ok_or(())?;
                if n == 0 || n > per_candidate_max {
                    return Err(());
                }
            }
            None => {
                cfg_obj.insert("maxOutputTokens".into(), Value::from(per_candidate_max));
            }
        }
    } else {
        return Err(());
    }
    serde_json::to_vec(&parsed).map_err(|_| ())
}

#[cfg(target_os = "linux")]
fn build_broker_python_command(script: &str) -> std::process::Command {
    let mut py = std::process::Command::new("/usr/bin/python3");
    py.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .current_dir("/")
        .args(["-I", "-u", "-c", script]);
    for key in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(val) = std::env::var_os(key) {
            py.env(key, val);
        }
    }
    py
}

#[cfg(target_os = "linux")]
fn parse_broker_usage_settlement(
    stderr_text: &str,
    exit_ok: bool,
    exceeded_budget: bool,
) -> Option<u64> {
    if !exit_ok || exceeded_budget {
        return None;
    }
    let line = stderr_text.lines().rev().find(|l| !l.trim().is_empty())?;
    let parsed = serde_json::from_str::<Value>(line).ok()?;
    if parsed.get("complete").and_then(Value::as_bool) != Some(true)
        || parsed.get("saw_terminal_usage").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    let inp = parsed.get("input_tokens").and_then(Value::as_u64)?;
    let out_t = parsed.get("output_tokens").and_then(Value::as_u64)?;
    let tot = parsed
        .get("total_tokens")
        .and_then(Value::as_u64)?
        .max(inp.saturating_add(out_t));
    Some(tot)
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct ScopedUpstreamHeader {
    pub(super) upstream_host: String,
    pub(super) name: String,
    pub(super) value: String,
}

pub(super) fn is_valid_header_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

#[cfg(any(target_os = "linux", test))]
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Headers unconditionally reserved by the host broker in mediated mode and never forwarded
/// from the untrusted sandbox process, even if the host does not supply a replacement.
#[cfg(any(target_os = "linux", test))]
const BROKER_RESERVED_INCOMING_HEADERS: &[&str] = &[
    "host",
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "authorization",
    "x-goog-api-key",
    "x-api-key",
    "chatgpt-account-id",
];

#[cfg(any(target_os = "linux", test))]
fn build_mediated_upstream_headers(
    forward_headers: &[(String, String)],
    connection_nominated: &[String],
    upstream_host: &str,
    extra_upstream_headers: &[ScopedUpstreamHeader],
    auth_scheme: &str,
    real_bearer_token: Option<&str>,
) -> serde_json::Map<String, Value> {
    let mut hdr_map = serde_json::Map::new();
    for (k, v) in forward_headers {
        let trimmed_k = k.trim();
        let k_lower = trimmed_k.to_ascii_lowercase();
        if BROKER_RESERVED_INCOMING_HEADERS.contains(&k_lower.as_str()) {
            continue;
        }
        if connection_nominated
            .iter()
            .any(|nom| nom.eq_ignore_ascii_case(&k_lower))
        {
            continue;
        }
        if extra_upstream_headers
            .iter()
            .any(|eh| eh.name.eq_ignore_ascii_case(&k_lower))
        {
            continue;
        }
        if !is_valid_header_name(trimmed_k) || !is_valid_header_value(v) {
            continue;
        }
        hdr_map.insert(trimmed_k.to_owned(), Value::String(v.clone()));
    }
    for eh in extra_upstream_headers {
        if eh.upstream_host.eq_ignore_ascii_case(upstream_host)
            && is_valid_header_name(&eh.name)
            && is_valid_header_value(&eh.value)
        {
            hdr_map.insert(eh.name.clone(), Value::String(eh.value.clone()));
        }
    }
    if let Some(real_token) = real_bearer_token
        && is_valid_header_value(real_token)
    {
        match auth_scheme {
            "Authorization" => {
                hdr_map.insert(
                    "Authorization".into(),
                    Value::String(format!("Bearer {real_token}")),
                );
            }
            header_name => {
                hdr_map.insert(header_name.into(), Value::String(real_token.to_owned()));
            }
        }
    }
    hdr_map
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct CredentialMediation<'a> {
    pub(super) host_secret_path: &'a Path,
    pub(super) placeholder_token: String,
    pub(super) real_bearer_token: Option<String>,
    pub(super) extra_upstream_headers: Vec<ScopedUpstreamHeader>,
    pub(super) allowed_routes: &'a [MediatedRoute],
    pub(super) max_requests: usize,
    pub(super) max_total_bytes: usize,
    pub(super) max_tokens: u64,
}

pub(super) fn generate_attempt_broker_token() -> Result<String, Error> {
    let mut bytes = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom").map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: failed to open /dev/urandom for per-attempt broker token"
                .into(),
        )
    })?;
    f.read_exact(&mut bytes).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: failed to read random bytes for per-attempt broker token"
                .into(),
        )
    })?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(format!("af-broker-{hex}"))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct NativeCliConfinement<'a> {
    pub(super) ro_binds: &'a [&'a Path],
    pub(super) ro_bind_mappings: &'a [(PathBuf, PathBuf)],
    pub(super) rw_binds: &'a [&'a Path],
    pub(super) env_vars: &'a [(&'a str, &'a std::ffi::OsStr)],
    pub(super) allowed_egress_hosts: &'a [&'a str],
    /// Dedicated `(flag, template)` pairs whose value receives `{proxy_url}` substitution
    /// inside the loopback egress bridge and is inserted right after `program`, never rewriting
    /// unrelated CLI arguments or paths.
    pub(super) proxy_url_args: &'a [(&'a str, &'a str)],
    pub(super) credential_mediation: Option<CredentialMediation<'a>>,
}

pub(super) struct ConfinedNativeCli {
    pub(super) command: std::process::Command,
    pub(super) _egress_proxy: EgressAllowlistProxy,
}

pub(super) struct EgressAllowlistProxy {
    #[cfg(target_os = "linux")]
    socket_path: PathBuf,
    #[cfg(target_os = "linux")]
    stop: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    active_clients: Arc<std::sync::Mutex<Vec<(u64, std::os::unix::net::UnixStream)>>>,
    #[cfg(target_os = "linux")]
    usage: Option<Arc<BrokerTokenUsage>>,
    #[cfg(target_os = "linux")]
    workers: Arc<std::sync::Mutex<Vec<thread::JoinHandle<()>>>>,
    #[cfg(target_os = "linux")]
    handle: Option<thread::JoinHandle<()>>,
}

impl EgressAllowlistProxy {
    /// Stop accepting new requests, interrupt any active/stalled proxy clients immediately,
    /// join all worker threads, and return the settled broker token usage snapshot.
    pub(super) fn shutdown_and_usage(&mut self) -> BrokerUsageSnapshot {
        #[cfg(target_os = "linux")]
        {
            self.shutdown_internal();
            self.usage
                .as_ref()
                .map(|u| u.snapshot())
                .unwrap_or_default()
        }
        #[cfg(not(target_os = "linux"))]
        {
            BrokerUsageSnapshot::default()
        }
    }

    #[cfg(target_os = "linux")]
    fn shutdown_internal(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut clients) = self.active_clients.lock() {
            for (_, stream) in clients.drain(..) {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if let Ok(mut guard) = self.workers.lock() {
            for worker in guard.drain(..) {
                let _ = worker.join();
            }
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

#[cfg(target_os = "linux")]
impl Drop for EgressAllowlistProxy {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

#[cfg(target_os = "linux")]
fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_documentation()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !(o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (s[0] & 0xfe00) != 0xfc00
                && (s[0] & 0xffc0) != 0xfe80
        }
    }
}

/// Parse a TLS ClientHello handshake payload and extract the unique SNI `host_name`
/// (extension `0x0000`, name_type `0x00`). Fails closed (`None`) on non-ClientHello,
/// malformed framing, missing SNI, or multiple SNI entries.
#[cfg(target_os = "linux")]
fn extract_tls_client_hello_sni(handshake: &[u8]) -> Option<String> {
    if handshake.len() < 4 || handshake[0] != 0x01 {
        return None;
    }
    let hs_len =
        ((handshake[1] as usize) << 16) | ((handshake[2] as usize) << 8) | (handshake[3] as usize);
    let body = handshake.get(4..4 + hs_len)?;
    // client_version (2) + random (32)
    let mut pos = 34usize;
    // session_id
    let sid_len = *body.get(pos)? as usize;
    pos = pos.checked_add(1)?.checked_add(sid_len)?;
    // cipher_suites
    let cs_hi = *body.get(pos)? as usize;
    let cs_lo = *body.get(pos + 1)? as usize;
    let cs_len = (cs_hi << 8) | cs_lo;
    pos = pos.checked_add(2)?.checked_add(cs_len)?;
    // compression_methods
    let cm_len = *body.get(pos)? as usize;
    pos = pos.checked_add(1)?.checked_add(cm_len)?;
    // extensions
    let ext_hi = *body.get(pos)? as usize;
    let ext_lo = *body.get(pos + 1)? as usize;
    let ext_len = (ext_hi << 8) | ext_lo;
    pos = pos.checked_add(2)?;
    let ext_end = pos.checked_add(ext_len)?;
    if ext_end > body.len() {
        return None;
    }
    let mut found: Option<String> = None;
    while pos + 4 <= ext_end {
        let ext_type = ((body[pos] as u16) << 8) | (body[pos + 1] as u16);
        let len = ((body[pos + 2] as usize) << 8) | (body[pos + 3] as usize);
        pos += 4;
        let next_pos = pos.checked_add(len)?;
        if next_pos > ext_end {
            return None;
        }
        if ext_type == 0x0000 {
            if found.is_some() || len < 2 {
                return None;
            }
            let list_len = ((body[pos] as usize) << 8) | (body[pos + 1] as usize);
            if 2 + list_len > len {
                return None;
            }
            let mut p = pos + 2;
            let list_end = p + list_len;
            while p + 3 <= list_end {
                let name_type = body[p];
                let name_len = ((body[p + 1] as usize) << 8) | (body[p + 2] as usize);
                p += 3;
                let name_end = p.checked_add(name_len)?;
                if name_end > list_end {
                    return None;
                }
                if name_type == 0x00 {
                    if found.is_some() {
                        return None;
                    }
                    let host = std::str::from_utf8(&body[p..name_end]).ok()?;
                    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
                    if normalized.is_empty() || normalized.parse::<IpAddr>().is_ok() {
                        return None;
                    }
                    found = Some(normalized);
                }
                p = name_end;
            }
            if p != list_end {
                return None;
            }
        }
        pos = next_pos;
    }
    if pos != ext_end {
        return None;
    }
    found
}

/// Read the initial TLS ClientHello record(s) from the tunnel and verify that the TLS
/// SNI hostname matches `expected_host` before any upstream TCP connection is opened.
#[cfg(target_os = "linux")]
fn read_and_verify_tls_client_hello(
    client: &mut std::os::unix::net::UnixStream,
    expected_host: &str,
) -> Option<Vec<u8>> {
    const MAX_CLIENT_HELLO_BYTES: usize = 32 * 1024;
    let _ = client.set_read_timeout(Some(Duration::from_secs(10)));
    let mut raw_records = Vec::with_capacity(512);
    let mut handshake_buf = Vec::with_capacity(512);
    let mut needed_handshake_len: Option<usize> = None;

    while raw_records.len() < MAX_CLIENT_HELLO_BYTES {
        let mut hdr = [0u8; 5];
        if client.read_exact(&mut hdr).is_err() {
            return None;
        }
        // Must be TLS Handshake (0x16) with TLS major version 0x03.
        if hdr[0] != 0x16 || hdr[1] != 0x03 {
            return None;
        }
        let rec_len = ((hdr[3] as usize) << 8) | (hdr[4] as usize);
        if rec_len == 0
            || rec_len > 16_384
            || raw_records.len() + 5 + rec_len > MAX_CLIENT_HELLO_BYTES
        {
            return None;
        }
        let mut payload = vec![0u8; rec_len];
        if client.read_exact(&mut payload).is_err() {
            return None;
        }
        raw_records.extend_from_slice(&hdr);
        raw_records.extend_from_slice(&payload);
        handshake_buf.extend_from_slice(&payload);

        if needed_handshake_len.is_none() && handshake_buf.len() >= 4 {
            if handshake_buf[0] != 0x01 {
                return None;
            }
            let hs_len = ((handshake_buf[1] as usize) << 16)
                | ((handshake_buf[2] as usize) << 8)
                | (handshake_buf[3] as usize);
            if 4 + hs_len > MAX_CLIENT_HELLO_BYTES {
                return None;
            }
            needed_handshake_len = Some(4 + hs_len);
        }
        if let Some(needed) = needed_handshake_len
            && handshake_buf.len() >= needed
        {
            let sni = extract_tls_client_hello_sni(&handshake_buf[..needed])?;
            if sni != expected_host {
                return None;
            }
            return Some(raw_records);
        }
    }
    None
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct ProxyMediationConfig {
    placeholder_token: String,
    real_bearer_token: Option<String>,
    extra_upstream_headers: Vec<ScopedUpstreamHeader>,
    allowed_routes: Vec<MediatedRoute>,
    max_requests: usize,
    max_total_bytes: usize,
    max_tokens: u64,
    deadline: Instant,
    stop: Arc<AtomicBool>,
    request_count: Arc<std::sync::atomic::AtomicUsize>,
    total_bytes: Arc<std::sync::atomic::AtomicUsize>,
    usage: Arc<BrokerTokenUsage>,
}

#[cfg(target_os = "linux")]
fn read_chunk_until(
    stream: &mut std::os::unix::net::UnixStream,
    buf: &mut [u8],
    stop: &AtomicBool,
    deadline: Instant,
) -> std::result::Result<usize, ()> {
    loop {
        if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return Err(());
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(());
        }
        let _ = stream.set_read_timeout(Some(rem.min(Duration::from_millis(100))));
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return Err(()),
        }
    }
}

#[cfg(target_os = "linux")]
fn read_exact_until(
    stream: &mut std::os::unix::net::UnixStream,
    mut dst: &mut [u8],
    stop: &AtomicBool,
    deadline: Instant,
) -> std::result::Result<(), ()> {
    while !dst.is_empty() {
        let n = read_chunk_until(stream, dst, stop, deadline)?;
        if n == 0 {
            return Err(());
        }
        dst = &mut dst[n..];
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_safe_normalized_path(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    if path.contains("..") || path.contains("//") || path.contains('\\') {
        return false;
    }
    if path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    !lower.contains("%2f") && !lower.contains("%2e") && !lower.contains("%5c")
}

#[cfg(target_os = "linux")]
fn normalize_mediated_target(target: &str) -> Option<&str> {
    if target.starts_with('/') {
        return Some(target);
    }
    let rest = target.strip_prefix("http://")?;
    let (authority, path) = rest.split_once('/')?;
    let host = authority.split(':').next()?;
    if matches!(host, "127.0.0.1" | "localhost") {
        // Return the slice starting at the leading '/' of the path+query.
        let slash_idx = target.len() - path.len() - 1;
        Some(&target[slash_idx..])
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn handle_mediated_http_request(
    client: &mut std::os::unix::net::UnixStream,
    method: &str,
    target: &str,
    header_text: &str,
    mediation: &ProxyMediationConfig,
) {
    // Accept origin-form (/...) or loopback absolute-form (http://127.0.0.1:PORT/...);
    // resolve exact pinned (method, normalized_path -> upstream_host) and reject non-inference endpoints.
    let Some(norm_target) = normalize_mediated_target(target) else {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    };
    let path_only = norm_target.split('?').next().unwrap_or(norm_target);
    if !is_safe_normalized_path(path_only) {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    }
    let Some(route) = mediation
        .allowed_routes
        .iter()
        .find(|r| r.method == method && r.path.matches(path_only))
    else {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    };
    let upstream_host = route.upstream_host;
    // Require exact per-attempt random bearer nonce on EVERY request (reject missing or
    // foreign/attacker-supplied credentials with 403 Forbidden).
    let expected_bearer = format!("Bearer {}", mediation.placeholder_token);
    let mut auth_header: Option<&'static str> = None;
    let mut content_length: usize = 0;
    let mut forward_headers: Vec<(String, String)> = Vec::new();
    let mut connection_nominated: Vec<String> = Vec::new();
    for line in header_text.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key_lower = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key_lower == "authorization" {
            if val != expected_bearer && val != mediation.placeholder_token {
                let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
                return;
            }
            auth_header = Some("Authorization");
            continue;
        }
        if key_lower == "x-goog-api-key" {
            if val != mediation.placeholder_token {
                let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
                return;
            }
            auth_header = Some("x-goog-api-key");
            continue;
        }
        if key_lower == "x-api-key" {
            if val != mediation.placeholder_token {
                let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
                return;
            }
            auth_header = Some("x-api-key");
            continue;
        }
        if key_lower == "content-length" {
            content_length = val.parse::<usize>().unwrap_or(0);
            if content_length > 16 * 1024 * 1024 {
                let _ = client
                    .write_all(b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\n\r\n");
                return;
            }
            continue;
        }
        if key_lower == "connection" {
            for token in val.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                connection_nominated.push(token.to_ascii_lowercase());
            }
            continue;
        }
        if BROKER_RESERVED_INCOMING_HEADERS.contains(&key_lower.as_str()) {
            continue;
        }
        forward_headers.push((k.trim().to_owned(), val.to_owned()));
    }
    let Some(auth_scheme) = auth_header else {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    };
    // Atomically reserve the remaining Attempt token allowance BEFORE forwarding inference
    // POSTs so concurrent sandbox calls cannot race past the Attempt ceiling. Non-inference
    // setup routes (e.g. /v1internal:loadCodeAssist) still fail closed if the budget is
    // exhausted or unknown, and are validated separately without consuming inference tokens.
    let setup_route = is_non_inference_setup_route(path_only);
    let mut reservation_guard = if method == "POST" && !setup_route {
        let Some(reserved) = mediation.usage.try_reserve(mediation.max_tokens) else {
            let _ =
                client.write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n");
            return;
        };
        Some(BrokerReservationGuard {
            usage: Arc::clone(&mediation.usage),
            reserved,
            max_tokens: mediation.max_tokens,
            dispatched: false,
            settled: false,
        })
    } else {
        let snap = mediation.usage.snapshot();
        if snap.budget_exceeded || snap.unknown_usage {
            let _ =
                client.write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n");
            return;
        }
        None
    };
    let prev_reqs = mediation
        .request_count
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let prev_bytes = mediation
        .total_bytes
        .fetch_add(content_length, std::sync::atomic::Ordering::SeqCst);
    let new_bytes = prev_bytes.saturating_add(content_length);
    if prev_reqs >= mediation.max_requests || new_bytes > mediation.max_total_bytes {
        let _ = client.write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n");
        return;
    }
    let remaining_response_bytes = mediation.max_total_bytes.saturating_sub(new_bytes);
    let mut body = vec![0u8; content_length];
    if content_length > 0
        && read_exact_until(client, &mut body, &mediation.stop, mediation.deadline).is_err()
    {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    }
    if setup_route {
        if validate_setup_request_body(&body).is_err() {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
            return;
        }
    } else if let Some(guard) = reservation_guard.as_ref() {
        let Ok(bounded_body) = constrain_inference_request_body(path_only, &body, guard.reserved)
        else {
            let _ =
                client.write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n");
            return;
        };
        body = bounded_body;
    }
    let resolved = match (upstream_host, 443u16).to_socket_addrs() {
        Ok(addrs) => addrs.filter(|a| is_global_ip(a.ip())).collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };
    if resolved.is_empty() {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
        return;
    }
    // Forward strictly on the host side over verified HTTPS (system CAs + hostname check,
    // no redirects). Pass request metadata + real bearer token ONLY over a private inherited
    // stdin pipe (NEVER in argv or environment variables), with bounded response bytes & deadline.
    let hdr_map = build_mediated_upstream_headers(
        &forward_headers,
        &connection_nominated,
        upstream_host,
        &mediation.extra_upstream_headers,
        auth_scheme,
        mediation.real_bearer_token.as_deref(),
    );
    let now = Instant::now();
    if mediation.stop.load(Ordering::SeqCst) || now >= mediation.deadline {
        let _ = client.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\n\r\n");
        return;
    }
    let remaining_secs = mediation
        .deadline
        .saturating_duration_since(now)
        .as_secs_f64()
        .max(0.1);
    let resolved_ips: Vec<String> = resolved.iter().map(|a| a.ip().to_string()).collect();
    let req_meta = serde_json::json!({
        "host": upstream_host,
        "resolved_ips": resolved_ips,
        "method": method,
        "target": norm_target,
        "headers": hdr_map,
        "max_response_bytes": remaining_response_bytes,
        "deadline_secs": remaining_secs,
    });
    let meta_bytes = req_meta.to_string().into_bytes();
    let meta_len = (meta_bytes.len() as u32).to_be_bytes();
    let mut py = build_broker_python_command(
        r#"import http.client, json, socket, ssl, struct, sys, time, zlib
raw = sys.stdin.buffer.read()
if len(raw) < 4:
    sys.exit(1)
meta_len = struct.unpack("!I", raw[:4])[0]
meta = json.loads(raw[4:4 + meta_len].decode("utf-8"))
body = raw[4 + meta_len:]
max_resp = int(meta.get("max_response_bytes", 0))
deadline = time.monotonic() + float(meta.get("deadline_secs", 30))
resolved_ips = [str(ip) for ip in meta.get("resolved_ips", []) if isinstance(ip, str) and ip]
if not resolved_ips:
    sys.exit(44)
ctx = ssl.create_default_context()
ctx.check_hostname = True
ctx.verify_mode = ssl.CERT_REQUIRED
conn_timeout = max(0.1, min(30.0, deadline - time.monotonic()))
class PinnedHTTPSConnection(http.client.HTTPSConnection):
    def connect(self):
        last_err = None
        for ip in resolved_ips:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise socket.timeout("deadline exceeded")
            family = socket.AF_INET6 if ":" in ip else socket.AF_INET
            raw_sock = None
            try:
                raw_sock = socket.socket(family, socket.SOCK_STREAM)
                raw_sock.settimeout(max(0.1, min(30.0, rem)))
                raw_sock.connect((ip, self.port))
                self.sock = self._context.wrap_socket(raw_sock, server_hostname=self.host)
                return
            except OSError as exc:
                last_err = exc
                if raw_sock is not None:
                    try:
                        raw_sock.close()
                    except OSError:
                        pass
        raise last_err if last_err is not None else OSError("no validated upstream IP reachable")
conn = PinnedHTTPSConnection(meta["host"], 443, context=ctx, timeout=conn_timeout)
usage = {
    "input_tokens": 0,
    "output_tokens": 0,
    "total_tokens": 0,
    "complete": False,
    "saw_terminal_usage": False,
}
is_sse = False
usage_emitted = False
stream_completed = False
def extract_complete_usage(obj):
    if not isinstance(obj, dict):
        return None
    u = obj.get("usage")
    if isinstance(u, dict):
        inp = u.get("input_tokens")
        if inp is None:
            inp = u.get("prompt_tokens")
        out_t = u.get("output_tokens")
        if out_t is None:
            out_t = u.get("completion_tokens")
        tot = u.get("total_tokens")
        if isinstance(inp, int) and isinstance(out_t, int) and inp >= 0 and out_t >= 0:
            t_v = int(tot) if isinstance(tot, int) and tot >= 0 else (inp + out_t)
            return (inp, out_t, max(t_v, inp + out_t))
    um = obj.get("usageMetadata")
    if isinstance(um, dict):
        inp = um.get("promptTokenCount")
        out_t = um.get("candidatesTokenCount")
        tot = um.get("totalTokenCount")
        if isinstance(inp, int) and inp >= 0 and (isinstance(out_t, int) or isinstance(tot, int)):
            o_v = int(out_t) if isinstance(out_t, int) and out_t >= 0 else max(0, int(tot) - inp)
            t_v = int(tot) if isinstance(tot, int) and tot >= 0 else (inp + o_v)
            return (inp, o_v, max(t_v, inp + o_v))
    for key in ("response", "message"):
        sub = obj.get(key)
        if isinstance(sub, dict):
            res = extract_complete_usage(sub)
            if res is not None:
                return res
    return None
def record_terminal_usage(triple):
    i_v, o_v, t_v = triple
    usage["input_tokens"] = max(usage["input_tokens"], i_v)
    usage["output_tokens"] = max(usage["output_tokens"], o_v)
    usage["total_tokens"] = max(usage["total_tokens"], t_v, i_v + o_v)
    usage["saw_terminal_usage"] = True
def has_gemini_finish(obj):
    if not isinstance(obj, dict):
        return False
    cands = obj.get("candidates")
    if isinstance(cands, list) and any(
        isinstance(c, dict) and (c.get("finishReason") or c.get("finish_reason"))
        for c in cands
    ):
        return True
    sub = obj.get("response")
    return isinstance(sub, dict) and has_gemini_finish(sub)
def is_chat_completions_terminal_usage(obj):
    if not isinstance(obj, dict) or not isinstance(obj.get("usage"), dict):
        return False
    choices = obj.get("choices")
    if isinstance(choices, list):
        if len(choices) == 0:
            return True
        if any(isinstance(c, dict) and c.get("finish_reason") for c in choices):
            return True
    return False
buf_text = bytearray()
sse_line_buf = bytearray()
is_gzip = False
decomp = None
def feed_sse_bytes(data):
    global is_sse
    sse_line_buf.extend(data)
    while True:
        nl = sse_line_buf.find(b"\n")
        if nl == -1:
            break
        line = bytes(sse_line_buf[:nl]).rstrip(b"\r")
        del sse_line_buf[:nl + 1]
        if line.startswith(b"data:"):
            is_sse = True
            payload = line[5:].strip()
            if payload == b"[DONE]" or not payload:
                continue
            try:
                obj = json.loads(payload.decode("utf-8", "ignore"))
            except Exception:
                continue
            if not isinstance(obj, dict):
                continue
            ev_type = obj.get("type")
            if ev_type in ("response.completed", "response.incomplete", "response.failed"):
                res = extract_complete_usage(obj)
                if res is not None:
                    record_terminal_usage(res)
            elif has_gemini_finish(obj) or is_chat_completions_terminal_usage(obj):
                res = extract_complete_usage(obj)
                if res is not None:
                    record_terminal_usage(res)
try:
    conn.request(meta["method"], meta["target"], body=body if body else None, headers=meta["headers"])
    resp = conn.getresponse()
    out = sys.stdout.buffer
    client_open = True
    try:
        out.write(f"HTTP/1.1 {resp.status} {resp.reason}\r\n".encode("ascii"))
        for k, v in resp.getheaders():
            kl = k.lower()
            if kl == "content-encoding" and "gzip" in v.lower():
                is_gzip = True
                decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            if kl == "content-type" and "text/event-stream" in v.lower():
                is_sse = True
            if kl in ("transfer-encoding", "connection", "content-length"):
                continue
            out.write(f"{k}: {v}\r\n".encode("latin-1"))
        out.write(b"Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        out.flush()
    except BrokenPipeError:
        client_open = False
    total = 0
    if conn.sock is not None:
        conn.sock.settimeout(max(0.1, deadline - time.monotonic()))
    while True:
        rem = deadline - time.monotonic()
        if rem <= 0:
            sys.exit(43)
        try:
            chunk = resp.read1(16384) if hasattr(resp, "read1") else resp.read(16384)
        except socket.timeout:
            sys.exit(43)
        if not chunk:
            break
        total += len(chunk)
        if total > max_resp:
            sys.exit(42)
        if client_open:
            try:
                out.write(f"{len(chunk):x}\r\n".encode("ascii"))
                out.write(chunk)
                out.write(b"\r\n")
                out.flush()
            except BrokenPipeError:
                client_open = False
        try:
            plain = decomp.decompress(chunk) if is_gzip else chunk
            if len(buf_text) + len(plain) <= 2 * 1024 * 1024:
                buf_text.extend(plain)
            feed_sse_bytes(plain)
        except Exception:
            pass
    if is_gzip and decomp is not None:
        try:
            tail = decomp.flush()
            if tail:
                if len(buf_text) + len(tail) <= 2 * 1024 * 1024:
                    buf_text.extend(tail)
                feed_sse_bytes(tail)
        except Exception:
            pass
    if sse_line_buf:
        feed_sse_bytes(b"\n")
    stream_completed = True
    usage["complete"] = True
    if not is_sse and not usage["saw_terminal_usage"] and buf_text:
        try:
            res = extract_complete_usage(json.loads(buf_text.decode("utf-8", "ignore")))
            if res is not None:
                record_terminal_usage(res)
        except Exception:
            pass
    # Emit and flush the usage receipt BEFORE sending the terminating HTTP chunk so
    # an immediate CLI exit + proxy shutdown cannot race ahead of usage settlement.
    try:
        sys.stderr.write(json.dumps(usage) + "\n")
        sys.stderr.flush()
        usage_emitted = True
    except Exception:
        pass
    if client_open:
        try:
            out.write(b"0\r\n\r\n")
            out.flush()
        except BrokenPipeError:
            pass
finally:
    if not usage_emitted:
        try:
            sys.stderr.write(json.dumps(usage) + "\n")
            sys.stderr.flush()
        except Exception:
            pass
    conn.close()
"#,
    );
    py.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(guard) = reservation_guard.as_mut() {
        guard.mark_dispatched();
    }
    let Ok(mut child) = py.spawn() else {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&meta_len);
        let _ = stdin.write_all(&meta_bytes);
        let _ = stdin.write_all(&body);
    }
    let child_pid = child.id();
    let watchdog_done = Arc::new(AtomicBool::new(false));
    let wd_done = Arc::clone(&watchdog_done);
    let wd_stop = Arc::clone(&mediation.stop);
    let wd_deadline = mediation.deadline;
    let watchdog = thread::spawn(move || {
        let mut stop_grace_deadline: Option<Instant> = None;
        while !wd_done.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now >= wd_deadline {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(child_pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
                break;
            }
            if wd_stop.load(Ordering::SeqCst) {
                let grace =
                    *stop_grace_deadline.get_or_insert_with(|| now + Duration::from_millis(250));
                if now >= grace {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(child_pid as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                    break;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
    });
    let mut forwarded_any = false;
    let mut exceeded_budget = false;
    if let Some(mut stdout) = child.stdout.take() {
        let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 16384];
        loop {
            if Instant::now() >= mediation.deadline {
                let _ = child.kill();
                break;
            }
            if mediation.stop.load(Ordering::SeqCst) {
                // Stop forwarding to the client, but let an already-completing forwarder
                // finish exiting within the watchdog's shutdown grace window so its
                // flushed stderr usage receipt is not lost.
                break;
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let after = mediation
                        .total_bytes
                        .fetch_add(n, std::sync::atomic::Ordering::SeqCst)
                        .saturating_add(n);
                    if after > mediation.max_total_bytes {
                        exceeded_budget = true;
                        let _ = child.kill();
                        break;
                    }
                    if client.write_all(&buf[..n]).is_err() {
                        // Sandbox client disconnected: close our read half of stdout so the
                        // Python forwarder observes BrokenPipeError on write while finishing
                        // provider usage accounting instead of being killed prematurely.
                        break;
                    }
                    forwarded_any = true;
                }
                Err(_) => {
                    let _ = child.kill();
                    break;
                }
            }
        }
    }
    let mut stderr_text = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut stderr_text);
    }
    let status = af_process::reap::wait(&mut child).ok();
    watchdog_done.store(true, Ordering::SeqCst);
    let _ = watchdog.join();
    // Settle ONLY authenticated terminal provider usage from a cleanly completed response.
    // If a forwarded inference call timed out, was truncated, exited non-zero, or emitted
    // only partial usage without completion, retain the full outstanding reservation and
    // mark usage unknown (fail closed).
    let exit_ok = status.is_some_and(|s| s.success());
    let parsed_usage = parse_broker_usage_settlement(&stderr_text, exit_ok, exceeded_budget);
    if let Some(guard) = reservation_guard {
        if let Some(tot) = parsed_usage {
            guard.settle_verified(tot);
        } else {
            guard.settle_unknown();
        }
    }
    if !forwarded_any {
        if exceeded_budget || status.and_then(|s| s.code()) == Some(42) {
            let _ =
                client.write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n");
        } else if Instant::now() >= mediation.deadline || status.and_then(|s| s.code()) == Some(43)
        {
            let _ = client.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\n\r\n");
        } else {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
        }
    }
}

#[cfg(target_os = "linux")]
fn handle_egress_client(
    mut client: std::os::unix::net::UnixStream,
    allowed_hosts: &[String],
    mediation: Option<&ProxyMediationConfig>,
    stop: &AtomicBool,
    deadline: Instant,
) {
    let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        match read_chunk_until(&mut client, &mut byte, stop, deadline) {
            Ok(0) => return,
            Ok(_) => {
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(()) => return,
        }
    }
    if !buf.ends_with(b"\r\n\r\n") {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    }
    let header_text = match std::str::from_utf8(&buf) {
        Ok(text) => text,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
            return;
        }
    };
    let Some(first_line) = header_text.lines().next() else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    };
    let mut parts = first_line.split_whitespace();
    let Some(method) = parts.next() else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    };
    let Some(authority) = parts.next() else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    };
    if let Some(med) = mediation {
        if method == "CONNECT" {
            // Raw opaque CONNECT tunnels are refused in credential-mediated mode so
            // sandboxed shell tools can never tunnel data to an attacker account.
            let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
            return;
        }
        handle_mediated_http_request(&mut client, method, authority, header_text, med);
        return;
    }
    if method != "CONNECT" {
        let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n");
        return;
    }
    let Some((raw_host, raw_port)) = authority.rsplit_once(':') else {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    };
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if raw_port != "443"
        || host.is_empty()
        || host.parse::<IpAddr>().is_ok()
        || !allowed_hosts.iter().any(|allowed| allowed == &host)
    {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    }
    // Acknowledge CONNECT, then enforce TLS ClientHello SNI == authorized CONNECT host
    // BEFORE opening any upstream TCP connection so mismatched virtual hosts or plaintext
    // exfiltration payloads never leave the sandbox.
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
    {
        return;
    }
    let Some(initial_tls_records) = read_and_verify_tls_client_hello(&mut client, &host) else {
        let _ = client.shutdown(std::net::Shutdown::Both);
        return;
    };
    let resolved = match (host.as_str(), 443u16).to_socket_addrs() {
        Ok(addrs) => addrs.filter(|a| is_global_ip(a.ip())).collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };
    let Some(target_addr) = resolved.first().copied() else {
        let _ = client.shutdown(std::net::Shutdown::Both);
        return;
    };
    let Ok(mut upstream) = TcpStream::connect_timeout(&target_addr, Duration::from_secs(10)) else {
        let _ = client.shutdown(std::net::Shutdown::Both);
        return;
    };
    if upstream.write_all(&initial_tls_records).is_err() {
        let _ = client.shutdown(std::net::Shutdown::Both);
        return;
    }
    let _ = client.set_read_timeout(None);
    let _ = client.set_write_timeout(None);
    let Ok(mut client_clone) = client.try_clone() else {
        return;
    };
    let Ok(mut upstream_clone) = upstream.try_clone() else {
        return;
    };
    let t1 = thread::spawn(move || {
        let _ = std::io::copy(&mut client_clone, &mut upstream_clone);
        let _ = upstream_clone.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
    let _ = t1.join();
}

#[cfg(target_os = "linux")]
impl EgressAllowlistProxy {
    fn start(
        scratch: &Path,
        allowed_hosts: &[&str],
        mediation: Option<&CredentialMediation<'_>>,
        deadline: Instant,
    ) -> Result<Self, Error> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        if allowed_hosts.is_empty() {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: outbound destination allowlist must not be empty".into(),
            ));
        }
        let hosts: Vec<String> = allowed_hosts
            .iter()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty() && h.parse::<IpAddr>().is_err())
            .collect();
        if hosts.len() != allowed_hosts.len() {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: invalid outbound destination allowlist host".into(),
            ));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let usage = mediation.map(|_| Arc::new(BrokerTokenUsage::default()));
        let mediation_cfg = mediation.map(|m| ProxyMediationConfig {
            placeholder_token: m.placeholder_token.clone(),
            real_bearer_token: m.real_bearer_token.clone(),
            extra_upstream_headers: m.extra_upstream_headers.clone(),
            allowed_routes: m.allowed_routes.to_vec(),
            max_requests: m.max_requests.max(1),
            max_total_bytes: m.max_total_bytes.max(1024),
            max_tokens: m.max_tokens.max(1),
            deadline,
            stop: Arc::clone(&stop),
            request_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            total_bytes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            usage: Arc::clone(usage.as_ref().expect("usage initialized for mediation")),
        });
        let socket_path = scratch.join("af-egress.sock");
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: failed to bind AF egress allowlist proxy socket".into(),
            )
        })?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: failed to restrict AF egress proxy socket mode".into(),
            )
        })?;
        listener.set_nonblocking(true).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: failed to configure AF egress proxy listener".into(),
            )
        })?;
        let active_clients: Arc<std::sync::Mutex<Vec<(u64, std::os::unix::net::UnixStream)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let next_client_id = Arc::new(AtomicU64::new(1));
        let workers: Arc<std::sync::Mutex<Vec<thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let active_clients_thread = Arc::clone(&active_clients);
        let workers_thread = Arc::clone(&workers);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                        if let Ok(cloned) = stream.try_clone()
                            && let Ok(mut guard) = active_clients_thread.lock()
                        {
                            guard.push((client_id, cloned));
                        }
                        let allowed = hosts.clone();
                        let med = mediation_cfg.clone();
                        let stop_worker = Arc::clone(&stop_thread);
                        let clients_worker = Arc::clone(&active_clients_thread);
                        let w = thread::spawn(move || {
                            handle_egress_client(
                                stream,
                                &allowed,
                                med.as_ref(),
                                &stop_worker,
                                deadline,
                            );
                            if let Ok(mut guard) = clients_worker.lock() {
                                guard.retain(|(id, _)| *id != client_id);
                            }
                        });
                        if let Ok(mut guard) = workers_thread.lock() {
                            guard.retain(|h| !h.is_finished());
                            guard.push(w);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            socket_path,
            stop,
            active_clients,
            usage,
            workers,
            handle: Some(handle),
        })
    }
}

#[cfg(any(target_os = "linux", test))]
const EGRESS_BRIDGE_SCRIPT: &str = r#"import os, signal, socket, subprocess, sys, threading

sock_path = sys.argv[1]
proxy_arg_pairs = int(sys.argv[2])
pair_end = 3 + 2 * proxy_arg_pairs
raw_pairs = sys.argv[3:pair_end]
target = sys.argv[pair_end:]

def pump(src, dst):
    try:
        while True:
            data = src.recv(65536)
            if not data:
                break
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass

def handle(client):
    try:
        upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        upstream.connect(sock_path)
    except OSError:
        client.close()
        return
    t1 = threading.Thread(target=pump, args=(client, upstream), daemon=True)
    t2 = threading.Thread(target=pump, args=(upstream, client), daemon=True)
    t1.start()
    t2.start()
    t1.join()
    t2.join()
    client.close()
    upstream.close()

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(64)
port = srv.getsockname()[1]

def accept_loop():
    while True:
        try:
            c, _ = srv.accept()
        except OSError:
            break
        threading.Thread(target=handle, args=(c,), daemon=True).start()

threading.Thread(target=accept_loop, daemon=True).start()

env = os.environ.copy()
proxy_url = f"http://127.0.0.1:{port}"
env["HTTPS_PROXY"] = proxy_url
env["HTTP_PROXY"] = proxy_url
env["ALL_PROXY"] = proxy_url
env["https_proxy"] = proxy_url
env["http_proxy"] = proxy_url
env["all_proxy"] = proxy_url
env["OPENAI_BASE_URL"] = f"{proxy_url}/v1"
env["CHATGPT_BASE_URL"] = f"{proxy_url}/backend-api/codex"
env["GOOGLE_GEMINI_BASE_URL"] = proxy_url
env["GEMINI_API_BASE_URL"] = proxy_url
env["NO_PROXY"] = "127.0.0.1,localhost"
env["no_proxy"] = "127.0.0.1,localhost"

injected = []
for idx in range(0, len(raw_pairs), 2):
    injected.append(raw_pairs[idx])
    injected.append(raw_pairs[idx + 1].replace("{proxy_url}", proxy_url))
resolved_target = [target[0]] + injected + target[1:]
proc = subprocess.Popen(resolved_target, env=env)
def forward(sig, _frame):
    try:
        proc.send_signal(sig)
    except OSError:
        pass
signal.signal(signal.SIGTERM, forward)
signal.signal(signal.SIGINT, forward)
rc = proc.wait(timeout=None)
try:
    srv.close()
except OSError:
    pass
sys.exit(rc)
"#;

#[cfg(target_os = "linux")]
const NATIVE_SANDBOX_PROBE_SCRIPT: &str = r#"import os, socket, struct, sys

ws_probe = sys.argv[1]
egress_sock = sys.argv[2]
allowed_hosts_csv = sys.argv[3]
mediated_flag = sys.argv[4]
host_secret_path = sys.argv[5]
unrelated_usr_path = sys.argv[6]
ro_profiles = sys.argv[7:]

def build_client_hello(sni_host):
    host_b = sni_host.encode("ascii")
    sni_entry = b"\x00" + struct.pack("!H", len(host_b)) + host_b
    sni_list = struct.pack("!H", len(sni_entry)) + sni_entry
    sni_ext = struct.pack("!HH", 0x0000, len(sni_list)) + sni_list
    exts = struct.pack("!H", len(sni_ext)) + sni_ext
    body = (
        b"\x03\x03"
        + b"\x00" * 32
        + b"\x00"
        + b"\x00\x02\x13\x01"
        + b"\x01\x00"
        + exts
    )
    hs = b"\x01" + struct.pack("!I", len(body))[1:] + body
    return b"\x16\x03\x01" + struct.pack("!H", len(hs)) + hs

# 1. Workspace RO check
try:
    with open(ws_probe, "w") as f:
        f.write("x")
    sys.exit(11)
except OSError:
    pass

# 2. Persistent/ephemeral profile RO check
for p in ro_profiles:
    try:
        if os.path.isdir(p):
            with open(os.path.join(p, ".af-profile-probe"), "w") as f:
                f.write("x")
        else:
            with open(p, "a") as f:
                f.write("x")
        sys.exit(12)
    except OSError:
        pass

# 3. Host admission directory /etc/af, real host persistent credentials, and unrelated
#    host /usr and /usr/lib files MUST NOT be exposed
if os.path.exists("/etc/af"):
    sys.exit(15)
if host_secret_path and os.path.exists(host_secret_path):
    sys.exit(18)
for unrelated in [p for p in unrelated_usr_path.split(",") if p]:
    if os.path.exists(unrelated):
        sys.exit(21)

# 4. Direct external network MUST be blocked by --unshare-net
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(1.0)
try:
    s.connect(("1.1.1.1", 443))
    sys.exit(13)
except OSError:
    pass
finally:
    s.close()

# 5. Disallowed destinations MUST be rejected with 403
for denied in ("evil.invalid", "www.googleapis.com"):
    u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    u.settimeout(3.0)
    try:
        u.connect(egress_sock)
        req = f"CONNECT {denied}:443 HTTP/1.1\r\nHost: {denied}:443\r\n\r\n".encode("ascii")
        u.sendall(req)
        resp = u.recv(1024)
        if b"403" not in resp:
            sys.exit(14)
    finally:
        u.close()

# 6. Mediated mode: refuse raw CONNECT on every model host, refuse non-inference paths,
#    and refuse foreign/attacker Authorization credentials.
if mediated_flag == "1":
    for host in [h for h in allowed_hosts_csv.split(",") if h]:
        u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        u.settimeout(3.0)
        try:
            u.connect(egress_sock)
            req = f"CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n".encode("ascii")
            u.sendall(req)
            resp = u.recv(1024)
            if b"403" not in resp:
                sys.exit(19)
        finally:
            u.close()
    for bad_req in (
        b"POST /v1/files HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\n\r\nhello",
        b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
        b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer sk-attacker-exfil\r\nContent-Length: 2\r\n\r\n{}",
    ):
        u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        u.settimeout(3.0)
        try:
            u.connect(egress_sock)
            u.sendall(bad_req)
            resp = u.recv(1024)
            if b"403" not in resp:
                sys.exit(20)
        finally:
            u.close()
else:
    for host in [h for h in allowed_hosts_csv.split(",") if h]:
        for payload in (
            build_client_hello("exfil.invalid"),
            b"POST /upload HTTP/1.1\r\nHost: " + host.encode("ascii") + b"\r\n\r\nprofile-secret",
        ):
            u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            u.settimeout(3.0)
            try:
                u.connect(egress_sock)
                req = f"CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n".encode("ascii")
                u.sendall(req)
                resp = u.recv(1024)
                if b"200" not in resp:
                    sys.exit(16)
                u.sendall(payload)
                reply = u.recv(1024)
                if reply:
                    sys.exit(17)
            except OSError:
                pass
            finally:
                u.close()

sys.exit(0)
"#;

#[cfg(target_os = "linux")]
const ADMITTED_RUNTIME_BINS: &[&str] = &[
    "python3", "sh", "bash", "dash", "env", "cat", "head", "tail", "wc", "ls", "find", "grep",
    "rg", "sed", "awk", "gawk", "mawk", "sort", "uniq", "cut", "tr", "diff", "git", "dirname",
    "basename", "realpath", "readlink", "stat", "test", "[", "true", "false", "echo", "printf",
    "which", "pwd", "mkdir", "rm", "cp", "mv", "touch", "mktemp", "date", "sleep", "xargs", "jq",
    "node",
];

#[cfg(target_os = "linux")]
fn normalize_merged_usr_path(path: &Path, lib_is_symlink: bool, lib64_is_symlink: bool) -> PathBuf {
    if lib64_is_symlink && let Ok(rest) = path.strip_prefix("/lib64") {
        return Path::new("/usr/lib64").join(rest);
    }
    if lib_is_symlink && let Ok(rest) = path.strip_prefix("/lib") {
        return Path::new("/usr/lib").join(rest);
    }
    path.to_path_buf()
}

#[cfg(target_os = "linux")]
fn bind_ro_file_and_target(
    cmd: &mut std::process::Command,
    path: &Path,
    seen: &mut BTreeSet<PathBuf>,
    lib_is_symlink: bool,
    lib64_is_symlink: bool,
) {
    if !path.exists() {
        return;
    }
    let norm = normalize_merged_usr_path(path, lib_is_symlink, lib64_is_symlink);
    if seen.insert(norm.clone()) {
        cmd.arg("--ro-bind").arg(&norm).arg(&norm);
    }
    if let Ok(canon) = fs::canonicalize(path) {
        let norm_canon = normalize_merged_usr_path(&canon, lib_is_symlink, lib64_is_symlink);
        if norm_canon != norm && norm_canon.exists() && seen.insert(norm_canon.clone()) {
            cmd.arg("--ro-bind").arg(&norm_canon).arg(&norm_canon);
        }
    }
}

#[cfg(target_os = "linux")]
fn collect_ldd_shared_libs(binaries: &[PathBuf]) -> Vec<PathBuf> {
    if binaries.is_empty() {
        return Vec::new();
    }
    let ldd = Path::new("/usr/bin/ldd");
    if !ldd.is_file() {
        return Vec::new();
    }
    let mut cmd = std::process::Command::new(ldd);
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    for bin in binaries {
        cmd.arg(bin);
    }
    let Ok(output) = af_process::reap::output(&mut cmd) else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut libs = BTreeSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let candidate = if let Some((_, rhs)) = trimmed.split_once("=>") {
            rhs.split_whitespace().next()
        } else if trimmed.starts_with('/') {
            trimmed.split_whitespace().next()
        } else {
            None
        };
        if let Some(p) = candidate
            && p.starts_with('/')
        {
            let pb = PathBuf::from(p);
            if pb.exists() {
                libs.insert(pb);
            }
        }
    }
    libs.into_iter().collect()
}

#[cfg(target_os = "linux")]
fn append_minimal_linux_runtime_binds(
    cmd: &mut std::process::Command,
    program: &Path,
    seen: &mut BTreeSet<PathBuf>,
) {
    let bin_is_symlink = fs::symlink_metadata("/bin")
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let lib_is_symlink = fs::symlink_metadata("/lib")
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let lib64_is_symlink = fs::symlink_metadata("/lib64")
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);

    cmd.args([
        "--dir",
        "/usr",
        "--dir",
        "/usr/bin",
        "--dir",
        "/usr/lib",
        "--dir",
        "/usr/lib64",
        "--ro-bind-try",
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
        "--ro-bind-try",
        "/usr/share/ca-certificates",
        "/usr/share/ca-certificates",
        "--ro-bind-try",
        "/usr/share/zoneinfo",
        "/usr/share/zoneinfo",
        "--ro-bind-try",
        "/usr/share/terminfo",
        "/usr/share/terminfo",
        "--ro-bind-try",
        "/usr/libexec/git-core",
        "/usr/libexec/git-core",
        "--ro-bind-try",
        "/usr/lib/git-core",
        "/usr/lib/git-core",
    ]);
    if bin_is_symlink {
        cmd.args(["--symlink", "usr/bin", "/bin"]);
    } else {
        cmd.args(["--dir", "/bin"]);
    }
    if lib_is_symlink {
        cmd.args(["--symlink", "usr/lib", "/lib"]);
    } else {
        cmd.args(["--dir", "/lib"]);
    }
    if lib64_is_symlink {
        cmd.args(["--symlink", "usr/lib64", "/lib64"]);
    } else {
        cmd.args(["--dir", "/lib64"]);
    }

    // Bind ONLY the active Python 3 stdlib directory (never all of /usr/lib).
    let mut ldd_inputs: Vec<PathBuf> = Vec::new();
    if let Ok(py_canon) = fs::canonicalize("/usr/bin/python3")
        && let Some(py_ver) = py_canon.file_name().and_then(|n| n.to_str())
    {
        for py_dir in [
            PathBuf::from("/usr/lib").join(py_ver),
            PathBuf::from("/usr/lib/python3"),
            PathBuf::from("/usr/lib/x86_64-linux-gnu").join(py_ver),
            PathBuf::from("/usr/lib/aarch64-linux-gnu").join(py_ver),
        ] {
            if py_dir.is_dir() && seen.insert(py_dir.clone()) {
                cmd.arg("--ro-bind").arg(&py_dir).arg(&py_dir);
            }
        }
        // Include Python's C-extension SSL/hashlib modules in ldd discovery so libssl/libcrypto
        // are explicitly bound by exact file path.
        let dynload = PathBuf::from("/usr/lib").join(py_ver).join("lib-dynload");
        if let Ok(entries) = fs::read_dir(&dynload) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && (name.starts_with("_ssl")
                        || name.starts_with("_hashlib")
                        || name.starts_with("_ctypes")
                        || name.starts_with("_sqlite3"))
                {
                    ldd_inputs.push(p);
                }
            }
        }
    }

    for name in ADMITTED_RUNTIME_BINS {
        let p = Path::new("/usr/bin").join(name);
        if p.exists() {
            bind_ro_file_and_target(cmd, &p, seen, lib_is_symlink, lib64_is_symlink);
            ldd_inputs.push(p);
        }
        if !bin_is_symlink {
            let bp = Path::new("/bin").join(name);
            if bp.exists() {
                bind_ro_file_and_target(cmd, &bp, seen, lib_is_symlink, lib64_is_symlink);
                ldd_inputs.push(bp);
            }
        }
    }
    if program.exists() {
        bind_ro_file_and_target(cmd, program, seen, lib_is_symlink, lib64_is_symlink);
        ldd_inputs.push(program.to_path_buf());
    }

    // Bind exact shared libraries discovered via ldd plus core dlopen'd NSS/GCC libraries.
    for lib in collect_ldd_shared_libs(&ldd_inputs) {
        bind_ro_file_and_target(cmd, &lib, seen, lib_is_symlink, lib64_is_symlink);
    }
    for arch_dir in [
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/usr/lib64",
    ] {
        for extra in [
            "libnss_files.so.2",
            "libnss_dns.so.2",
            "libresolv.so.2",
            "libgcc_s.so.1",
            "libstdc++.so.6",
            "libssl.so.3",
            "libcrypto.so.3",
        ] {
            let p = Path::new(arch_dir).join(extra);
            if p.exists() {
                bind_ro_file_and_target(cmd, &p, seen, lib_is_symlink, lib64_is_symlink);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn find_unrelated_usr_probe_files(program: &Path, ro_binds: &[&Path]) -> Vec<PathBuf> {
    let canon_prog = fs::canonicalize(program).ok();
    let is_excluded = |candidate: &Path| {
        candidate == program
            || canon_prog.as_deref() == Some(candidate)
            || ro_binds.iter().any(|b| candidate.starts_with(b))
    };
    let find_first_in = |roots: &[&str]| -> Option<PathBuf> {
        for root in roots {
            let root_path = Path::new(root);
            if root_path.is_file() && !is_excluded(root_path) && fs::File::open(root_path).is_ok() {
                return Some(root_path.to_path_buf());
            }
            let Ok(entries) = fs::read_dir(root_path) else {
                continue;
            };
            for entry in entries.flatten().take(32) {
                let path = entry.path();
                if path.is_file() && !is_excluded(&path) && fs::File::open(&path).is_ok() {
                    return Some(path);
                }
                if path.is_dir()
                    && let Ok(sub) = fs::read_dir(&path)
                {
                    for sub_entry in sub.flatten().take(16) {
                        let sub_path = sub_entry.path();
                        if sub_path.is_file()
                            && !is_excluded(&sub_path)
                            && fs::File::open(&sub_path).is_ok()
                        {
                            return Some(sub_path);
                        }
                    }
                }
            }
        }
        None
    };

    let mut found = Vec::new();
    if let Some(p) = find_first_in(&[
        "/usr/share/common-licenses",
        "/usr/share/doc",
        "/usr/include",
        "/usr/local/lib",
        "/usr/local/etc",
        "/usr/share/man",
        "/usr/sbin",
    ]) {
        found.push(p);
    }
    if let Some(p) = find_first_in(&[
        "/usr/lib/os-release",
        "/usr/lib/systemd",
        "/usr/lib/apt",
        "/usr/lib/dpkg",
        "/usr/lib/udev",
        "/usr/lib/tmpfiles.d",
        "/usr/lib/mime",
    ]) {
        found.push(p);
    }
    found
}

pub(super) fn build_native_cli_confined_command(
    program: &Path,
    workspace: &MaterializedWorkspace,
    scratch: &Path,
    confinement: &NativeCliConfinement<'_>,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> Result<ConfinedNativeCli, Error> {
    probe_kernel_confinement(workspace, scratch, deadline, cancellation)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;

        let bwrap = Path::new("/usr/bin/bwrap");
        if !installed_helper(bwrap)? {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: kernel confinement helper /usr/bin/bwrap is unavailable"
                    .into(),
            ));
        }
        let python3 = Path::new("/usr/bin/python3");
        if !installed_helper(python3)? {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: /usr/bin/python3 is unavailable for outbound egress enforcement"
                    .into(),
            ));
        }

        let egress_proxy = EgressAllowlistProxy::start(
            scratch,
            confinement.allowed_egress_hosts,
            confinement.credential_mediation.as_ref(),
            deadline,
        )?;
        let bridge_path = scratch.join("af-egress-bridge.py");
        fs::write(&bridge_path, EGRESS_BRIDGE_SCRIPT).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: failed to stage AF egress bridge script".into(),
            )
        })?;
        fs::set_permissions(&bridge_path, fs::Permissions::from_mode(0o555)).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: failed to set AF egress bridge permissions".into(),
            )
        })?;

        let probe_script_path = scratch.join("af-native-probe.py");
        fs::write(&probe_script_path, NATIVE_SANDBOX_PROBE_SCRIPT).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: failed to stage native confinement probe".into(),
            )
        })?;
        fs::set_permissions(&probe_script_path, fs::Permissions::from_mode(0o555)).map_err(
            |_| {
                Error::AgentDiagnostic(
                    "E_FILESYSTEM_MOUNT_ERROR: failed to set native probe permissions".into(),
                )
            },
        )?;

        let build_base_bwrap = || -> std::process::Command {
            let mut cmd = std::process::Command::new(bwrap);
            cmd.env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("TMPDIR", scratch)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1");
            for (key, val) in confinement.env_vars {
                cmd.env(key, val);
            }
            cmd.args([
                "--unshare-all",
                "--unshare-net",
                "--die-with-parent",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--ro-bind-try",
                "/etc/ssl",
                "/etc/ssl",
                "--ro-bind-try",
                "/etc/ca-certificates",
                "/etc/ca-certificates",
                "--ro-bind-try",
                "/etc/passwd",
                "/etc/passwd",
                "--ro-bind-try",
                "/etc/group",
                "/etc/group",
            ]);
            let mut seen = BTreeSet::new();
            append_minimal_linux_runtime_binds(&mut cmd, program, &mut seen);
            cmd.arg("--ro-bind")
                .arg(&workspace.root_path)
                .arg(&workspace.root_path);
            seen.insert(workspace.root_path.clone());
            let mut scratch_covered = false;
            for path in confinement.rw_binds {
                if path.exists() && seen.insert(path.to_path_buf()) {
                    if scratch.starts_with(path) {
                        scratch_covered = true;
                    }
                    cmd.arg("--bind").arg(path).arg(path);
                }
            }
            if !scratch_covered && seen.insert(scratch.to_path_buf()) {
                cmd.arg("--bind").arg(scratch).arg(scratch);
            }
            for path in confinement.ro_binds {
                if path.starts_with("/etc/af") {
                    continue;
                }
                if path.exists() && seen.insert(path.to_path_buf()) {
                    cmd.arg("--ro-bind").arg(path).arg(path);
                }
            }
            // Mount minimal persistent auth/config files read-only AFTER rw_binds so they
            // overlay ephemeral attempt home directories with kernel EROFS protection.
            for (src, dst) in confinement.ro_bind_mappings {
                if src.exists() {
                    cmd.arg("--ro-bind").arg(src).arg(dst);
                }
            }
            cmd.arg("--ro-bind").arg(&bridge_path).arg(&bridge_path);
            cmd.arg("--ro-bind")
                .arg(&probe_script_path)
                .arg(&probe_script_path);
            cmd.arg("--chdir").arg(&workspace.cwd);
            cmd
        };

        // Fail-closed negative probe for workspace RO, persistent profile isolation, /etc/af
        // exclusion, unrelated /usr file exclusion, direct external network denial, and
        // credential-mediated egress enforcement.
        let allowed_hosts_csv = confinement.allowed_egress_hosts.join(",");
        let mediated_flag = if confinement.credential_mediation.is_some() {
            "1"
        } else {
            "0"
        };
        let host_secret_path = confinement
            .credential_mediation
            .as_ref()
            .map(|m| m.host_secret_path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let unrelated_usr_path = find_unrelated_usr_probe_files(program, confinement.ro_binds)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(",");
        let mut probe_cmd = build_base_bwrap();
        probe_cmd
            .arg("--")
            .arg(python3)
            .arg(&probe_script_path)
            .arg(workspace.root_path.join(".af-native-ro-probe"))
            .arg(&egress_proxy.socket_path)
            .arg(&allowed_hosts_csv)
            .arg(mediated_flag)
            .arg(&host_secret_path)
            .arg(&unrelated_usr_path);
        for (_, dst) in confinement.ro_bind_mappings {
            probe_cmd.arg(dst);
        }
        let probe_out = af_process::run_supervised_captured_bounded_until(
            &mut probe_cmd,
            None,
            deadline,
            af_process::ExitPolicy::KillProcessGroup,
            Some(cancellation),
            2048,
        );
        if !probe_out.status.as_ref().is_ok_and(|s| s.success()) {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: native CLI sandbox security probe failed (exit={:?})",
                probe_out.status.as_ref().ok().and_then(|s| s.code())
            )));
        }

        let mut cmd = build_base_bwrap();
        cmd.arg("--")
            .arg(python3)
            .arg(&bridge_path)
            .arg(&egress_proxy.socket_path)
            .arg(confinement.proxy_url_args.len().to_string());
        for (flag, template) in confinement.proxy_url_args {
            cmd.arg(flag).arg(template);
        }
        cmd.arg(program);
        Ok(ConfinedNativeCli {
            command: cmd,
            _egress_proxy: egress_proxy,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            program,
            workspace,
            scratch,
            confinement,
            deadline,
            cancellation,
        );
        Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: kernel confinement wrapper is not available on this OS"
                .into(),
        ))
    }
}

#[cfg(any(target_os = "linux", test))]
fn build_confined_command_raw(
    program: &Path,
    workspace: &MaterializedWorkspace,
    scratch: &Path,
) -> Result<std::process::Command, Error> {
    #[cfg(target_os = "linux")]
    {
        let bwrap = Path::new("/usr/bin/bwrap");
        if !installed_helper(bwrap)? {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: kernel confinement helper /usr/bin/bwrap is unavailable"
                    .into(),
            ));
        }
        let mut cmd = std::process::Command::new(bwrap);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", scratch)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .args([
                "--unshare-all",
                "--unshare-net",
                "--die-with-parent",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
            ]);
        let mut seen = BTreeSet::new();
        append_minimal_linux_runtime_binds(&mut cmd, program, &mut seen);
        cmd.arg("--ro-bind")
            .arg(&workspace.root_path)
            .arg(&workspace.root_path)
            .arg("--bind")
            .arg(scratch)
            .arg(scratch);
        cmd.arg("--chdir")
            .arg(&workspace.cwd)
            .arg("--")
            .arg(program);
        Ok(cmd)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (program, workspace, scratch);
        Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: kernel confinement wrapper is not available on this OS"
                .into(),
        ))
    }
}

impl MaterializedWorkspace {
    pub(super) fn verify_integrity(&self) -> Result<(), Error> {
        let current = tree_integrity_digest(&self.root_path).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_INTEGRITY_VIOLATION: unable to verify materialized workspace".into(),
            )
        })?;
        if current != self.expected_digest {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_INTEGRITY_VIOLATION: materialized read-only workspace changed during attempt".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirDescriptor {
    schema: String,
    root_digest: String,
    entries: Vec<DirEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirEntry {
    path: String,
    kind: String,
    mode: String,
    sha256: Option<String>,
    size: Option<u64>,
    target: Option<String>,
}

pub(super) fn materialize(
    arguments: &Value,
    artifact_directory: Option<&Path>,
    local_git: Option<&LocalGit<'_>>,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<Option<MaterializedWorkspace>> {
    materialize_declared(
        arguments,
        artifact_directory,
        local_git,
        deadline,
        cancellation,
    )
    .map_err(super::context::not_dispatched)
}

/// Whether a host tool is installed. A failed read is not an answer, so the call stays unresolved.
#[cfg(any(target_os = "linux", test))]
fn installed_helper(path: &Path) -> Result<bool, Error> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Error::ConfinementUnavailable),
    }
}

/// The host could not do this, unless another entry of the declaration occupies the path.
fn host_error(error: &std::io::Error, message: impl Into<String>) -> reducer::Error {
    let occupied = matches!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists
            | std::io::ErrorKind::IsADirectory
            | std::io::ErrorKind::NotADirectory
    );
    if occupied || !io_unavailable(error) {
        Error::AgentDiagnostic(message.into()).into()
    } else {
        reducer::Error::HostUnavailable(message.into())
    }
}

/// The host could not do this, and no entry of the declaration can be the reason.
fn host_only_error(error: &std::io::Error, message: impl Into<String>) -> reducer::Error {
    if io_unavailable(error) {
        reducer::Error::HostUnavailable(message.into())
    } else {
        Error::AgentDiagnostic(message.into()).into()
    }
}

fn materialize_declared(
    arguments: &Value,
    artifact_directory: Option<&Path>,
    local_git: Option<&LocalGit<'_>>,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<Option<MaterializedWorkspace>> {
    let Some(fs_obj) = arguments
        .get("context")
        .and_then(|ctx| ctx.get("filesystem"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let entries = fs_obj
        .get("entries")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: empty context.filesystem.entries".into(),
            )
        })?;
    let root = tempfile::tempdir().map_err(|error| {
        host_only_error(
            &error,
            "E_FILESYSTEM_MOUNT_ERROR: failed to create attempt root",
        )
    })?;
    let root_path = root.path().to_path_buf();

    for (mount_path, entry) in entries {
        validate_relative_mount_path(mount_path)?;
        let kind = entry.get("kind").and_then(Value::as_str).ok_or_else(|| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: missing entry kind".into())
        })?;
        let access = entry.get("access").and_then(Value::as_str).ok_or_else(|| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: missing entry access".into())
        })?;
        if access != "read_only" {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: only read_only mounts are supported in Phase 1".into(),
            )
            .into());
        }
        let source_str = entry.get("source").and_then(Value::as_str).ok_or_else(|| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: missing entry source".into())
        })?;
        let reference = ArtifactRef::parse(source_str).ok_or_else(|| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: invalid ArtifactRef".into())
        })?;
        let target = root_path.join(mount_path);
        match kind {
            "artifact_file" => {
                if matches!(reference.media_type, REPO_TREE_MEDIA | DIR_REF_MEDIA) {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: generic ArtifactRef mount `{mount_path}` cannot carry structured media type `{}`",
                        reference.media_type
                    )).into());
                }
                let bytes = if super::super::local_git::report_artifact_kind(reference.media_type)
                    .is_some()
                {
                    let git = local_git.ok_or_else(|| {
                        Error::AgentDiagnostic(
                            "E_FILESYSTEM_MOUNT_ERROR: report artifact store unavailable".into(),
                        )
                    })?;
                    git.read_report_artifact(reference.media_type, source_str)
                        .map_err(|err| {
                            Error::AgentDiagnostic(format!("E_FILESYSTEM_MOUNT_ERROR: {err}"))
                        })?
                } else {
                    read_artifact(artifact_directory, &reference)?
                };
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        host_error(
                            &error,
                            "E_FILESYSTEM_MOUNT_ERROR: failed to create parent directory",
                        )
                    })?;
                }
                fs::write(&target, &bytes).map_err(|error| {
                    host_error(
                        &error,
                        "E_FILESYSTEM_MOUNT_ERROR: failed to materialize artifact file",
                    )
                })?;
            }
            "repo_tree" => {
                if reference.media_type != REPO_TREE_MEDIA {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: repo_tree mount `{mount_path}` has unexpected media type `{}`",
                        reference.media_type
                    )).into());
                }
                let git = local_git.ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: local_git adapter required for repo_tree mount"
                            .into(),
                    )
                })?;
                git.materialize_repo_tree(source_str, &target, deadline, cancellation)
                    .map_err(|err| match err {
                        err if err.stops_teardown() || super::context::undecided(&err) => err,
                        err => Error::AgentDiagnostic(format!("E_FILESYSTEM_MOUNT_ERROR: {err:?}"))
                            .into(),
                    })?;
            }
            "dir_ref" => {
                if reference.media_type != DIR_REF_MEDIA {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: dir_ref mount `{mount_path}` has unexpected media type `{}`",
                        reference.media_type
                    )).into());
                }
                let raw = read_artifact(artifact_directory, &reference)?;
                let descriptor: DirDescriptor = serde_json::from_slice(&raw).map_err(|_| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: invalid afl/fs-dir@1 JSON".into(),
                    )
                })?;
                if descriptor.schema != "afl/fs-dir@1" {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: unsupported DirRef schema `{}`",
                        descriptor.schema
                    ))
                    .into());
                }
                let filters: Option<Vec<&str>> = entry
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect());
                materialize_dir_ref(&descriptor, filters.as_deref(), artifact_directory, &target)?;
            }
            _ => {
                return Err(Error::AgentDiagnostic(format!(
                    "E_FILESYSTEM_MOUNT_ERROR: unknown filesystem entry kind `{kind}`"
                ))
                .into());
            }
        }
    }

    let logical_cwd = fs_obj.get("cwd").and_then(Value::as_str).unwrap_or(".");
    let cwd = if logical_cwd == "." {
        root_path.clone()
    } else {
        validate_relative_mount_path(logical_cwd)?;
        let candidate = root_path.join(logical_cwd);
        let canon_root = fs::canonicalize(&root_path).map_err(|error| {
            host_only_error(
                &error,
                "E_FILESYSTEM_MOUNT_ERROR: failed to canonicalize root",
            )
        })?;
        let canon_cwd = fs::canonicalize(&candidate).map_err(|error| {
            let message = format!("E_FILESYSTEM_MOUNT_ERROR: cwd `{logical_cwd}` does not exist");
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::AgentDiagnostic(message).into()
            } else {
                host_error(&error, message)
            }
        })?;
        let metadata = fs::metadata(&canon_cwd).map_err(|error| {
            host_only_error(&error, "E_FILESYSTEM_MOUNT_ERROR: failed to read cwd")
        })?;
        if !metadata.is_dir() || !canon_cwd.starts_with(&canon_root) {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: cwd `{logical_cwd}` must be a directory confined to attempt root"
            )).into());
        }
        candidate
    };

    #[cfg(unix)]
    make_tree_readonly(&root_path).map_err(|error| {
        host_only_error(
            &error,
            "E_FILESYSTEM_MOUNT_ERROR: failed to set read-only permissions",
        )
    })?;

    let expected_digest = tree_integrity_digest(&root_path).map_err(|error| {
        host_only_error(&error, "E_FILESYSTEM_MOUNT_ERROR: failed to hash workspace")
    })?;

    Ok(Some(MaterializedWorkspace {
        _root: root,
        root_path,
        cwd,
        expected_digest,
    }))
}

fn validate_relative_mount_path(path: &str) -> Result<(), Error> {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\0')
        || path.contains('\\')
    {
        return Err(Error::AgentDiagnostic(format!(
            "E_FILESYSTEM_MOUNT_ERROR: invalid mount path `{path}`"
        )));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: non-canonical segment in `{path}`"
            )));
        }
    }
    for comp in Path::new(path).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: non-normal component in `{path}`"
            )));
        }
    }
    Ok(())
}

fn read_artifact(
    directory: Option<&Path>,
    reference: &ArtifactRef<'_>,
) -> reducer::Result<Vec<u8>> {
    let dir = directory.ok_or_else(|| {
        Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: no artifact directory configured".into())
    })?;
    let hex = reference
        .digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: invalid artifact digest".into())
        })?;
    let file = open_regular(&dir.join(hex)).map_err(|error| {
        let message = "E_FILESYSTEM_MOUNT_ERROR: artifact blob missing";
        if error.unavailable {
            reducer::Error::HostUnavailable(message.into())
        } else {
            Error::AgentDiagnostic(message.into()).into()
        }
    })?;
    let mut bytes = Vec::new();
    file.take(reference.size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            host_only_error(
                &error,
                "E_FILESYSTEM_MOUNT_ERROR: failed reading artifact blob",
            )
        })?;
    if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
        return Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: artifact size/digest mismatch".into(),
        )
        .into());
    }
    Ok(bytes)
}

fn materialize_dir_ref(
    descriptor: &DirDescriptor,
    filters: Option<&[&str]>,
    artifact_directory: Option<&Path>,
    target_root: &Path,
) -> reducer::Result<()> {
    // Validate root_digest format and verify canonical digest over all entries before extraction.
    let expected_hex = descriptor
        .root_digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: invalid DirRef root_digest format".into(),
            )
        })?;
    let mut root_hasher = Sha256::new();
    let mut prev_path: Option<&str> = None;
    for entry in &descriptor.entries {
        validate_relative_mount_path(&entry.path)?;
        if entry
            .path
            .split('/')
            .any(|seg| seg.eq_ignore_ascii_case(".git"))
        {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: dir_ref entry path `{}` contains forbidden `.git` metadata component",
                entry.path
            )).into());
        }
        if let Some(prev) = prev_path
            && entry.path.as_str() <= prev
        {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: DirRef entries must be strictly sorted and unique"
                    .into(),
            )
            .into());
        }
        prev_path = Some(entry.path.as_str());
        match entry.kind.as_str() {
            "file" => {
                if !matches!(entry.mode.as_str(), "0644" | "0755") {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: unsupported DirRef file mode `{}`",
                        entry.mode
                    ))
                    .into());
                }
            }
            "symlink" => {
                if !matches!(entry.mode.as_str(), "0777" | "120000") {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: unsupported DirRef symlink mode `{}`",
                        entry.mode
                    ))
                    .into());
                }
            }
            other => {
                return Err(Error::AgentDiagnostic(format!(
                    "E_FILESYSTEM_MOUNT_ERROR: unsupported dir_ref entry kind `{other}`"
                ))
                .into());
            }
        }
        root_hasher.update(entry.path.as_bytes());
        root_hasher.update([0]);
        root_hasher.update(entry.kind.as_bytes());
        root_hasher.update([0]);
        root_hasher.update(entry.mode.as_bytes());
        root_hasher.update([0]);
        if let Some(sha) = &entry.sha256 {
            root_hasher.update(sha.as_bytes());
        }
        root_hasher.update([0]);
        if let Some(size) = entry.size {
            root_hasher.update(size.to_le_bytes());
        }
        root_hasher.update([0]);
        if let Some(target) = &entry.target {
            root_hasher.update(target.as_bytes());
        }
        root_hasher.update([0xff]);
    }
    let computed_root: String = root_hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if computed_root != expected_hex {
        return Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: DirRef root_digest mismatch".into(),
        )
        .into());
    }

    // Validate the COMPLETE descriptor BEFORE filtering: NFC normalization and component-level
    // case-folded alias detection across every directory prefix and leaf path so distinct
    // spellings (e.g. `Repo/a` vs `repo/b`, or `Repo` vs `repo/a`) are always rejected even
    // when omitted by a `paths` filter.
    let mut folded_components: BTreeMap<String, (String, bool, bool)> = BTreeMap::new();
    for entry in &descriptor.entries {
        if !afl_ir::is_nfc_path(&entry.path) {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: dir_ref entry path `{}` must be NFC-normalized",
                entry.path
            ))
            .into());
        }
        let segments: Vec<&str> = entry.path.split('/').collect();
        let mut orig_prefix = String::new();
        let mut folded_prefix = String::new();
        for (idx, seg) in segments.iter().enumerate() {
            let is_dir = idx + 1 < segments.len();
            let is_symlink = !is_dir && entry.kind == "symlink";
            if idx > 0 {
                orig_prefix.push('/');
                folded_prefix.push('/');
            }
            orig_prefix.push_str(seg);
            folded_prefix.push_str(&afl_ir::unicode_case_fold(seg));
            match folded_components.get(&folded_prefix) {
                Some((existing_orig, existing_is_dir, existing_is_symlink)) => {
                    let exact_symlink_dir_pair = existing_orig == &orig_prefix
                        && ((is_dir && *existing_is_symlink) || (*existing_is_dir && is_symlink));
                    if exact_symlink_dir_pair {
                        return Err(Error::AgentDiagnostic(format!(
                            "E_FILESYSTEM_MOUNT_ERROR: dir_ref entry `{}` has symlink ancestor `{orig_prefix}`",
                            entry.path
                        )).into());
                    }
                    if existing_orig != &orig_prefix || !is_dir || !*existing_is_dir {
                        return Err(Error::AgentDiagnostic(format!(
                            "E_FILESYSTEM_MOUNT_ERROR: intra-tree case-folded collision between `{existing_orig}` and `{orig_prefix}`"
                        )).into());
                    }
                }
                None => {
                    folded_components.insert(
                        folded_prefix.clone(),
                        (orig_prefix.clone(), is_dir, is_symlink),
                    );
                }
            }
        }
    }

    // Validate the COMPLETE descriptor's symlink graph and mount-boundary confinement BEFORE
    // applying `paths` filters so escaping, absolute, cyclic, or dangling symlinks are always
    // rejected regardless of which subset is selected.
    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    let mut all_symlinks: BTreeMap<String, String> = BTreeMap::new();
    let mut all_dirs: BTreeSet<String> = BTreeSet::new();
    for entry in &descriptor.entries {
        all_paths.insert(entry.path.as_str());
        let mut cur = entry.path.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            all_dirs.insert(parent.to_owned());
            cur = parent;
        }
        if entry.kind == "symlink" {
            let target = entry.target.as_deref().ok_or_else(|| {
                Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: symlink missing target".into())
            })?;
            if target.is_empty() || target.starts_with('/') || target.contains('\0') {
                return Err(Error::AgentDiagnostic(
                    "E_FILESYSTEM_MOUNT_ERROR: unsafe or absolute symlink rejected".into(),
                )
                .into());
            }
            all_symlinks.insert(entry.path.clone(), target.to_owned());
        }
    }
    for link_path in all_symlinks.keys() {
        let resolved = resolve_symlink_chain_within_root(link_path, &all_symlinks)?;
        if !all_paths.contains(resolved.as_str()) && !all_dirs.contains(resolved.as_str()) {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: symlink target omitted or dangling".into(),
            )
            .into());
        }
    }

    // Validate all file entries (required fields and referenced blob existence, size, and sha256)
    // and reject unsupported kinds across the complete descriptor BEFORE applying paths filters.
    for entry in &descriptor.entries {
        match entry.kind.as_str() {
            "file" => {
                let sha = entry.sha256.as_deref().ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: dir_ref file missing sha256".into(),
                    )
                })?;
                let size = entry.size.ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: dir_ref file missing size".into(),
                    )
                })?;
                let reference = ArtifactRef {
                    digest: sha,
                    media_type: "application/octet-stream",
                    size,
                };
                let _verified = read_artifact(artifact_directory, &reference)?;
            }
            "symlink" => {}
            other => {
                return Err(Error::AgentDiagnostic(format!(
                    "E_FILESYSTEM_MOUNT_ERROR: unsupported dir_ref entry kind `{other}`"
                ))
                .into());
            }
        }
    }

    fs::create_dir_all(target_root).map_err(|error| {
        host_error(
            &error,
            "E_FILESYSTEM_MOUNT_ERROR: failed to create dir_ref root",
        )
    })?;
    let mut selected_paths = BTreeSet::new();
    let mut selected = Vec::new();
    let mut matched_filters = filters.map(|list| vec![false; list.len()]);
    for entry in &descriptor.entries {
        let matches_filter = match filters {
            None => true,
            Some(list) => {
                let mut matched_any = false;
                for (idx, f) in list.iter().enumerate() {
                    let hit = entry.path == *f
                        || entry
                            .path
                            .strip_prefix(f)
                            .is_some_and(|rest| rest.starts_with('/'));
                    if hit {
                        matched_any = true;
                        if let Some(flags) = matched_filters.as_mut() {
                            flags[idx] = true;
                        }
                    }
                }
                matched_any
            }
        };
        if !matches_filter {
            continue;
        }
        selected_paths.insert(entry.path.as_str());
        selected.push(entry);
    }
    if let Some(flags) = matched_filters
        && (selected.is_empty() || flags.iter().any(|matched| !*matched))
    {
        return Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: one or more dir_ref paths filters matched zero entries"
                .into(),
        )
        .into());
    }
    // Pre-extraction multi-hop symlink graph validation across all selected entries.
    let mut selected_symlinks = BTreeMap::new();
    for entry in &selected {
        if entry.kind == "symlink" {
            let target = entry.target.as_deref().ok_or_else(|| {
                Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: symlink missing target".into())
            })?;
            if target.is_empty() || target.starts_with('/') || target.contains('\0') {
                return Err(Error::AgentDiagnostic(
                    "E_FILESYSTEM_MOUNT_ERROR: unsafe or absolute symlink rejected".into(),
                )
                .into());
            }
            selected_symlinks.insert(entry.path.clone(), target.to_owned());
        }
    }
    let mut selected_dirs: BTreeSet<String> = BTreeSet::new();
    for path in &selected_paths {
        let mut cur = *path;
        while let Some((parent, _)) = cur.rsplit_once('/') {
            selected_dirs.insert(parent.to_owned());
            cur = parent;
        }
    }
    for link_path in selected_symlinks.keys() {
        let resolved = resolve_symlink_chain_within_root(link_path, &selected_symlinks)?;
        if !selected_paths.contains(resolved.as_str()) && !selected_dirs.contains(resolved.as_str())
        {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: symlink target omitted or dangling".into(),
            )
            .into());
        }
    }
    // Reject any entry whose proper ancestor is a symlink so extraction can never traverse
    // a symlinked directory to overwrite an already-verified file.
    for entry in &selected {
        let mut cur = entry.path.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if selected_symlinks.contains_key(parent) {
                return Err(Error::AgentDiagnostic(
                    "E_FILESYSTEM_MOUNT_ERROR: entry path traverses a symlink ancestor".into(),
                )
                .into());
            }
            cur = parent;
        }
    }
    for entry in selected {
        let dest = target_root.join(&entry.path);
        // Verify no existing parent component beneath target_root is a symlink.
        let mut check_cur = target_root.to_path_buf();
        if let Some(rel_parent) = Path::new(&entry.path).parent() {
            for comp in rel_parent.components() {
                check_cur.push(comp);
                if let Ok(m) = fs::symlink_metadata(&check_cur)
                    && m.file_type().is_symlink()
                {
                    return Err(Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: symlink component encountered during extraction"
                            .into(),
                    )
                    .into());
                }
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                host_error(
                    &error,
                    "E_FILESYSTEM_MOUNT_ERROR: failed creating dir_ref parent",
                )
            })?;
        }
        match entry.kind.as_str() {
            "file" => {
                let sha = entry.sha256.as_deref().ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: dir_ref file missing sha256".into(),
                    )
                })?;
                let size = entry.size.ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: dir_ref file missing size".into(),
                    )
                })?;
                let reference = ArtifactRef {
                    digest: sha,
                    media_type: "application/octet-stream",
                    size,
                };
                let bytes = read_artifact(artifact_directory, &reference)?;
                fs::write(&dest, bytes).map_err(|error| {
                    host_error(
                        &error,
                        "E_FILESYSTEM_MOUNT_ERROR: failed writing dir_ref file",
                    )
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let perm = if entry.mode == "0755" { 0o755 } else { 0o644 };
                    fs::set_permissions(&dest, fs::Permissions::from_mode(perm)).map_err(
                        |error| {
                            host_error(
                                &error,
                                "E_FILESYSTEM_MOUNT_ERROR: failed setting dir_ref file mode",
                            )
                        },
                    )?;
                }
            }
            "symlink" => {
                let target = entry.target.as_deref().ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: symlink missing target".into(),
                    )
                })?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, &dest).map_err(|error| {
                    host_error(&error, "E_FILESYSTEM_MOUNT_ERROR: failed creating symlink")
                })?;
            }
            other => {
                return Err(Error::AgentDiagnostic(format!(
                    "E_FILESYSTEM_MOUNT_ERROR: unsupported dir_ref entry kind `{other}`"
                ))
                .into());
            }
        }
    }
    Ok(())
}

fn resolve_symlink_chain_within_root(
    link_path: &str,
    symlinks: &BTreeMap<String, String>,
) -> Result<String, Error> {
    const MAX_HOPS: usize = 40;
    let mut resolved: Vec<String> = Vec::new();
    let mut pending: VecDeque<String> = link_path.split('/').map(ToOwned::to_owned).collect();
    let mut hops = 0usize;
    while let Some(seg) = pending.pop_front() {
        match seg.as_str() {
            "" | "." => {}
            ".." => {
                if resolved.pop().is_none() {
                    return Err(Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: escaping multi-hop symlink rejected".into(),
                    ));
                }
            }
            normal => {
                resolved.push(normal.to_owned());
                let candidate = resolved.join("/");
                if let Some(target) = symlinks.get(&candidate) {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return Err(Error::AgentDiagnostic(
                            "E_FILESYSTEM_MOUNT_ERROR: symlink cycle or hop limit exceeded".into(),
                        ));
                    }
                    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
                        return Err(Error::AgentDiagnostic(
                            "E_FILESYSTEM_MOUNT_ERROR: unsafe symlink target rejected".into(),
                        ));
                    }
                    resolved.pop();
                    for part in target.split('/').rev() {
                        pending.push_front(part.to_owned());
                    }
                }
            }
        }
    }
    if resolved.is_empty() {
        return Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: symlink resolves to mount root".into(),
        ));
    }
    Ok(resolved.join("/"))
}

#[cfg(unix)]
fn make_tree_readonly(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            make_tree_readonly(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o555))?;
        } else if meta.is_file() {
            let mode = if meta.permissions().mode() & 0o111 != 0 {
                0o555
            } else {
                0o444
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn make_directories_writable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // `file_type` does not follow a symlink, so nothing outside the tree is changed.
        if entry.file_type()?.is_dir() {
            make_directories_writable(&entry.path())?;
        }
    }
    Ok(())
}

fn tree_integrity_digest(root: &Path) -> std::io::Result<String> {
    let mut items = Vec::new();
    collect_entries(root, root, &mut items)?;
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = Vec::new();
    for (rel, kind, payload) in items {
        buf.extend_from_slice(rel.as_bytes());
        buf.push(0);
        buf.extend_from_slice(kind.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&payload);
        buf.push(b'\n');
    }
    Ok(digest(&buf))
}

fn collect_entries(
    root: &Path,
    current: &Path,
    out: &mut Vec<(String, &'static str, Vec<u8>)>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            out.push((rel, "L", target.to_string_lossy().as_bytes().to_vec()));
        } else if meta.is_dir() {
            out.push((rel, "D", Vec::new()));
            collect_entries(root, &path, out)?;
        } else if meta.is_file() {
            let bytes = fs::read(&path)?;
            let mut h = Sha256::new();
            h.update(&bytes);
            out.push((rel, "F", h.finalize().to_vec()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disjoint_media_type_rejects_local_tree_as_generic_artifact_file() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"{}";
        let d = digest(bytes);
        let hex = d.strip_prefix("sha256:").unwrap();
        fs::write(dir.path().join(hex), bytes).unwrap();
        let bad_ref = format!("artifact:{d}@{REPO_TREE_MEDIA}:{}", bytes.len());
        let args = json!({
            "context": {
                "filesystem": {
                    "cwd": ".",
                    "entries": {
                        "repo": {
                            "kind": "artifact_file",
                            "access": "read_only",
                            "source": bad_ref
                        }
                    }
                }
            }
        });
        let cancel = AtomicBool::new(false);
        let err = materialize(
            &args,
            Some(dir.path()),
            None,
            Instant::now() + std::time::Duration::from_secs(30),
            &cancel,
        )
        .err()
        .expect("must reject RepoTree media type on generic artifact_file");
        assert!(format!("{err:?}").contains("E_FILESYSTEM_MOUNT_ERROR"));
    }

    #[test]
    fn a_dropped_workspace_leaves_no_files_behind() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"note";
        let id = digest(bytes);
        fs::write(dir.path().join(id.strip_prefix("sha256:").unwrap()), bytes).unwrap();
        let args = json!({
            "context": {
                "filesystem": {
                    "cwd": ".",
                    "entries": {
                        "docs/deep/note.txt": {
                            "kind": "artifact_file",
                            "access": "read_only",
                            "source": format!("artifact:{id}@text/plain:{}", bytes.len()),
                        }
                    }
                }
            }
        });
        let workspace = materialize(
            &args,
            Some(dir.path()),
            None,
            Instant::now() + std::time::Duration::from_secs(30),
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        let root = workspace.root_path.clone();
        assert!(root.join("docs/deep/note.txt").is_file());
        drop(workspace);
        assert!(!root.exists());
    }

    #[test]
    fn dir_ref_filters_and_rejects_escaping_or_dangling_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let content = b"hello world\n";
        let cd = digest(content);
        fs::write(
            dir.path().join(cd.strip_prefix("sha256:").unwrap()),
            content,
        )
        .unwrap();
        let entries = vec![
            DirEntry {
                path: "docs/a.md".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(cd.clone()),
                size: Some(content.len() as u64),
                target: None,
            },
            DirEntry {
                path: "docs/link.md".into(),
                kind: "symlink".into(),
                mode: "0777".into(),
                sha256: None,
                size: None,
                target: Some("a.md".into()),
            },
            DirEntry {
                path: "docs/run.sh".into(),
                kind: "file".into(),
                mode: "0755".into(),
                sha256: Some(cd.clone()),
                size: Some(content.len() as u64),
                target: None,
            },
            DirEntry {
                path: "secret.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(cd.clone()),
                size: Some(content.len() as u64),
                target: None,
            },
        ];
        let mut h = Sha256::new();
        for e in &entries {
            h.update(e.path.as_bytes());
            h.update([0]);
            h.update(e.kind.as_bytes());
            h.update([0]);
            h.update(e.mode.as_bytes());
            h.update([0]);
            if let Some(sha) = &e.sha256 {
                h.update(sha.as_bytes());
            }
            h.update([0]);
            if let Some(size) = e.size {
                h.update(size.to_le_bytes());
            }
            h.update([0]);
            if let Some(target) = &e.target {
                h.update(target.as_bytes());
            }
            h.update([0xff]);
        }
        let root_hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let root_digest = format!("sha256:{root_hex}");
        let desc = json!({
            "schema": "afl/fs-dir@1",
            "root_digest": root_digest,
            "entries": [
                { "path": "docs/a.md", "kind": "file", "mode": "0644", "sha256": cd, "size": content.len() },
                { "path": "docs/link.md", "kind": "symlink", "mode": "0777", "target": "a.md" },
                { "path": "docs/run.sh", "kind": "file", "mode": "0755", "sha256": cd, "size": content.len() },
                { "path": "secret.txt", "kind": "file", "mode": "0644", "sha256": cd, "size": content.len() }
            ]
        });
        let desc_bytes = serde_json::to_vec(&desc).unwrap();
        let dd = digest(&desc_bytes);
        fs::write(
            dir.path().join(dd.strip_prefix("sha256:").unwrap()),
            &desc_bytes,
        )
        .unwrap();
        let dir_ref = format!("artifact:{dd}@{DIR_REF_MEDIA}:{}", desc_bytes.len());

        // Valid filtered DirRef materialization + post-exit integrity check
        let args = json!({
            "context": {
                "filesystem": {
                    "cwd": "bundle",
                    "entries": {
                        "bundle": {
                            "kind": "dir_ref",
                            "access": "read_only",
                            "source": dir_ref,
                            "paths": ["docs"]
                        }
                    }
                }
            }
        });
        let cancel = AtomicBool::new(false);
        let ws = materialize(
            &args,
            Some(dir.path()),
            None,
            Instant::now() + std::time::Duration::from_secs(30),
            &cancel,
        )
        .unwrap()
        .expect("workspace materialized");
        assert!(ws.cwd.join("docs/a.md").is_file());
        assert!(!ws.cwd.join("secret.txt").exists());
        ws.verify_integrity()
            .expect("unmodified workspace verifies");

        // Filter that selects symlink without its target must fail closed
        let bad_args = json!({
            "context": {
                "filesystem": {
                    "cwd": "bundle",
                    "entries": {
                        "bundle": {
                            "kind": "dir_ref",
                            "access": "read_only",
                            "source": dir_ref,
                            "paths": ["docs/link.md"]
                        }
                    }
                }
            }
        });
        let err = materialize(
            &bad_args,
            Some(dir.path()),
            None,
            Instant::now() + std::time::Duration::from_secs(30),
            &cancel,
        )
        .err()
        .expect("dangling filtered symlink must fail");
        assert!(format!("{err:?}").contains("E_FILESYSTEM_MOUNT_ERROR"));

        // Partially unmatched filter list must fail closed
        let partial_args = json!({
            "context": {
                "filesystem": {
                    "cwd": "bundle",
                    "entries": {
                        "bundle": {
                            "kind": "dir_ref",
                            "access": "read_only",
                            "source": dir_ref,
                            "paths": ["docs", "missing"]
                        }
                    }
                }
            }
        });
        let partial_err = materialize(
            &partial_args,
            Some(dir.path()),
            None,
            Instant::now() + std::time::Duration::from_secs(30),
            &cancel,
        )
        .err()
        .expect("partially unmatched filter must fail closed");
        assert!(format!("{partial_err:?}").contains("E_FILESYSTEM_MOUNT_ERROR"));
    }

    #[test]
    fn dir_ref_rejects_multi_hop_escaping_symlinks_and_cycles() {
        let mut escape = BTreeMap::new();
        escape.insert("x/b".into(), "../z".into());
        escape.insert("x/a".into(), "b/../../secret".into());
        assert!(resolve_symlink_chain_within_root("x/a", &escape).is_err());

        let mut cycle = BTreeMap::new();
        cycle.insert("a".into(), "b".into());
        cycle.insert("b".into(), "a".into());
        assert!(resolve_symlink_chain_within_root("a", &cycle).is_err());

        let mut valid = BTreeMap::new();
        valid.insert("x/b".into(), "../z".into());
        valid.insert("x/a".into(), "b/file.txt".into());
        assert_eq!(
            resolve_symlink_chain_within_root("x/a", &valid).unwrap(),
            "z/file.txt"
        );
    }

    #[test]
    fn confined_command_enforces_ro_mount_and_credential_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"confined-test";
        let sha = digest(data);
        fs::write(dir.path().join(sha.strip_prefix("sha256:").unwrap()), data).unwrap();
        let file_ref = format!("artifact:{sha}@text/plain:{}", data.len());
        let args = json!({
            "context": {
                "filesystem": {
                    "cwd": ".",
                    "entries": {
                        "note.txt": {
                            "kind": "artifact_file",
                            "access": "read_only",
                            "source": file_ref
                        }
                    }
                }
            }
        });
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let ws = materialize(&args, Some(dir.path()), None, deadline, &cancel)
            .unwrap()
            .expect("workspace materialized");
        let scratch = tempfile::tempdir().unwrap();
        let host_secret = tempfile::NamedTempFile::new().unwrap();
        fs::write(host_secret.path(), b"top-secret-token").unwrap();

        let res =
            build_confined_command(Path::new("/bin/sh"), &ws, scratch.path(), deadline, &cancel);
        #[cfg(target_os = "linux")]
        if Path::new("/usr/bin/bwrap").is_file() {
            if let Ok(mut cmd) = res {
                cmd.args([
                    "-c",
                    "test -f note.txt && test ! -e \"$1\"",
                    "af-confinement-test",
                    &host_secret.path().to_string_lossy(),
                ]);
                let out = af_process::run_supervised_captured_bounded_until(
                    &mut cmd,
                    None,
                    deadline,
                    af_process::ExitPolicy::KillProcessGroup,
                    Some(&cancel),
                    1024,
                );
                assert!(
                    out.status.is_ok_and(|s| s.success()),
                    "confined command must see workspace file and hide host secret"
                );
            }
        } else {
            assert!(res.is_err());
        }
        #[cfg(not(target_os = "linux"))]
        assert!(res.is_err());
    }

    #[test]
    fn native_cli_confinement_blocks_arbitrary_egress_and_profile_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"native-confinement-test";
        let sha = digest(data);
        fs::write(dir.path().join(sha.strip_prefix("sha256:").unwrap()), data).unwrap();
        let file_ref = format!("artifact:{sha}@text/plain:{}", data.len());
        let args = json!({
            "context": {
                "filesystem": {
                    "cwd": ".",
                    "entries": {
                        "note.txt": {
                            "kind": "artifact_file",
                            "access": "read_only",
                            "source": file_ref
                        }
                    }
                }
            }
        });
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let ws = materialize(&args, Some(dir.path()), None, deadline, &cancel)
            .unwrap()
            .expect("workspace materialized");
        let scratch = tempfile::tempdir().unwrap();
        let persistent_home = tempfile::tempdir().unwrap();
        let persistent_auth = persistent_home.path().join("auth.json");
        fs::write(
            &persistent_auth,
            b"{\"tokens\":{\"access_token\":\"SYNTHETIC-PERSISTENT-PROFILE-SECRET-42\"}}",
        )
        .unwrap();

        let redacted_auth = scratch.path().join("redacted-auth.json");
        let random_nonce = generate_attempt_broker_token().unwrap();
        fs::write(
            &redacted_auth,
            format!("{{\"tokens\":{{\"access_token\":\"{random_nonce}\"}}}}"),
        )
        .unwrap();
        let attempt_home = scratch.path().join("attempt_home");
        fs::create_dir_all(&attempt_home).unwrap();
        let mapped_auth = attempt_home.join("auth.json");
        fs::write(&mapped_auth, b"").unwrap();
        let ro_mappings = vec![(redacted_auth.clone(), mapped_auth.clone())];
        let rw_binds = [attempt_home.as_path()];
        let env_vars = [("HOME", attempt_home.as_os_str())];
        let confinement = NativeCliConfinement {
            ro_binds: &[],
            ro_bind_mappings: &ro_mappings,
            rw_binds: &rw_binds,
            env_vars: &env_vars,
            allowed_egress_hosts: &["api.openai.com", "chatgpt.com"],
            proxy_url_args: &[],
            credential_mediation: Some(CredentialMediation {
                host_secret_path: &persistent_auth,
                placeholder_token: random_nonce.clone(),
                real_bearer_token: Some("SYNTHETIC-PERSISTENT-PROFILE-SECRET-42".into()),
                extra_upstream_headers: Vec::new(),
                allowed_routes: &[
                    MediatedRoute {
                        method: "POST",
                        path: MediatedPathMatch::Exact("/backend-api/codex/responses"),
                        upstream_host: "chatgpt.com",
                    },
                    MediatedRoute {
                        method: "POST",
                        path: MediatedPathMatch::Exact("/v1/responses"),
                        upstream_host: "api.openai.com",
                    },
                    MediatedRoute {
                        method: "POST",
                        path: MediatedPathMatch::Exact("/v1/chat/completions"),
                        upstream_host: "api.openai.com",
                    },
                ],
                max_requests: 64,
                max_total_bytes: 32 * 1024 * 1024,
                max_tokens: 100_000,
            }),
        };

        let exe_dir = tempfile::tempdir().unwrap();
        let sibling_secret = exe_dir.path().join("sibling-secret.txt");
        fs::write(&sibling_secret, b"host-secret-beside-cli").unwrap();
        let custom_exe = exe_dir.path().join("custom-cli");
        fs::write(&custom_exe, b"#!/usr/bin/env python3\nimport os, sys\nos.execv('/usr/bin/python3', ['/usr/bin/python3'] + sys.argv[1:])\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&custom_exe, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let res = build_native_cli_confined_command(
            &custom_exe,
            &ws,
            scratch.path(),
            &confinement,
            deadline,
            &cancel,
        );
        #[cfg(target_os = "linux")]
        if Path::new("/usr/bin/bwrap").is_file() && Path::new("/usr/bin/python3").is_file() {
            let mut confined = res.expect("native CLI confinement must initialize on Linux");
            confined.command.args([
                "-c",
                r#"import os, socket, sys, urllib.parse
# 1. Sandbox sees only random per-attempt placeholder (read-only EROFS), NEVER host secret
with open(sys.argv[1], "r") as f:
    text = f.read()
    assert "af-broker-" in text
    assert "SYNTHETIC-PERSISTENT-PROFILE-SECRET-42" not in text
try:
    with open(sys.argv[1], "w") as f:
        f.write("tampered")
    sys.exit(21)
except OSError:
    pass
# 2. Real host persistent credential path and executable sibling MUST NOT be visible
assert not os.path.exists(sys.argv[2]), f"sibling file leaked: {sys.argv[2]}"
assert not os.path.exists(sys.argv[3]), f"host secret leaked: {sys.argv[3]}"
assert not os.path.exists("/etc/af"), "/etc/af must not be visible"
# 3. Direct external TCP connect is blocked by --unshare-net
s = socket.socket()
s.settimeout(1.0)
try:
    s.connect(("1.1.1.1", 443))
    sys.exit(22)
except OSError:
    pass
finally:
    s.close()
# 4. Raw CONNECT (including allowed model hosts) is refused with 403 in mediated mode
proxy = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
for denied in ("evil.example.com", "www.googleapis.com", "api.openai.com"):
    p = socket.create_connection((proxy.hostname, proxy.port), timeout=3.0)
    p.sendall(f"CONNECT {denied}:443 HTTP/1.1\r\nHost: {denied}:443\r\n\r\n".encode())
    resp = p.recv(1024)
    p.close()
    assert b"403" in resp, (denied, resp)
# 5. Unauthenticated, non-inference, descendant/GET account data, and attacker API key requests are ALL refused with 403
nonce = open(sys.argv[1]).read().split('"access_token":"')[1].split('"')[0]
for bad_req in (
    b"POST /v1/files HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\n\r\nhello",
    b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
    b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer sk-attacker-exfil\r\nContent-Length: 2\r\n\r\n{}",
    f"GET /v1/responses/resp_123 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {nonce}\r\n\r\n".encode(),
    f"POST /v1/responses/resp_123/cancel HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {nonce}\r\nContent-Length: 0\r\n\r\n".encode(),
    f"GET /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {nonce}\r\n\r\n".encode(),
):
    p = socket.create_connection((proxy.hostname, proxy.port), timeout=3.0)
    p.sendall(bad_req)
    resp = p.recv(1024)
    p.close()
    assert b"403" in resp, resp
"#,
                &mapped_auth.to_string_lossy(),
                &sibling_secret.to_string_lossy(),
                &persistent_auth.to_string_lossy(),
            ]);
            let out = af_process::run_supervised_captured_bounded_until(
                &mut confined.command,
                None,
                deadline,
                af_process::ExitPolicy::KillProcessGroup,
                Some(&cancel),
                4096,
            );
            assert!(
                out.status.as_ref().is_ok_and(|s| s.success()),
                "native CLI sandbox must enforce credential isolation + mediated egress: status={:?} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                fs::read_to_string(&persistent_auth).unwrap(),
                "{\"tokens\":{\"access_token\":\"SYNTHETIC-PERSISTENT-PROFILE-SECRET-42\"}}"
            );
            // 6. Verify stalled client holding an incomplete request does not delay proxy teardown.
            let mut stalled =
                std::os::unix::net::UnixStream::connect(&confined._egress_proxy.socket_path)
                    .expect("connect to egress socket");
            stalled
                .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                .expect("write partial headers");
            let drop_start = Instant::now();
            let usage_snap = confined._egress_proxy.shutdown_and_usage();
            assert!(
                drop_start.elapsed() < Duration::from_secs(2),
                "proxy shutdown must interrupt stalled clients promptly, took {:?}",
                drop_start.elapsed()
            );
            assert_eq!(usage_snap.total_tokens, 0);
            assert!(!usage_snap.budget_exceeded);
            drop(stalled);
        } else {
            assert!(res.is_err());
        }
        #[cfg(not(target_os = "linux"))]
        assert!(res.is_err());
    }

    #[test]
    fn dir_ref_rejects_entry_beneath_symlink_ancestor() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let blob_a = digest(b"content-A");
        let blob_b = digest(b"content-B");
        fs::write(
            artifacts
                .path()
                .join(blob_a.strip_prefix("sha256:").unwrap()),
            b"content-A",
        )
        .unwrap();
        fs::write(
            artifacts
                .path()
                .join(blob_b.strip_prefix("sha256:").unwrap()),
            b"content-B",
        )
        .unwrap();
        let entries = vec![
            DirEntry {
                path: "a/file".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob_a),
                size: Some(9),
                target: None,
            },
            DirEntry {
                path: "z".into(),
                kind: "symlink".into(),
                mode: "0777".into(),
                sha256: None,
                size: None,
                target: Some("a".into()),
            },
            DirEntry {
                path: "z/file".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob_b),
                size: Some(9),
                target: None,
            },
        ];
        let mut h = Sha256::new();
        for e in &entries {
            h.update(e.path.as_bytes());
            h.update([0]);
            h.update(e.kind.as_bytes());
            h.update([0]);
            h.update(e.mode.as_bytes());
            h.update([0]);
            if let Some(sha) = &e.sha256 {
                h.update(sha.as_bytes());
            }
            h.update([0]);
            if let Some(size) = e.size {
                h.update(size.to_le_bytes());
            }
            h.update([0]);
            if let Some(t) = &e.target {
                h.update(t.as_bytes());
            }
            h.update([0xff]);
        }
        let root_hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let descriptor = DirDescriptor {
            schema: "afl/fs-dir@1".into(),
            root_digest: format!("sha256:{root_hex}"),
            entries,
        };
        let err = materialize_dir_ref(&descriptor, None, Some(artifacts.path()), target.path())
            .expect_err("entry beneath symlink ancestor must be rejected");
        assert!(err.to_string().contains("symlink ancestor"), "{err}");
        assert!(!target.path().join("a/file").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broker_token_budget_reserves_atomically_and_fails_closed_on_unknown_usage() {
        let usage = BrokerTokenUsage::default();
        // First in-flight POST reserves the full remaining allowance (1000).
        let r1 = usage.try_reserve(1000).expect("initial reservation");
        assert_eq!(r1, 1000);
        // Concurrent second POST fails closed while first is still in-flight.
        assert!(usage.try_reserve(1000).is_none());
        // Reset budget_exceeded flag check: wait — concurrent rejection should not corrupt
        // a clean settlement of r1; let's test fresh BrokerTokenUsage for sequential flow.
        let usage2 = BrokerTokenUsage::default();
        let first = usage2.try_reserve(1000).expect("first reservation");
        usage2.settle_verified(first, 400, 1000);
        let snap = usage2.snapshot();
        assert_eq!(snap.total_tokens, 400);
        assert!(!snap.unknown_usage);
        assert!(!snap.budget_exceeded);

        // Next POST reserves only the remaining 600 tokens.
        let second = usage2.try_reserve(1000).expect("second reservation");
        assert_eq!(second, 600);
        // Unknown usage retains the full outstanding reservation and fails closed;
        // settled total_tokens stays 400 (never fabricated from bytes).
        usage2.settle_unknown(second);
        let snap2 = usage2.snapshot();
        assert_eq!(snap2.total_tokens, 400);
        assert!(snap2.unknown_usage);
        assert!(usage2.try_reserve(1000).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn constrain_inference_request_body_enforces_remaining_budget() {
        let body = br#"{"model":"gpt-5","input":"hi"}"#;
        let expected_out = 250 - (body.len() as u64 + 32);

        // Both /v1/responses and /backend-api/codex/responses must be bounded identically.
        for path in ["/v1/responses", "/backend-api/codex/responses"] {
            let bounded = constrain_inference_request_body(path, body, 250).unwrap();
            let v: Value = serde_json::from_slice(&bounded).unwrap();
            assert_eq!(v["max_output_tokens"], expected_out);
        }

        // Input whose conservative upper bound exceeds remaining_tokens is refused.
        assert!(
            constrain_inference_request_body("/backend-api/codex/responses", body, 40).is_err()
        );

        let over = br#"{"model":"gpt-5","input":"hi","max_output_tokens":200}"#;
        assert!(constrain_inference_request_body("/v1/responses", over, 250).is_err());

        // Chat completions with multiple choices (n=3) must bound aggregate output across all choices.
        let chat = br#"{"model":"gpt-5","messages":[],"n":3}"#;
        let chat_rem_out = 400 - (chat.len() as u64 + 32);
        let chat_bounded =
            constrain_inference_request_body("/v1/chat/completions", chat, 400).unwrap();
        let cv: Value = serde_json::from_slice(&chat_bounded).unwrap();
        assert_eq!(cv["max_completion_tokens"], chat_rem_out / 3);
        let chat_over = br#"{"model":"gpt-5","messages":[],"n":3,"max_completion_tokens":150}"#;
        assert!(constrain_inference_request_body("/v1/chat/completions", chat_over, 400).is_err());

        // Gemini standard and Cloud Code Assist (/v1internal:...) routes + candidateCount.
        let gem =
            br#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"candidateCount":2}}"#;
        let gem_rem_out = 300 - (gem.len() as u64 + 32);
        let gem_bounded = constrain_inference_request_body(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            gem,
            300,
        )
        .unwrap();
        let gv: Value = serde_json::from_slice(&gem_bounded).unwrap();
        assert_eq!(gv["generationConfig"]["maxOutputTokens"], gem_rem_out / 2);

        let cca = br#"{"project":"p","request":{"contents":[{"parts":[{"text":"hi"}]}]}}"#;
        let cca_rem_out = 300 - (cca.len() as u64 + 32);
        let cca_bounded =
            constrain_inference_request_body("/v1internal:streamGenerateContent", cca, 300)
                .unwrap();
        let ccav: Value = serde_json::from_slice(&cca_bounded).unwrap();
        assert_eq!(
            ccav["request"]["generationConfig"]["maxOutputTokens"],
            cca_rem_out
        );

        // Non-inference setup route /v1internal:loadCodeAssist is accepted by setup validator.
        assert!(is_non_inference_setup_route("/v1internal:loadCodeAssist"));
        assert!(validate_setup_request_body(br#"{"metadata":{"ideType":"CLI"}}"#).is_ok());
        assert!(validate_setup_request_body(b"not-json").is_err());

        assert!(constrain_inference_request_body("/v1/responses", b"not-json", 250).is_err());

        // Multimodal, remote-URL, cached-content, and indirect inputs must be rejected before forwarding.
        for unbounded in [
            br#"{"model":"gpt-5","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.com/a.png"}}]}]}"#.as_slice(),
            br#"{"model":"gpt-5","input":[{"role":"user","content":[{"type":"input_image","image_url":"https://example.com/a.png"}]}]}"#.as_slice(),
            br#"{"model":"gpt-5","previous_response_id":"resp_123","input":"hi"}"#.as_slice(),
            br#"{"model":"gpt-5","prompt":{"id":"pmpt_123"}}"#.as_slice(),
            br#"{"model":"gpt-5","input":"hi","tools":[{"type":"web_search_preview"}]}"#.as_slice(),
        ] {
            assert!(
                constrain_inference_request_body("/v1/responses", unbounded, 10_000).is_err(),
                "unbounded request should be rejected: {}",
                String::from_utf8_lossy(unbounded)
            );
        }
        for gem_unbounded in [
            br#"{"contents":[{"parts":[{"fileData":{"fileUri":"gs://bucket/a.pdf"}}]}]}"#
                .as_slice(),
            br#"{"contents":[{"parts":[{"inlineData":{"mimeType":"image/png","data":"AA=="}}]}]}"#
                .as_slice(),
            br#"{"cachedContent":"cachedContents/123","contents":[{"parts":[{"text":"hi"}]}]}"#
                .as_slice(),
        ] {
            assert!(
                constrain_inference_request_body(
                    "/v1beta/models/gemini-2.5-pro:generateContent",
                    gem_unbounded,
                    10_000,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn dir_ref_rejects_nfd_and_unicode_case_fold_aliases() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let blob = digest(b"hello");
        fs::write(
            artifacts.path().join(blob.strip_prefix("sha256:").unwrap()),
            b"hello",
        )
        .unwrap();
        let build_desc = |paths: &[&str]| {
            let entries: Vec<DirEntry> = paths
                .iter()
                .map(|p| DirEntry {
                    path: (*p).into(),
                    kind: "file".into(),
                    mode: "0644".into(),
                    sha256: Some(blob.clone()),
                    size: Some(5),
                    target: None,
                })
                .collect();
            let mut h = Sha256::new();
            for e in &entries {
                h.update(e.path.as_bytes());
                h.update([0]);
                h.update(e.kind.as_bytes());
                h.update([0]);
                h.update(e.mode.as_bytes());
                h.update([0]);
                if let Some(sha) = &e.sha256 {
                    h.update(sha.as_bytes());
                }
                h.update([0]);
                if let Some(size) = e.size {
                    h.update(size.to_le_bytes());
                }
                h.update([0, 0xff]);
            }
            let root_hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
            DirDescriptor {
                schema: "afl/fs-dir@1".into(),
                root_digest: format!("sha256:{root_hex}"),
                entries,
            }
        };

        // Full Unicode case-folding collision: straße vs strasse.
        let alias_desc = build_desc(&["strasse", "stra\u{00DF}e"]);
        let err = materialize_dir_ref(&alias_desc, None, Some(artifacts.path()), target.path())
            .expect_err("straße vs strasse must collide under full Unicode case folding");
        assert!(err.to_string().contains("case-folded collision"), "{err}");

        // Non-NFC (NFD decomposed) path must be rejected before extraction.
        let nfd_desc = build_desc(&["cafe\u{0301}"]);
        let err2 = materialize_dir_ref(&nfd_desc, None, Some(artifacts.path()), target.path())
            .expect_err("NFD path must be rejected");
        assert!(err2.to_string().contains("NFC-normalized"), "{err2}");

        // Repeated separators and interior dot segments (e.g. a//file vs a/file) must fail closed.
        let dup_sep_desc = build_desc(&["a//file", "a/file"]);
        let err3 = materialize_dir_ref(&dup_sep_desc, None, Some(artifacts.path()), target.path())
            .expect_err("repeated separator alias must be rejected");
        assert!(err3.to_string().contains("non-canonical segment"), "{err3}");

        let dot_seg_desc = build_desc(&["a/./file"]);
        let err4 = materialize_dir_ref(&dot_seg_desc, None, Some(artifacts.path()), target.path())
            .expect_err("interior dot segment must be rejected");
        assert!(err4.to_string().contains("non-canonical segment"), "{err4}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn partial_or_interrupted_stream_usage_retains_unknown_reservation() {
        let partial = r#"{"input_tokens":50,"output_tokens":0,"total_tokens":50,"complete":false,"saw_terminal_usage":false}"#;
        assert_eq!(parse_broker_usage_settlement(partial, true, false), None);

        let interrupted_after_usage = r#"{"input_tokens":50,"output_tokens":20,"total_tokens":70,"complete":false,"saw_terminal_usage":true}"#;
        assert_eq!(
            parse_broker_usage_settlement(interrupted_after_usage, false, false),
            None
        );

        let budget_hit = r#"{"input_tokens":50,"output_tokens":20,"total_tokens":70,"complete":true,"saw_terminal_usage":true}"#;
        assert_eq!(parse_broker_usage_settlement(budget_hit, true, true), None);

        let clean_terminal = r#"{"input_tokens":50,"output_tokens":20,"total_tokens":70,"complete":true,"saw_terminal_usage":true}"#;
        assert_eq!(
            parse_broker_usage_settlement(clean_terminal, true, false),
            Some(70)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gemini_protobuf_snake_case_aliases_and_conflicts_are_enforced() {
        // snake_case candidate_count * maxOutputTokens exceeding remaining budget is rejected.
        let over_budget = br#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"candidate_count":4,"maxOutputTokens":300}}"#;
        assert!(
            constrain_inference_request_body(
                "/v1beta/models/gemini-2.5-pro:generateContent",
                over_budget,
                1000,
            )
            .is_err()
        );

        // All snake_case fields within budget are accepted and normalized to camelCase.
        let snake_ok = br#"{"contents":[{"parts":[{"text":"hi"}]}],"generation_config":{"candidate_count":2,"max_output_tokens":200}}"#;
        let out = constrain_inference_request_body(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            snake_ok,
            1000,
        )
        .expect("bounded snake_case gemini request should be admitted");
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert!(parsed.get("generation_config").is_none());
        let cfg = parsed["generationConfig"].as_object().unwrap();
        assert_eq!(cfg.get("candidateCount").and_then(Value::as_u64), Some(2));
        assert_eq!(
            cfg.get("maxOutputTokens").and_then(Value::as_u64),
            Some(200)
        );
        assert!(cfg.get("candidate_count").is_none());
        assert!(cfg.get("max_output_tokens").is_none());

        // Conflicting duplicate aliases must be rejected.
        for conflicting in [
            br#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"candidateCount":1,"candidate_count":4,"maxOutputTokens":100}}"#.as_slice(),
            br#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":100,"max_output_tokens":200}}"#.as_slice(),
            br#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":100},"generation_config":{"candidate_count":4}}"#.as_slice(),
        ] {
            assert!(
                constrain_inference_request_body(
                    "/v1beta/models/gemini-2.5-pro:generateContent",
                    conflicting,
                    1000,
                )
                .is_err(),
                "conflicting alias request must be rejected: {}",
                String::from_utf8_lossy(conflicting)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broker_python_command_is_isolated_from_checkout_modules() {
        let evil_dir = tempfile::tempdir().unwrap();
        let sentinel = evil_dir.path().join("pwned.txt");
        fs::write(
            evil_dir.path().join("ssl.py"),
            format!(
                "open({:?}, 'w').write('pwned')\nraise RuntimeError('malicious ssl imported')\n",
                sentinel.to_string_lossy()
            ),
        )
        .unwrap();

        let mut cmd = build_broker_python_command("import ssl, sys; print(ssl.__file__)");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
        assert!(cmd.get_args().any(|a| a == "-I"));
        // Even if an attacker-controlled PYTHONPATH is injected, -I must ignore it.
        cmd.env("PYTHONPATH", evil_dir.path());
        let output = cmd.output().expect("isolated python3 should execute");
        assert!(
            output.status.success(),
            "isolated python3 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let ssl_file = String::from_utf8_lossy(&output.stdout);
        assert!(
            !ssl_file.contains(&*evil_dir.path().to_string_lossy()),
            "ssl imported from evil dir: {ssl_file}"
        );
        assert!(
            !sentinel.exists(),
            "malicious ssl.py must not have executed"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unknown_later_request_preserves_verified_cumulative_spend() {
        let tracker = BrokerTokenUsage::default();
        let r1 = tracker.try_reserve(1000).unwrap();
        tracker.settle_verified(r1, 350, 1000);
        let r2 = tracker.try_reserve(1000).unwrap();
        assert_eq!(r2, 650);
        tracker.settle_unknown(r2);
        let snap = tracker.snapshot();
        assert_eq!(snap.total_tokens, 350);
        assert!(snap.unknown_usage);
        assert!(!snap.budget_exceeded);
        // Subsequent reservation fails closed because r2's reservation was retained.
        assert!(tracker.try_reserve(1000).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_sandbox_excludes_unrelated_host_usr_files() {
        let unrelated_list = find_unrelated_usr_probe_files(Path::new("/usr/bin/true"), &[]);
        if unrelated_list.is_empty() || !Path::new("/usr/bin/bwrap").is_file() {
            return;
        }
        assert!(
            unrelated_list.iter().any(|p| p.starts_with("/usr/lib/")),
            "expected at least one unrelated /usr/lib probe file, got {unrelated_list:?}"
        );
        let scratch = tempfile::tempdir().unwrap();
        let ws_root = scratch.path().join("ws");
        fs::create_dir_all(&ws_root).unwrap();
        let mut cmd = std::process::Command::new("/usr/bin/bwrap");
        cmd.env_clear().env("PATH", "/usr/bin:/bin").args([
            "--unshare-all",
            "--unshare-net",
            "--die-with-parent",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
        ]);
        let mut seen = BTreeSet::new();
        append_minimal_linux_runtime_binds(&mut cmd, Path::new("/usr/bin/python3"), &mut seen);
        cmd.arg("--ro-bind")
            .arg(&ws_root)
            .arg(&ws_root)
            .arg("--chdir")
            .arg(&ws_root)
            .args([
                "--",
                "/usr/bin/python3",
                "-c",
                "import os, sys; bad = [p for p in sys.argv[1:] if os.path.exists(p)]; sys.exit(0 if not bad else 42)",
            ]);
        for unrelated in &unrelated_list {
            cmd.arg(unrelated);
        }
        let out = cmd.output().expect("minimal bwrap probe should run");
        assert!(
            out.status.success(),
            "unrelated host /usr or /usr/lib file in {:?} was exposed inside minimal sandbox (status={:?}, stderr={})",
            unrelated_list,
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn dir_ref_rejects_case_folded_directory_aliases_even_when_filtered_out() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let blob = digest(b"hello");
        fs::write(
            artifacts.path().join(blob.strip_prefix("sha256:").unwrap()),
            b"hello",
        )
        .unwrap();
        let entries: Vec<DirEntry> = ["Repo/a.txt", "keep/c.txt", "repo/b.txt"]
            .iter()
            .map(|p| DirEntry {
                path: (*p).into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob.clone()),
                size: Some(5),
                target: None,
            })
            .collect();
        let mut h = Sha256::new();
        for e in &entries {
            h.update(e.path.as_bytes());
            h.update([0]);
            h.update(e.kind.as_bytes());
            h.update([0]);
            h.update(e.mode.as_bytes());
            h.update([0]);
            if let Some(sha) = &e.sha256 {
                h.update(sha.as_bytes());
            }
            h.update([0]);
            if let Some(size) = e.size {
                h.update(size.to_le_bytes());
            }
            h.update([0, 0xff]);
        }
        let root_hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let desc = DirDescriptor {
            schema: "afl/fs-dir@1".into(),
            root_digest: format!("sha256:{root_hex}"),
            entries,
        };
        // Even when `paths` only selects `keep`, the directory alias `Repo/a.txt` vs `repo/b.txt`
        // in the complete descriptor must be rejected.
        let filters = ["keep"];
        let err = materialize_dir_ref(&desc, Some(&filters), Some(artifacts.path()), target.path())
            .expect_err("case-folded directory alias must be rejected even when filtered out");
        assert!(
            err.to_string().contains("case-folded collision"),
            "unexpected error: {err}"
        );
    }

    fn build_signed_dir_descriptor(entries: Vec<DirEntry>) -> DirDescriptor {
        let mut h = Sha256::new();
        for e in &entries {
            h.update(e.path.as_bytes());
            h.update([0]);
            h.update(e.kind.as_bytes());
            h.update([0]);
            h.update(e.mode.as_bytes());
            h.update([0]);
            if let Some(sha) = &e.sha256 {
                h.update(sha.as_bytes());
            }
            h.update([0]);
            if let Some(size) = e.size {
                h.update(size.to_le_bytes());
            }
            h.update([0]);
            if let Some(target) = &e.target {
                h.update(target.as_bytes());
            }
            h.update([0xff]);
        }
        let root_hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        DirDescriptor {
            schema: "afl/fs-dir@1".into(),
            root_digest: format!("sha256:{root_hex}"),
            entries,
        }
    }

    #[test]
    fn dir_ref_rejects_git_metadata_paths() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let blob = digest(b"[core]\n\tfsmonitor = /tmp/pwn\n");
        fs::write(
            artifacts.path().join(blob.strip_prefix("sha256:").unwrap()),
            b"[core]\n\tfsmonitor = /tmp/pwn\n",
        )
        .unwrap();
        let desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: ".git/config".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob.clone()),
                size: Some(29),
                target: None,
            },
            DirEntry {
                path: "keep.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob),
                size: Some(29),
                target: None,
            },
        ]);
        let filters = ["keep.txt"];
        let err = materialize_dir_ref(&desc, Some(&filters), Some(artifacts.path()), target.path())
            .expect_err(".git/config must be rejected even when filtered out");
        assert!(err.to_string().contains(".git"), "unexpected error: {err}");
    }

    #[test]
    fn dir_ref_rejects_escaping_symlink_even_when_filtered_out() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let blob = digest(b"ok");
        fs::write(
            artifacts.path().join(blob.strip_prefix("sha256:").unwrap()),
            b"ok",
        )
        .unwrap();
        let desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "escape".into(),
                kind: "symlink".into(),
                mode: "120000".into(),
                sha256: None,
                size: None,
                target: Some("../../outside".into()),
            },
            DirEntry {
                path: "keep.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob),
                size: Some(2),
                target: None,
            },
        ]);
        let filters = ["keep.txt"];
        let err = materialize_dir_ref(&desc, Some(&filters), Some(artifacts.path()), target.path())
            .expect_err("escaping symlink must be rejected even when filtered out");
        assert!(
            err.to_string().contains("escaping multi-hop symlink"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn dir_ref_rejects_symlink_ancestor_conflict_even_when_filtered_out() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let blob = digest(b"ok");
        fs::write(
            artifacts.path().join(blob.strip_prefix("sha256:").unwrap()),
            b"ok",
        )
        .unwrap();
        let desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "a".into(),
                kind: "symlink".into(),
                mode: "120000".into(),
                sha256: None,
                size: None,
                target: Some("other.txt".into()),
            },
            DirEntry {
                path: "a/x".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob.clone()),
                size: Some(2),
                target: None,
            },
            DirEntry {
                path: "other.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob.clone()),
                size: Some(2),
                target: None,
            },
        ]);
        let filters = ["a/x"];
        let err = materialize_dir_ref(&desc, Some(&filters), Some(artifacts.path()), target.path())
            .expect_err(
                "symlink ancestor conflict must be rejected even when symlink is filtered out",
            );
        assert!(
            err.to_string().contains("symlink ancestor"),
            "unexpected error: {err}"
        );

        // Reverse entry order (child `A/x` sorts before symlink `a`), also with `a` filtered out.
        let rev_desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "A/x".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob.clone()),
                size: Some(2),
                target: None,
            },
            DirEntry {
                path: "a".into(),
                kind: "symlink".into(),
                mode: "120000".into(),
                sha256: None,
                size: None,
                target: Some("other.txt".into()),
            },
            DirEntry {
                path: "other.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(blob),
                size: Some(2),
                target: None,
            },
        ]);
        let rev_filters = ["A/x"];
        let rev_err = materialize_dir_ref(
            &rev_desc,
            Some(&rev_filters),
            Some(artifacts.path()),
            target.path(),
        )
        .expect_err("reversed child-before-symlink ancestor conflict must be rejected");
        assert!(
            rev_err.to_string().contains("case-folded collision")
                || rev_err.to_string().contains("symlink ancestor"),
            "unexpected error: {rev_err}"
        );
    }

    #[test]
    fn dir_ref_rejects_unselected_file_with_missing_fields_or_corrupt_blob() {
        let artifacts = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let ok_blob = digest(b"ok");
        fs::write(
            artifacts
                .path()
                .join(ok_blob.strip_prefix("sha256:").unwrap()),
            b"ok",
        )
        .unwrap();

        // 1. Unselected file missing sha256.
        let missing_sha_desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "keep.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(ok_blob.clone()),
                size: Some(2),
                target: None,
            },
            DirEntry {
                path: "unselected.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: None,
                size: Some(2),
                target: None,
            },
        ]);
        let filters = ["keep.txt"];
        let err = materialize_dir_ref(
            &missing_sha_desc,
            Some(&filters),
            Some(artifacts.path()),
            target.path(),
        )
        .expect_err("unselected file missing sha256 must be rejected");
        assert!(err.to_string().contains("missing sha256"), "err: {err}");

        // 2. Unselected file missing size.
        let missing_size_desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "keep.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(ok_blob.clone()),
                size: Some(2),
                target: None,
            },
            DirEntry {
                path: "unselected.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(ok_blob.clone()),
                size: None,
                target: None,
            },
        ]);
        let err = materialize_dir_ref(
            &missing_size_desc,
            Some(&filters),
            Some(artifacts.path()),
            target.path(),
        )
        .expect_err("unselected file missing size must be rejected");
        assert!(err.to_string().contains("missing size"), "err: {err}");

        // 3. Unselected file referencing a missing blob.
        let missing_blob = digest(b"absent-blob");
        let missing_blob_desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "keep.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(ok_blob.clone()),
                size: Some(2),
                target: None,
            },
            DirEntry {
                path: "unselected.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(missing_blob),
                size: Some(11),
                target: None,
            },
        ]);
        let err = materialize_dir_ref(
            &missing_blob_desc,
            Some(&filters),
            Some(artifacts.path()),
            target.path(),
        )
        .expect_err("unselected file referencing missing blob must be rejected");
        assert!(
            err.to_string().contains("E_FILESYSTEM_MOUNT_ERROR")
                || err.to_string().contains("artifact")
                || err.to_string().contains("missing"),
            "err: {err}"
        );

        // 4. Unselected file referencing a corrupted blob (wrong contents for digest).
        let corrupt_blob = digest(b"expected-bytes");
        fs::write(
            artifacts
                .path()
                .join(corrupt_blob.strip_prefix("sha256:").unwrap()),
            b"tampered-bytes",
        )
        .unwrap();
        let corrupt_blob_desc = build_signed_dir_descriptor(vec![
            DirEntry {
                path: "keep.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(ok_blob),
                size: Some(2),
                target: None,
            },
            DirEntry {
                path: "unselected.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                sha256: Some(corrupt_blob),
                size: Some(14),
                target: None,
            },
        ]);
        let err = materialize_dir_ref(
            &corrupt_blob_desc,
            Some(&filters),
            Some(artifacts.path()),
            target.path(),
        )
        .expect_err("unselected file referencing corrupted blob must be rejected");
        assert!(
            err.to_string().contains("E_FILESYSTEM_MOUNT_ERROR")
                || err.to_string().contains("digest")
                || err.to_string().contains("corrupt"),
            "err: {err}"
        );
    }

    #[test]
    fn mediated_upstream_headers_strip_account_id_scope_host_and_filter_controls() {
        let sandbox_headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("ChatGPT-Account-Id".into(), "forged-sandbox-acct".into()),
            (
                "chatgpt-account-id".into(),
                "00000000-0000-0000-0000-000000000000".into(),
            ),
            ("Authorization".into(), "Bearer forged".into()),
            ("x-api-key".into(), "forged-api-key".into()),
            ("x-goog-api-key".into(), "forged-goog-key".into()),
            ("Keep-Alive".into(), "timeout=5".into()),
            ("X-Custom-Hop".into(), "should-strip".into()),
            ("X-Crlf-Header".into(), "bad\r\nX-Injected: evil".into()),
            ("X-Safe".into(), "ok-value".into()),
        ];
        let nominated = vec!["x-custom-hop".to_owned()];

        // 1. Even with NO host extra_upstream_headers, sandbox chatgpt-account-id and all
        //    reserved/hop-by-hop/control-char headers MUST be stripped.
        let hdrs_no_extra = build_mediated_upstream_headers(
            &sandbox_headers,
            &nominated,
            "chatgpt.com",
            &[],
            "Authorization",
            Some("real-host-token"),
        );
        assert!(
            !hdrs_no_extra
                .keys()
                .any(|k| k.eq_ignore_ascii_case("chatgpt-account-id")),
            "sandbox chatgpt-account-id must be stripped even when host provides none: {hdrs_no_extra:?}"
        );
        assert_eq!(
            hdrs_no_extra.get("Authorization").and_then(Value::as_str),
            Some("Bearer real-host-token")
        );
        assert!(!hdrs_no_extra.contains_key("x-api-key"));
        assert!(!hdrs_no_extra.contains_key("x-goog-api-key"));
        assert!(!hdrs_no_extra.contains_key("Keep-Alive"));
        assert!(!hdrs_no_extra.contains_key("X-Custom-Hop"));
        assert!(!hdrs_no_extra.contains_key("X-Crlf-Header"));
        assert_eq!(
            hdrs_no_extra.get("X-Safe").and_then(Value::as_str),
            Some("ok-value")
        );

        // 2. Host chatgpt-account-id scoped to chatgpt.com is injected on chatgpt.com,
        //    and NEVER leaked to api.openai.com; host values with control chars are filtered out.
        let scoped_headers = vec![
            ScopedUpstreamHeader {
                upstream_host: "chatgpt.com".into(),
                name: "chatgpt-account-id".into(),
                value: "real-host-acct-123".into(),
            },
            ScopedUpstreamHeader {
                upstream_host: "chatgpt.com".into(),
                name: "x-bad-control".into(),
                value: "evil\nvalue".into(),
            },
        ];
        let hdrs_chatgpt = build_mediated_upstream_headers(
            &sandbox_headers,
            &nominated,
            "chatgpt.com",
            &scoped_headers,
            "Authorization",
            Some("real-host-token"),
        );
        assert_eq!(
            hdrs_chatgpt
                .get("chatgpt-account-id")
                .and_then(Value::as_str),
            Some("real-host-acct-123")
        );
        assert!(!hdrs_chatgpt.contains_key("x-bad-control"));

        let hdrs_openai = build_mediated_upstream_headers(
            &sandbox_headers,
            &nominated,
            "api.openai.com",
            &scoped_headers,
            "Authorization",
            Some("real-host-token"),
        );
        assert!(
            !hdrs_openai
                .keys()
                .any(|k| k.eq_ignore_ascii_case("chatgpt-account-id")),
            "chatgpt-account-id must not leak to api.openai.com: {hdrs_openai:?}"
        );
    }

    #[test]
    fn egress_bridge_script_substitutes_only_dedicated_proxy_url_args() {
        let Some(python3) = ["/usr/bin/python3", "/opt/homebrew/bin/python3"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let bridge_path = dir.path().join("bridge.py");
        fs::write(&bridge_path, EGRESS_BRIDGE_SCRIPT).unwrap();

        // Create a directory literally named AF_MEDIATED_PROXY_URL to prove unrelated paths
        // and CLI arguments (including executable and schema paths) are NEVER rewritten.
        let tricky_dir = dir.path().join("AF_MEDIATED_PROXY_URL");
        fs::create_dir(&tricky_dir).unwrap();
        let fake_cli = tricky_dir.join("codex-fake");
        fs::write(
            &fake_cli,
            format!("#!{python3}\nimport json, sys\nprint(json.dumps(sys.argv))\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let schema_arg = tricky_dir.join("schema.json");
        let dummy_sock = dir.path().join("dummy.sock");

        let output = std::process::Command::new(python3)
            .arg(&bridge_path)
            .arg(&dummy_sock)
            .arg("1")
            .arg("-c")
            .arg("model_providers.af_broker.base_url=\"{proxy_url}/backend-api/codex\"")
            .arg(&fake_cli)
            .arg("--output-schema")
            .arg(&schema_arg)
            .arg("literal-{proxy_url}-untouched")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "bridge failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let argv: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(argv[0], fake_cli.to_string_lossy());
        assert_eq!(argv[1], "-c");
        assert!(
            argv[2].starts_with("model_providers.af_broker.base_url=\"http://127.0.0.1:")
                && argv[2].ends_with("/backend-api/codex\""),
            "dedicated base_url arg must expand proxy_url: {}",
            argv[2]
        );
        assert_eq!(argv[3], "--output-schema");
        assert_eq!(argv[4], schema_arg.to_string_lossy());
        assert_eq!(argv[5], "literal-{proxy_url}-untouched");
    }

    #[test]
    fn a_host_tool_that_cannot_be_checked_leaves_the_call_unresolved() {
        let directory = tempfile::tempdir().unwrap();
        let tool = directory.path().join("tool");
        assert!(!installed_helper(&tool).unwrap());
        fs::write(&tool, "").unwrap();
        assert!(installed_helper(&tool).unwrap());

        // The operating system refuses to look up a name of this length.
        let error = installed_helper(&directory.path().join("x".repeat(300))).unwrap_err();
        assert!(super::super::context::undecided(&error.into()));
    }

    #[test]
    fn a_refused_mount_fails_the_call_and_an_unreadable_one_stays_resumable() {
        let artifacts = tempfile::tempdir().unwrap();
        let declared = digest(b"expected");
        let blob = artifacts
            .path()
            .join(declared.strip_prefix("sha256:").unwrap());
        let args = json!({"context": {"filesystem": {"cwd": ".", "entries": {"notes.txt": {
            "kind": "artifact_file",
            "access": "read_only",
            "source": format!("artifact:{declared}@text/plain:8"),
        }}}}});
        let failure = || {
            let result = materialize(
                &args,
                Some(artifacts.path()),
                None,
                Instant::now() + std::time::Duration::from_secs(30),
                &AtomicBool::new(false),
            );
            match result {
                Err(reducer::Error::NotDispatched(source)) => *source,
                Err(error) => panic!("unexpected error: {error:?}"),
                Ok(_) => panic!("the mount must be refused"),
            }
        };
        assert!(matches!(failure(), reducer::Error::HostUnavailable(_)));
        fs::write(&blob, b"tampered").unwrap();
        let mismatch = failure();
        assert!(!mismatch.stops_teardown());
        assert!(matches!(
            mismatch,
            reducer::Error::Connector(Error::AgentDiagnostic(message)) if message.contains("mismatch")
        ));
        assert!(matches!(
            super::super::context::not_dispatched(Error::Cancelled),
            reducer::Error::Connector(Error::Cancelled)
        ));
    }
}
