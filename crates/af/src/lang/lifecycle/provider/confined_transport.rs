//! Separated host-managed provider transport channel for `context.filesystem`.
//!
//! Architecture:
//! - **Confined worker (inside Linux `bwrap --unshare-all --unshare-net`)**:
//!   Runs with zero provider credentials, zero host environment, zero network,
//!   a kernel read-only bind mount of `<attempt_root>`, and a private writable
//!   `$TMPDIR` (`isolated_scratch`). Executes strictly read-only workspace
//!   inspection actions (`list_dir`, `read_file`, `search_text`) inside
//!   `AF_CONFINED_WORKSPACE_ROOT` and calls the host for LLM inference turns
//!   exclusively over a host-owned per-attempt Unix domain socket (`AF_UNIX`)
//!   authenticated by an ephemeral per-attempt capability token.
//! - **Host transport server (outside `bwrap`)**:
//!   Listens on `<isolated_scratch>/af-transport.sock` (mode `0600`), validates
//!   the per-attempt token in constant time, enforces request size and turn
//!   ceilings, invokes the admitted host provider in strictly tool-less,
//!   zero-filesystem mode using host-held credentials, redacts any leaked auth
//!   material, and tracks real host-observed token usage across all turns.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::filesystem::{MaterializedWorkspace, build_confined_command};

pub(super) const ENV_SOCKET: &str = "AF_CONFINED_TRANSPORT_SOCKET";
pub(super) const ENV_TOKEN: &str = "AF_CONFINED_TRANSPORT_TOKEN";
pub(super) const ENV_WORKSPACE_ROOT: &str = "AF_CONFINED_WORKSPACE_ROOT";
pub(super) const ENV_PROVIDER: &str = "AF_CONFINED_PROVIDER";

const SOCKET_FILENAME: &str = "af-transport.sock";
const MAX_HOST_TURNS: usize = 16;
const MAX_TOOL_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_READ_LINES: usize = 400;
const MAX_SEARCH_MATCHES: usize = 100;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;
const MAX_SEARCH_FILES: usize = 1024;

#[derive(Debug, Clone)]
pub(super) struct HostTurnResult {
    pub(super) reply: String,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
}

#[derive(Debug, Clone)]
pub(super) struct ConfinedExecution {
    pub(super) reply: String,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) turns: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TransportRequest {
    token: String,
    prompt: String,
    schema: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TransportResponse {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn generate_ephemeral_token() -> Result<String, Error> {
    let mut raw = [0_u8; 32];
    getrandom::fill(&mut raw).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: unable to generate ephemeral confined transport token"
                .into(),
        )
    })?;
    let mut hex = String::with_capacity(64);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn resolve_transport_program(custom: Option<&Path>) -> Result<(PathBuf, bool), Error> {
    if let Some(path) = custom {
        super::super::local_git::verify_program(path).map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: confined_transport must be a canonical host-controlled executable"
                    .into(),
            )
        })?;
        return Ok((path.to_path_buf(), true));
    }
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|_| {
            Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: unable to resolve canonical af executable for confined worker"
                    .into(),
            )
        })?;
    super::super::local_git::verify_program(&exe).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: af executable for confined worker must be host-controlled"
                .into(),
        )
    })?;
    Ok((exe, false))
}

/// Run a filesystem-enabled turn using the separated host-managed provider
/// transport channel over a per-attempt Unix domain socket (`AF_UNIX`).
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub(super) fn run_confined_with_host_transport<F>(
    provider_name: &str,
    transport_program: Option<&Path>,
    workspace: &MaterializedWorkspace,
    prompt: &str,
    schema: &Value,
    max_request_bytes: usize,
    max_input_tokens: u64,
    max_output_tokens: u64,
    max_stream_bytes: usize,
    deadline: Instant,
    cancellation: &AtomicBool,
    mut host_turn: F,
) -> Result<ConfinedExecution, Error>
where
    F: FnMut(&str, &Value) -> Result<HostTurnResult, Error> + Send,
{
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    let (program, is_custom) = resolve_transport_program(transport_program)?;
    let isolated_scratch = tempfile::tempdir().map_err(|_| Error::ConfinementUnavailable)?;
    let isolated_schema = isolated_scratch.path().join("schema.json");
    let schema_bytes = serde_json::to_vec(schema).map_err(|_| Error::InvalidDeclaration)?;
    fs::write(&isolated_schema, &schema_bytes).map_err(|_| Error::ConfinementUnavailable)?;

    let socket_path = isolated_scratch.path().join(SOCKET_FILENAME);
    let token = generate_ephemeral_token()?;
    let listener = UnixListener::bind(&socket_path).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: failed to bind host-managed confined transport socket"
                .into(),
        )
    })?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: failed to restrict confined transport socket permissions"
                .into(),
        )
    })?;
    listener.set_nonblocking(true).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: failed to configure confined transport socket".into(),
        )
    })?;

    let mut command =
        build_confined_command(&program, workspace, isolated_scratch.path(), deadline, cancellation)?;
    command
        .env(ENV_SOCKET, &socket_path)
        .env(ENV_TOKEN, &token)
        .env(ENV_WORKSPACE_ROOT, &workspace.root_path)
        .env(ENV_PROVIDER, provider_name);
    if !is_custom {
        command.args(["lang", "internal-confined-worker"]);
    }
    command
        .arg("--schema")
        .arg(&isolated_schema)
        .arg("--provider")
        .arg(provider_name);

    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_server);
    let expected_token = token.clone();
    let max_frame_bytes = max_request_bytes.clamp(4096, af_connector::protocol::MAX_FRAME_BYTES);

    let (capture, host_outcome) = std::thread::scope(|scope| {
        let server = scope.spawn(move || -> Result<(u64, u64, usize), Error> {
            let mut total_input = 0_u64;
            let mut total_output = 0_u64;
            let mut turns = 0_usize;
            let mut fatal_error: Option<Error> = None;

            while !stop_flag.load(Ordering::Relaxed)
                && !cancellation.load(Ordering::Relaxed)
                && Instant::now() < deadline
            {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let _ = stream.set_read_timeout(Some(remaining));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

                        let resp = handle_transport_connection(
                            &mut stream,
                            &expected_token,
                            max_frame_bytes,
                            &mut turns,
                            &mut total_input,
                            &mut total_output,
                            max_input_tokens,
                            max_output_tokens,
                            &mut host_turn,
                            &mut fatal_error,
                        );
                        if let Ok(encoded) = serde_json::to_vec(&resp) {
                            let _ = stream.write_all(&encoded);
                            let _ = stream.write_all(b"\n");
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
            if let Some(err) = fatal_error {
                return Err(err);
            }
            Ok((total_input, total_output, turns))
        });

        let capture = run_supervised_captured_bounded_until(
            &mut command,
            Some(prompt.as_bytes().to_vec()),
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(cancellation),
            max_stream_bytes,
        );
        stop_server.store(true, Ordering::Relaxed);
        let host_outcome = server.join().unwrap_or_else(|_| {
            Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: host confined transport server panicked".into(),
            ))
        });
        (capture, host_outcome)
    });

    workspace.verify_integrity()?;
    let (input_tokens, output_tokens, turns) = host_outcome?;
    if !capture.status.as_ref().is_ok_and(|exit| exit.success()) || capture.truncation.is_truncated()
    {
        let stderr = String::from_utf8_lossy(&capture.stderr).trim().to_string();
        if !stderr.is_empty() && !af_telemetry::redact::carries_auth_material(stderr.as_bytes()) {
            return Err(Error::AgentDiagnostic(format!(
                "confined workspace worker failed: {stderr}"
            )));
        }
        return Err(Error::InvalidResult);
    }
    if turns == 0 {
        return Err(Error::InvalidResult);
    }
    let reply = String::from_utf8(capture.stdout)
        .map_err(|_| Error::InvalidResult)?
        .trim()
        .to_string();
    if reply.is_empty() || af_telemetry::redact::carries_auth_material(reply.as_bytes()) {
        return Err(Error::InvalidResult);
    }
    Ok(ConfinedExecution {
        reply,
        input_tokens,
        output_tokens,
        turns,
    })
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
pub(super) fn run_confined_with_host_transport<F>(
    _provider_name: &str,
    _transport_program: Option<&Path>,
    _workspace: &MaterializedWorkspace,
    _prompt: &str,
    _schema: &Value,
    _max_request_bytes: usize,
    _max_input_tokens: u64,
    _max_output_tokens: u64,
    _max_stream_bytes: usize,
    _deadline: Instant,
    _cancellation: &AtomicBool,
    _host_turn: F,
) -> Result<ConfinedExecution, Error>
where
    F: FnMut(&str, &Value) -> Result<HostTurnResult, Error> + Send,
{
    Err(Error::AgentDiagnostic(
        "E_FILESYSTEM_MOUNT_ERROR: separated confined transport is only available on Linux".into(),
    ))
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn handle_transport_connection<F>(
    stream: &mut std::os::unix::net::UnixStream,
    expected_token: &str,
    max_frame_bytes: usize,
    turns: &mut usize,
    total_input: &mut u64,
    total_output: &mut u64,
    max_input_tokens: u64,
    max_output_tokens: u64,
    host_turn: &mut F,
    fatal_error: &mut Option<Error>,
) -> TransportResponse
where
    F: FnMut(&str, &Value) -> Result<HostTurnResult, Error>,
{
    let mut limited = stream.take((max_frame_bytes + 1) as u64);
    let mut line = String::new();
    let mut reader = BufReader::new(&mut limited);
    if reader.read_line(&mut line).is_err() || line.len() > max_frame_bytes {
        return TransportResponse {
            ok: false,
            reply: None,
            error: Some("request exceeded transport frame limit".into()),
        };
    }
    let req: TransportRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(_) => {
            return TransportResponse {
                ok: false,
                reply: None,
                error: Some("malformed transport request".into()),
            };
        }
    };
    if !constant_time_eq(req.token.as_bytes(), expected_token.as_bytes()) {
        return TransportResponse {
            ok: false,
            reply: None,
            error: Some("unauthorized transport token".into()),
        };
    }
    if *turns >= MAX_HOST_TURNS {
        return TransportResponse {
            ok: false,
            reply: None,
            error: Some("confined transport turn ceiling exceeded".into()),
        };
    }
    *turns += 1;
    match host_turn(&req.prompt, &req.schema) {
        Ok(turn) => {
            let next_in = total_input.checked_add(turn.input_tokens);
            let next_out = total_output.checked_add(turn.output_tokens);
            let Some((in_sum, out_sum)) = next_in.zip(next_out) else {
                *fatal_error = Some(Error::InvalidResult);
                return TransportResponse {
                    ok: false,
                    reply: None,
                    error: Some("token usage overflow".into()),
                };
            };
            if in_sum > max_input_tokens || out_sum > max_output_tokens {
                *fatal_error = Some(Error::InvalidResult);
                return TransportResponse {
                    ok: false,
                    reply: None,
                    error: Some("host token ceiling exceeded".into()),
                };
            }
            *total_input = in_sum;
            *total_output = out_sum;
            if af_telemetry::redact::carries_auth_material(turn.reply.as_bytes()) {
                *fatal_error = Some(Error::InvalidResult);
                return TransportResponse {
                    ok: false,
                    reply: None,
                    error: Some("provider reply carried auth material".into()),
                };
            }
            TransportResponse {
                ok: true,
                reply: Some(turn.reply),
                error: None,
            }
        }
        Err(err) => {
            let msg = format!("{err:?}");
            *fatal_error = Some(err);
            TransportResponse {
                ok: false,
                reply: None,
                error: Some(msg),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Confined workspace worker (`af lang internal-confined-worker`)
// Runs strictly inside `bwrap --unshare-all --unshare-net` with ZERO
// credentials and ZERO network, communicating with the host solely via
// `AF_CONFINED_TRANSPORT_SOCKET`.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum WorkerAction {
    ListDir {
        path: String,
    },
    ReadFile {
        path: String,
        #[serde(default)]
        offset_lines: usize,
        #[serde(default = "default_read_lines")]
        max_lines: usize,
    },
    SearchText {
        path: String,
        query: String,
        #[serde(default = "default_search_matches")]
        max_matches: usize,
    },
    Final {
        result: Value,
    },
}

fn default_read_lines() -> usize {
    200
}

fn default_search_matches() -> usize {
    50
}

fn step_envelope_schema(final_schema: &Value) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["action"],
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list_dir", "read_file", "search_text", "final"]
            },
            "path": { "type": "string" },
            "offset_lines": { "type": "integer", "minimum": 0 },
            "max_lines": { "type": "integer", "minimum": 1, "maximum": MAX_READ_LINES },
            "query": { "type": "string" },
            "max_matches": { "type": "integer", "minimum": 1, "maximum": MAX_SEARCH_MATCHES },
            "result": final_schema
        }
    })
}

fn resolve_confined_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    let candidate = if trimmed.is_empty() || trimmed == "." {
        root.to_path_buf()
    } else {
        let rel_path = Path::new(trimmed);
        if rel_path.is_absolute() {
            return Err("absolute paths are forbidden inside confined workspace".into());
        }
        for comp in rel_path.components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err("path traversal outside confined workspace is forbidden".into());
            }
        }
        root.join(rel_path)
    };
    let canonical_root = fs::canonicalize(root).map_err(|_| "invalid workspace root".to_string())?;
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|_| format!("path not found: {trimmed}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("symlink escape outside confined workspace is forbidden".into());
    }
    Ok(canonical_target)
}

fn execute_worker_action(root: &Path, action: &WorkerAction) -> Result<String, String> {
    match action {
        WorkerAction::ListDir { path } => {
            let target = resolve_confined_path(root, path)?;
            let mut entries = Vec::new();
            let rd = fs::read_dir(&target).map_err(|e| format!("read_dir failed: {e}"))?;
            for entry in rd {
                if entries.len() >= MAX_LIST_ENTRIES {
                    entries.push("... (truncated)".into());
                    break;
                }
                let Ok(entry) = entry else { continue };
                let name = entry.file_name().to_string_lossy().into_owned();
                let suffix = match entry.file_type() {
                    Ok(ft) if ft.is_dir() => "/",
                    Ok(ft) if ft.is_symlink() => "@",
                    _ => "",
                };
                entries.push(format!("{name}{suffix}"));
            }
            entries.sort();
            Ok(truncate_utf8(&entries.join("\n"), MAX_TOOL_OUTPUT_BYTES))
        }
        WorkerAction::ReadFile {
            path,
            offset_lines,
            max_lines,
        } => {
            let target = resolve_confined_path(root, path)?;
            let meta = fs::metadata(&target).map_err(|e| format!("metadata failed: {e}"))?;
            if !meta.is_file() {
                return Err("target is not a regular file".into());
            }
            let content = fs::read_to_string(&target).map_err(|e| format!("read failed: {e}"))?;
            let limit = (*max_lines).clamp(1, MAX_READ_LINES);
            let lines: Vec<String> = content
                .lines()
                .enumerate()
                .skip(*offset_lines)
                .take(limit)
                .map(|(idx, line)| format!("{}: {line}", idx + 1))
                .collect();
            Ok(truncate_utf8(&lines.join("\n"), MAX_TOOL_OUTPUT_BYTES))
        }
        WorkerAction::SearchText {
            path,
            query,
            max_matches,
        } => {
            if query.is_empty() {
                return Err("search query must not be empty".into());
            }
            let canonical_root =
                fs::canonicalize(root).map_err(|_| "invalid workspace root".to_string())?;
            let target = resolve_confined_path(root, path)?;
            let limit = (*max_matches).clamp(1, MAX_SEARCH_MATCHES);
            let mut matches = Vec::new();
            let mut stack = vec![target];
            let mut files_scanned = 0_usize;
            while let Some(cur) = stack.pop() {
                if matches.len() >= limit || files_scanned >= MAX_SEARCH_FILES {
                    break;
                }
                let Ok(meta) = fs::symlink_metadata(&cur) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    if let Ok(rd) = fs::read_dir(&cur) {
                        let mut children: Vec<PathBuf> =
                            rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
                        children.sort();
                        for child in children.into_iter().rev() {
                            stack.push(child);
                        }
                    }
                } else if meta.is_file() && meta.len() <= MAX_SEARCH_FILE_BYTES {
                    files_scanned += 1;
                    if let Ok(content) = fs::read_to_string(&cur) {
                        let rel = cur
                            .strip_prefix(&canonical_root)
                            .unwrap_or(&cur)
                            .to_string_lossy()
                            .into_owned();
                        for (idx, line) in content.lines().enumerate() {
                            if line.contains(query.as_str()) {
                                matches.push(format!("{rel}:{}: {line}", idx + 1));
                                if matches.len() >= limit {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Ok(truncate_utf8(&matches.join("\n"), MAX_TOOL_OUTPUT_BYTES))
        }
        WorkerAction::Final { .. } => Ok(String::new()),
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... (truncated)", &text[..end])
}

#[cfg(target_os = "linux")]
fn call_host_transport(
    socket_path: &Path,
    token: &str,
    prompt: &str,
    schema: &Value,
) -> Result<String, String> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("failed to connect to host transport socket: {e}"))?;
    let req = TransportRequest {
        token: token.to_string(),
        prompt: prompt.to_string(),
        schema: schema.clone(),
    };
    let mut encoded = serde_json::to_vec(&req).map_err(|e| format!("encode request: {e}"))?;
    encoded.push(b'\n');
    stream
        .write_all(&encoded)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write transport request: {e}"))?;

    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read transport response: {e}"))?;
    let resp: TransportResponse = serde_json::from_str(line.trim())
        .map_err(|e| format!("decode transport response: {e}"))?;
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| "host transport rejected request".into()));
    }
    resp.reply
        .ok_or_else(|| "host transport returned empty reply".into())
}

/// Entrypoint for hidden `af lang internal-confined-worker`.
pub(crate) fn run_internal_confined_worker(schema_path: &Path, _provider: &str) -> i32 {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = schema_path;
        eprintln!("E_FILESYSTEM_MOUNT_ERROR: confined worker is only supported on Linux");
        return 1;
    }
    #[cfg(target_os = "linux")]
    {
        let result = (|| -> Result<String, String> {
            let socket_path = PathBuf::from(
                std::env::var_os(ENV_SOCKET)
                    .ok_or_else(|| format!("missing {ENV_SOCKET}"))?,
            );
            let token =
                std::env::var(ENV_TOKEN).map_err(|_| format!("missing {ENV_TOKEN}"))?;
            let workspace_root = PathBuf::from(
                std::env::var_os(ENV_WORKSPACE_ROOT)
                    .ok_or_else(|| format!("missing {ENV_WORKSPACE_ROOT}"))?,
            );
            let raw_schema = fs::read_to_string(schema_path)
                .map_err(|e| format!("failed to read schema: {e}"))?;
            let final_schema: Value = serde_json::from_str(&raw_schema)
                .map_err(|e| format!("invalid schema JSON: {e}"))?;
            let validator = jsonschema::validator_for(&final_schema)
                .map_err(|e| format!("invalid output schema: {e}"))?;

            let mut initial_prompt = String::new();
            std::io::stdin()
                .read_to_string(&mut initial_prompt)
                .map_err(|e| format!("failed to read prompt from stdin: {e}"))?;

            let envelope_schema = step_envelope_schema(&final_schema);
            let mut transcript = format!(
                "{initial_prompt}\n\n\
                 [CONFINED READ-ONLY WORKSPACE PROTOCOL]\n\
                 You are operating through a separated host-managed transport over a read-only mounted workspace.\n\
                 Respond ONLY with a single JSON object matching the step schema:\n\
                 - {{\"action\":\"list_dir\",\"path\":\"<relative-path>\"}}\n\
                 - {{\"action\":\"read_file\",\"path\":\"<relative-path>\",\"offset_lines\":0,\"max_lines\":200}}\n\
                 - {{\"action\":\"search_text\",\"path\":\"<relative-path>\",\"query\":\"<substring>\",\"max_matches\":50}}\n\
                 - {{\"action\":\"final\",\"result\":<final-output-matching-target-schema>}}\n"
            );

            for step in 0..MAX_HOST_TURNS {
                let raw_reply =
                    call_host_transport(&socket_path, &token, &transcript, &envelope_schema)?;
                let action: WorkerAction = serde_json::from_str(raw_reply.trim())
                    .map_err(|e| format!("invalid worker action at step {step}: {e}"))?;
                match action {
                    WorkerAction::Final { result } => {
                        if !validator.is_valid(&result) {
                            return Err("final result failed target JSON schema validation".into());
                        }
                        return serde_json::to_string(&result)
                            .map_err(|e| format!("serialize final result: {e}"));
                    }
                    other => {
                        let output = match execute_worker_action(&workspace_root, &other) {
                            Ok(text) => text,
                            Err(err) => format!("TOOL_ERROR: {err}"),
                        };
                        transcript.push_str(&format!(
                            "\n[STEP {} RESULT]\n{}\n",
                            step + 1,
                            output
                        ));
                    }
                }
            }
            Err("confined worker exceeded maximum turns without final answer".into())
        })();

        match result {
            Ok(final_json) => {
                println!("{final_json}");
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn host_transport_bridges_bwrap_workspace_without_credentials_or_network() {
        let root_dir = tempfile::tempdir().unwrap();
        let artifact_file = root_dir.path().join("notes.txt");
        fs::write(&artifact_file, "hello-from-ro-mount\nline-two\n").unwrap();

        let digest_bytes = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"hello-from-ro-mount\nline-two\n");
            hex_lower(&h.finalize())
        };
        let art_dir = tempfile::tempdir().unwrap();
        let art_sub = art_dir.path().join("artifact");
        fs::create_dir_all(&art_sub).unwrap();
        fs::write(
            art_sub.join(&digest_bytes),
            b"hello-from-ro-mount\nline-two\n",
        )
        .unwrap();

        let args = json!({
            "context": {
                "filesystem": {
                    "entries": {
                        "docs/notes.txt": {
                            "kind": "artifact_file",
                            "access": "read_only",
                            "source": format!("artifact:sha256:{digest_bytes}@text/plain:29")
                        }
                    }
                }
            }
        });
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        let ws = super::super::filesystem::materialize(
            &args,
            Some(art_dir.path()),
            None,
            deadline,
            &cancel,
        )
        .unwrap()
        .expect("workspace materialized");

        // Build a small shell script acting as a custom confined_transport inside bwrap
        // that proves: (1) zero CODEX_HOME/HOME credentials, (2) read-only workspace mount
        // readable and unwritable, (3) authenticated AF_UNIX transport succeeds and wrong
        // token is rejected.
        let helper_dir = tempfile::tempdir().unwrap();
        let helper = helper_dir.path().join("mock-confined-transport.py");
        fs::write(
            &helper,
            r#"#!/usr/bin/env python3
import json, os, socket, sys

assert "CODEX_HOME" not in os.environ
assert "ANTIGRAVITY_HOME" not in os.environ
ws_root = os.environ["AF_CONFINED_WORKSPACE_ROOT"]
with open(os.path.join(ws_root, "docs/notes.txt")) as f:
    text = f.read().strip()
try:
    with open(os.path.join(ws_root, "docs/evil.txt"), "w") as f:
        f.write("nope")
    sys.exit(42)
except OSError:
    pass

sock_path = os.environ["AF_CONFINED_TRANSPORT_SOCKET"]
token = os.environ["AF_CONFINED_TRANSPORT_TOKEN"]

# 1. Negative check: wrong token must be rejected
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((json.dumps({"token": "bad-token", "prompt": "hi", "schema": {}}) + "\n").encode())
bad_resp = json.loads(s.recv(65536).decode())
s.close()
assert not bad_resp["ok"]

# 2. Positive check: valid token reaches host transport
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((json.dumps({"token": token, "prompt": text, "schema": {"type": "object"}}) + "\n").encode())
ok_resp = json.loads(s.recv(65536).decode())
s.close()
assert ok_resp["ok"], ok_resp
print(ok_resp["reply"])
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let canonical_helper = fs::canonicalize(&helper).unwrap();
        let schema = json!({
            "type": "object",
            "required": ["seen"],
            "properties": { "seen": { "type": "string" } }
        });

        let exec = run_confined_with_host_transport(
            "codex_subscription",
            Some(&canonical_helper),
            &ws,
            "initial prompt",
            &schema,
            65536,
            1000,
            1000,
            65536,
            deadline,
            &cancel,
            |turn_prompt, _turn_schema| {
                assert!(turn_prompt.contains("hello-from-ro-mount"));
                Ok(HostTurnResult {
                    reply: json!({"seen": "hello-from-ro-mount"}).to_string(),
                    input_tokens: 120,
                    output_tokens: 30,
                })
            },
        )
        .expect("confined host transport should succeed");

        assert_eq!(exec.input_tokens, 120);
        assert_eq!(exec.output_tokens, 30);
        assert_eq!(exec.turns, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&exec.reply).unwrap(),
            json!({"seen": "hello-from-ro-mount"})
        );
    }

    fn hex_lower(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }
}
