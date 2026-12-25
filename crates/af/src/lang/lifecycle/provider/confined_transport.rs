//! Separated host-managed provider transport channel for `context.filesystem`.
//!
//! Architecture:
//! - **Confined worker (inside Linux `bwrap --unshare-all --unshare-net`)**:
//!   Runs with zero provider credentials, zero host environment, zero network,
//!   a kernel read-only bind mount of `<attempt_root>`, and a private writable
//!   `$TMPDIR` (`isolated_scratch`). Executes strictly read-only workspace
//!   inspection actions — including native read-only CLI tools (`git`, `rg`,
//!   `find`, `grep`, `ls`, `cat`, `head`, `tail`, `wc`, `stat`) as well as
//!   built-in `list_dir`/`read_file`/`search_text` — strictly inside
//!   `AF_CONFINED_WORKSPACE_ROOT` and calls the host for LLM inference turns
//!   exclusively over a host-owned per-attempt Unix domain socket (`AF_UNIX`)
//!   authenticated by an ephemeral per-attempt capability token.
//! - **Host transport server (outside `bwrap`)**:
//!   Listens on `<isolated_scratch>/af-transport.sock` (mode `0600`), validates
//!   the per-attempt token in constant time, enforces request size, turn
//!   ceilings, and **pre-dispatch remaining input/output token allowance**
//!   before invoking the admitted host provider in strictly tool-less,
//!   zero-filesystem mode using host-held credentials. Accumulates and
//!   propagates observed token usage on **every** exit path (both success and
//!   failure), preserving unknown usage as unknown.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use afl_engine::reducer::execution::Allowance;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::filesystem::{MaterializedWorkspace, build_confined_command};

pub(super) const ENV_SOCKET: &str = "AF_CONFINED_TRANSPORT_SOCKET";
pub(super) const ENV_TOKEN: &str = "AF_CONFINED_TRANSPORT_TOKEN";
pub(super) const ENV_WORKSPACE_ROOT: &str = "AF_CONFINED_WORKSPACE_ROOT";
pub(super) const ENV_WORKSPACE_CWD: &str = "AF_CONFINED_WORKSPACE_CWD";
pub(super) const ENV_PROVIDER: &str = "AF_CONFINED_PROVIDER";

const SOCKET_FILENAME: &str = "af-transport.sock";
const MAX_HOST_TURNS: usize = 16;
const MAX_TOOL_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_READ_LINES: usize = 400;
const MAX_SEARCH_MATCHES: usize = 100;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;
const MAX_SEARCH_FILES: usize = 1024;
const MAX_TOOL_WALL: Duration = Duration::from_secs(15);
const MAX_TOOL_ARGS: usize = 32;
/// Worst-case fixed framing tokens added by provider CLIs (system headers,
/// JSON schema wrapper, and role delimiters) on each inference dispatch.
const PROVIDER_FRAMING_INPUT_OVERHEAD_TOKENS: u64 = 1024;

#[derive(Debug, Clone)]
pub(super) struct HostTurnResult {
    pub(super) reply: String,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
}

#[derive(Debug)]
pub(super) struct HostTurnError {
    pub(super) error: Error,
    /// Observed `(input_tokens, output_tokens)` if the provider reported confirmed
    /// usage before failing; `None` if usage is unknown/ambiguous.
    pub(super) observed_usage: Option<(u64, u64)>,
}

impl From<Error> for HostTurnError {
    fn from(error: Error) -> Self {
        Self {
            error,
            observed_usage: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ConfinedExecution {
    pub(super) reply: String,
    #[cfg(test)]
    pub(super) input_tokens: u64,
    #[cfg(test)]
    pub(super) output_tokens: u64,
    #[cfg(test)]
    pub(super) turns: usize,
}

/// Outcome of a confined transport run, always carrying any host-observed usage
/// so failed attempts never discard confirmed provider spend.
#[derive(Debug)]
pub(super) struct ConfinedOutcome {
    pub(super) result: Result<ConfinedExecution, Error>,
    pub(super) observed_usage: Option<Allowance>,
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

#[derive(Default)]
struct UsageTracker {
    input_tokens: u64,
    output_tokens: u64,
    turns: usize,
    unknown: bool,
    any_observed: bool,
}

impl UsageTracker {
    fn record_observed(&mut self, input: u64, output: u64) -> bool {
        let Some(next_in) = self.input_tokens.checked_add(input) else {
            self.unknown = true;
            return false;
        };
        let Some(next_out) = self.output_tokens.checked_add(output) else {
            self.unknown = true;
            return false;
        };
        self.input_tokens = next_in;
        self.output_tokens = next_out;
        self.any_observed = true;
        true
    }

    fn mark_unknown(&mut self) {
        self.unknown = true;
    }

    fn allowance(&self) -> Option<Allowance> {
        if self.unknown || !self.any_observed {
            return None;
        }
        let tokens = self.input_tokens.checked_add(self.output_tokens)?;
        Some(Allowance {
            cost_microusd: 0,
            tokens,
        })
    }
}

/// Conservative guaranteed upper bound on input tokens for a single host
/// inference dispatch: worst-case 1 token per UTF-8 byte of prompt + schema,
/// plus fixed provider framing overhead.
fn conservative_input_token_upper_bound(prompt: &str, schema: &Value) -> (usize, u64) {
    let schema_bytes = serde_json::to_vec(schema).map_or(usize::MAX, |v| v.len());
    let total_bytes = prompt.len().saturating_add(schema_bytes);
    let upper_tokens = (total_bytes as u64).saturating_add(PROVIDER_FRAMING_INPUT_OVERHEAD_TOKENS);
    (total_bytes, upper_tokens)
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
///
/// Always returns `ConfinedOutcome` with `observed_usage` so failed attempts
/// still report confirmed host spend to the caller.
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
    per_turn_output_upper_bound: u64,
    max_stream_bytes: usize,
    deadline: Instant,
    cancellation: &AtomicBool,
    mut host_turn: F,
) -> ConfinedOutcome
where
    F: FnMut(&str, &Value, u64, u64) -> Result<HostTurnResult, HostTurnError> + Send,
{
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    struct TransportSetup {
        program: PathBuf,
        is_custom: bool,
        isolated_scratch: tempfile::TempDir,
        isolated_schema: PathBuf,
        socket_path: PathBuf,
        token: String,
        listener: UnixListener,
    }

    let setup = (|| -> Result<TransportSetup, Error> {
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
        Ok(TransportSetup {
            program,
            is_custom,
            isolated_scratch,
            isolated_schema,
            socket_path,
            token,
            listener,
        })
    })();

    let TransportSetup {
        program,
        is_custom,
        isolated_scratch,
        isolated_schema,
        socket_path,
        token,
        listener,
    } = match setup {
        Ok(v) => v,
        Err(err) => {
            return ConfinedOutcome {
                result: Err(err),
                observed_usage: None,
            };
        }
    };

    let mut command = match build_confined_command(
        &program,
        workspace,
        isolated_scratch.path(),
        deadline,
        cancellation,
    ) {
        Ok(cmd) => cmd,
        Err(err) => {
            return ConfinedOutcome {
                result: Err(err),
                observed_usage: None,
            };
        }
    };
    command
        .env(ENV_SOCKET, &socket_path)
        .env(ENV_TOKEN, &token)
        .env(ENV_WORKSPACE_ROOT, &workspace.root_path)
        .env(ENV_WORKSPACE_CWD, &workspace.cwd)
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

    let (capture, (tracker, host_error)) = std::thread::scope(|scope| {
        let server = scope.spawn(move || -> (UsageTracker, Option<Error>) {
            let mut tracker = UsageTracker::default();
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
                            max_request_bytes,
                            &mut tracker,
                            max_input_tokens,
                            max_output_tokens,
                            per_turn_output_upper_bound,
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
            (tracker, fatal_error)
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
        let server_state = server.join().unwrap_or_else(|_| {
            let mut t = UsageTracker::default();
            t.mark_unknown();
            (
                t,
                Some(Error::AgentDiagnostic(
                    "E_FILESYSTEM_MOUNT_ERROR: host confined transport server panicked".into(),
                )),
            )
        });
        (capture, server_state)
    });

    let observed_usage = tracker.allowance();
    let result = (|| -> Result<ConfinedExecution, Error> {
        workspace.verify_integrity()?;
        if let Some(err) = host_error {
            return Err(err);
        }
        if !capture.status.as_ref().is_ok_and(|exit| exit.success())
            || capture.truncation.is_truncated()
        {
            let stderr = String::from_utf8_lossy(&capture.stderr).trim().to_string();
            if !stderr.is_empty() && !af_telemetry::redact::carries_auth_material(stderr.as_bytes())
            {
                return Err(Error::AgentDiagnostic(format!(
                    "confined workspace worker failed: {stderr}"
                )));
            }
            return Err(Error::InvalidResult);
        }
        if tracker.turns == 0 {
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
            #[cfg(test)]
            input_tokens: tracker.input_tokens,
            #[cfg(test)]
            output_tokens: tracker.output_tokens,
            #[cfg(test)]
            turns: tracker.turns,
        })
    })();

    ConfinedOutcome {
        result,
        observed_usage,
    }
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
    _per_turn_output_upper_bound: u64,
    _max_stream_bytes: usize,
    _deadline: Instant,
    _cancellation: &AtomicBool,
    _host_turn: F,
) -> ConfinedOutcome
where
    F: FnMut(&str, &Value, u64, u64) -> Result<HostTurnResult, HostTurnError> + Send,
{
    ConfinedOutcome {
        result: Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: separated confined transport is only available on Linux"
                .into(),
        )),
        observed_usage: None,
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn handle_transport_connection<F>(
    stream: &mut std::os::unix::net::UnixStream,
    expected_token: &str,
    max_frame_bytes: usize,
    max_request_bytes: usize,
    tracker: &mut UsageTracker,
    max_input_tokens: u64,
    max_output_tokens: u64,
    per_turn_output_upper_bound: u64,
    host_turn: &mut F,
    fatal_error: &mut Option<Error>,
) -> TransportResponse
where
    F: FnMut(&str, &Value, u64, u64) -> Result<HostTurnResult, HostTurnError>,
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
    if tracker.turns >= MAX_HOST_TURNS {
        *fatal_error = Some(Error::InvalidResult);
        return TransportResponse {
            ok: false,
            reply: None,
            error: Some("confined transport turn ceiling exceeded".into()),
        };
    }

    // Pre-dispatch remaining allowance reservation: fail closed BEFORE calling
    // the provider if the worst-case input bound (1 token/byte + framing) or
    // worst-case single-turn output bound cannot fit in the remaining Attempt
    // reservation.
    if per_turn_output_upper_bound == 0 {
        *fatal_error = Some(Error::InvalidDeclaration);
        return TransportResponse {
            ok: false,
            reply: None,
            error: Some("invalid zero per-turn output upper bound".into()),
        };
    }
    let remaining_input = max_input_tokens.saturating_sub(tracker.input_tokens);
    let remaining_output = max_output_tokens.saturating_sub(tracker.output_tokens);
    let (request_bytes, input_upper_bound) =
        conservative_input_token_upper_bound(&req.prompt, &req.schema);
    if request_bytes > max_request_bytes
        || input_upper_bound > remaining_input
        || remaining_output < per_turn_output_upper_bound
    {
        *fatal_error = Some(Error::InvalidResult);
        return TransportResponse {
            ok: false,
            reply: None,
            error: Some(format!(
                "pre-dispatch token allowance exhausted (request_bytes={request_bytes}, max_request_bytes={max_request_bytes}, input_upper_bound={input_upper_bound}, remaining_input={remaining_input}, per_turn_output_upper_bound={per_turn_output_upper_bound}, remaining_output={remaining_output})"
            )),
        };
    }

    tracker.turns += 1;
    match host_turn(&req.prompt, &req.schema, remaining_input, remaining_output) {
        Ok(turn) => {
            if !tracker.record_observed(turn.input_tokens, turn.output_tokens) {
                *fatal_error = Some(Error::InvalidResult);
                return TransportResponse {
                    ok: false,
                    reply: None,
                    error: Some("token usage overflow".into()),
                };
            }
            if tracker.input_tokens > max_input_tokens || tracker.output_tokens > max_output_tokens
            {
                *fatal_error = Some(Error::InvalidResult);
                return TransportResponse {
                    ok: false,
                    reply: None,
                    error: Some("host token ceiling exceeded".into()),
                };
            }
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
        Err(turn_err) => {
            if let Some((in_tok, out_tok)) = turn_err.observed_usage {
                let _ = tracker.record_observed(in_tok, out_tok);
            } else {
                tracker.mark_unknown();
            }
            let msg = format!("{:?}", turn_err.error);
            *fatal_error = Some(turn_err.error);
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
    /// Execute a strictly allowlisted native read-only CLI inspection tool
    /// (`git`, `rg`, `find`, `grep`, `ls`, `cat`, `head`, `tail`, `wc`, `stat`)
    /// inside the kernel-confined read-only workspace.
    RunTool {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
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
                "enum": ["list_dir", "read_file", "search_text", "run_tool", "final"]
            },
            "path": { "type": "string" },
            "offset_lines": { "type": "integer", "minimum": 0 },
            "max_lines": { "type": "integer", "minimum": 1, "maximum": MAX_READ_LINES },
            "query": { "type": "string" },
            "max_matches": { "type": "integer", "minimum": 1, "maximum": MAX_SEARCH_MATCHES },
            "program": {
                "type": "string",
                "enum": ["git", "rg", "find", "grep", "ls", "cat", "head", "tail", "wc", "stat"]
            },
            "args": {
                "type": "array",
                "maxItems": MAX_TOOL_ARGS,
                "items": { "type": "string" }
            },
            "cwd": { "type": "string" },
            "result": final_schema
        }
    })
}

fn resolve_confined_path(root: &Path, base_cwd: &Path, rel: &str) -> Result<PathBuf, String> {
    let canonical_root =
        fs::canonicalize(root).map_err(|_| "invalid workspace root".to_string())?;
    let canonical_base =
        fs::canonicalize(base_cwd).map_err(|_| "invalid workspace cwd".to_string())?;
    if !canonical_base.starts_with(&canonical_root) {
        return Err("workspace cwd outside confined workspace is forbidden".into());
    }
    let trimmed = rel.trim();
    let candidate = if trimmed.is_empty() || trimmed == "." {
        canonical_base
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
        canonical_base.join(rel_path)
    };
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|_| format!("path not found: {trimmed}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("symlink escape outside confined workspace is forbidden".into());
    }
    Ok(canonical_target)
}

fn validate_readonly_tool(program: &str, args: &[String]) -> Result<PathBuf, String> {
    if args.len() > MAX_TOOL_ARGS {
        return Err(format!("too many tool arguments (max {MAX_TOOL_ARGS})"));
    }
    // Reject absolute path arguments and parent traversals in every tool invocation.
    for arg in args {
        if arg.contains('\0') {
            return Err("NUL byte in argument is forbidden".into());
        }
        if !arg.starts_with('-')
            && (Path::new(arg).is_absolute()
                || Path::new(arg)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir)))
        {
            return Err(format!(
                "path argument `{arg}` must be relative to the confined workspace without `..`"
            ));
        }
    }

    match program {
        "git" => {
            let subcmd = args
                .first()
                .map(String::as_str)
                .ok_or_else(|| "git requires a read-only subcommand".to_string())?;
            const ALLOWED_GIT_SUBCMDS: &[&str] = &[
                "status",
                "log",
                "show",
                "diff",
                "grep",
                "ls-files",
                "ls-tree",
                "rev-parse",
                "rev-list",
                "blame",
                "cat-file",
                "branch",
                "tag",
                "describe",
                "shortlog",
            ];
            if !ALLOWED_GIT_SUBCMDS.contains(&subcmd) {
                return Err(format!(
                    "git subcommand `{subcmd}` is not in the read-only allowlist"
                ));
            }
            for arg in &args[1..] {
                if matches!(
                    arg.as_str(),
                    "-d" | "-D" | "-f" | "--delete" | "--force" | "-c" | "--config-env"
                ) || arg.starts_with("--git-dir")
                    || arg.starts_with("--work-tree")
                    || arg.starts_with("--exec-path")
                    || arg.starts_with("-c=")
                {
                    return Err(format!("git flag `{arg}` is forbidden in read-only mode"));
                }
            }
            resolve_system_tool("git")
        }
        "rg" => {
            for arg in args {
                if matches!(arg.as_str(), "--pre" | "--pre-glob" | "--hostname-bin")
                    || arg.starts_with("--pre=")
                    || arg.starts_with("--pre-glob=")
                    || arg.starts_with("--hostname-bin=")
                {
                    return Err(format!("rg flag `{arg}` is forbidden in read-only mode"));
                }
            }
            resolve_system_tool("rg")
        }
        "find" => {
            for arg in args {
                if matches!(
                    arg.as_str(),
                    "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-delete"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                ) {
                    return Err(format!(
                        "find action `{arg}` is forbidden in read-only mode"
                    ));
                }
            }
            resolve_system_tool("find")
        }
        "grep" | "ls" | "cat" | "head" | "tail" | "wc" | "stat" => resolve_system_tool(program),
        other => Err(format!(
            "tool `{other}` is not in the confined read-only tool allowlist"
        )),
    }
}

fn resolve_system_tool(name: &str) -> Result<PathBuf, String> {
    for dir in ["/usr/bin", "/bin", "/usr/local/bin"] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "read-only tool `{name}` is not installed in confined namespace"
    ))
}

fn execute_worker_action(
    root: &Path,
    default_cwd: &Path,
    action: &WorkerAction,
) -> Result<String, String> {
    match action {
        WorkerAction::ListDir { path } => {
            let target = resolve_confined_path(root, default_cwd, path)?;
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
            let target = resolve_confined_path(root, default_cwd, path)?;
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
            let target = resolve_confined_path(root, default_cwd, path)?;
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
        WorkerAction::RunTool { program, args, cwd } => {
            let exe = validate_readonly_tool(program, args)?;
            let workdir = match cwd.as_deref() {
                Some(rel) => resolve_confined_path(root, default_cwd, rel)?,
                None => resolve_confined_path(root, default_cwd, ".")?,
            };
            let mut cmd = Command::new(&exe);
            cmd.env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/local/bin")
                .env("LC_ALL", "C")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(&workdir)
                .args(args);
            let capture = run_supervised_captured_bounded_until(
                &mut cmd,
                None,
                Instant::now() + MAX_TOOL_WALL,
                ExitPolicy::KillProcessGroup,
                None,
                MAX_TOOL_OUTPUT_BYTES,
            );
            let stdout = String::from_utf8_lossy(&capture.stdout);
            let stderr = String::from_utf8_lossy(&capture.stderr);
            let status_code = capture
                .status
                .as_ref()
                .ok()
                .and_then(|s| s.code())
                .unwrap_or(-1);
            let mut out = format!("exit_code: {status_code}\n{stdout}");
            if !stderr.trim().is_empty() {
                out.push_str("\n[stderr]\n");
                out.push_str(&stderr);
            }
            Ok(truncate_utf8(&out, MAX_TOOL_OUTPUT_BYTES))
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
    let resp: TransportResponse =
        serde_json::from_str(line.trim()).map_err(|e| format!("decode transport response: {e}"))?;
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
                std::env::var_os(ENV_SOCKET).ok_or_else(|| format!("missing {ENV_SOCKET}"))?,
            );
            let token = std::env::var(ENV_TOKEN).map_err(|_| format!("missing {ENV_TOKEN}"))?;
            let workspace_root = PathBuf::from(
                std::env::var_os(ENV_WORKSPACE_ROOT)
                    .ok_or_else(|| format!("missing {ENV_WORKSPACE_ROOT}"))?,
            );
            let workspace_cwd = std::env::var_os(ENV_WORKSPACE_CWD)
                .map(PathBuf::from)
                .unwrap_or_else(|| workspace_root.clone());
            let canonical_root = fs::canonicalize(&workspace_root)
                .map_err(|_| "invalid confined workspace root".to_string())?;
            let canonical_cwd = fs::canonicalize(&workspace_cwd)
                .map_err(|_| "invalid confined workspace cwd".to_string())?;
            if !canonical_cwd.starts_with(&canonical_root) {
                return Err("confined workspace cwd escapes workspace root".into());
            }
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
                 - {{\"action\":\"run_tool\",\"program\":\"git\",\"args\":[\"log\",\"-n\",\"5\"],\"cwd\":\"repo\"}}\n\
                 - {{\"action\":\"run_tool\",\"program\":\"rg|find|grep|ls|cat|head|tail|wc|stat\",\"args\":[...],\"cwd\":\".\"}}\n\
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
                        let output =
                            match execute_worker_action(&canonical_root, &canonical_cwd, &other) {
                                Ok(text) => text,
                                Err(err) => format!("TOOL_ERROR: {err}"),
                            };
                        transcript.push_str(&format!("\n[STEP {} RESULT]\n{}\n", step + 1, output));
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

    fn make_test_workspace() -> (tempfile::TempDir, MaterializedWorkspace) {
        let digest_bytes = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"hello-from-ro-mount\nline-two\n");
            hex_lower(&h.finalize())
        };
        let art_dir = tempfile::tempdir().unwrap();
        fs::write(
            art_dir.path().join(&digest_bytes),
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
        (art_dir, ws)
    }

    #[test]
    fn host_transport_bridges_bwrap_workspace_without_credentials_or_network() {
        let (_art_dir, ws) = make_test_workspace();
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);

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

        let outcome = run_confined_with_host_transport(
            "codex_subscription",
            Some(&canonical_helper),
            &ws,
            "initial prompt",
            &schema,
            65536,
            4096,
            1000,
            1000,
            65536,
            deadline,
            &cancel,
            |turn_prompt, _turn_schema, rem_in, rem_out| {
                assert!(turn_prompt.contains("hello-from-ro-mount"));
                assert_eq!(rem_in, 4096);
                assert_eq!(rem_out, 1000);
                Ok(HostTurnResult {
                    reply: json!({"seen": "hello-from-ro-mount"}).to_string(),
                    input_tokens: 120,
                    output_tokens: 30,
                })
            },
        );
        let exec = outcome
            .result
            .expect("confined host transport should succeed");
        assert_eq!(exec.input_tokens, 120);
        assert_eq!(exec.output_tokens, 30);
        assert_eq!(exec.turns, 1);
        assert_eq!(outcome.observed_usage.unwrap().tokens, 150);
        assert_eq!(
            serde_json::from_str::<Value>(&exec.reply).unwrap(),
            json!({"seen": "hello-from-ro-mount"})
        );
    }

    #[test]
    fn host_transport_refuses_second_turn_pre_dispatch_and_preserves_observed_usage() {
        let (_art_dir, ws) = make_test_workspace();
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);

        let helper_dir = tempfile::tempdir().unwrap();
        let helper = helper_dir.path().join("two-turn-helper.py");
        fs::write(
            &helper,
            r#"#!/usr/bin/env python3
import json, os, socket, sys

sock_path = os.environ["AF_CONFINED_TRANSPORT_SOCKET"]
token = os.environ["AF_CONFINED_TRANSPORT_TOKEN"]

for i in range(2):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(sock_path)
    s.sendall((json.dumps({"token": token, "prompt": "x" * 300, "schema": {"type": "object"}}) + "\n").encode())
    resp = json.loads(s.recv(65536).decode())
    s.close()
    if not resp["ok"]:
        sys.exit(2)
print('{"seen":"ok"}')
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let canonical_helper = fs::canonicalize(&helper).unwrap();
        let schema = json!({"type": "object"});
        let mut calls = 0_usize;

        let outcome = run_confined_with_host_transport(
            "codex_subscription",
            Some(&canonical_helper),
            &ws,
            "initial",
            &schema,
            65536,
            4096,
            100,
            100,
            65536,
            deadline,
            &cancel,
            |_prompt, _schema, _rem_in, _rem_out| {
                calls += 1;
                Ok(HostTurnResult {
                    reply: "{}".into(),
                    input_tokens: 200,
                    output_tokens: 40,
                })
            },
        );
        // Second turn requires per_turn_output_upper_bound=100 but only 60 output tokens remain -> refused pre-dispatch!
        assert_eq!(calls, 1, "second host turn must be blocked pre-dispatch");
        assert!(outcome.result.is_err());
        assert_eq!(
            outcome
                .observed_usage
                .expect("failed attempt must preserve turn-1 observed usage")
                .tokens,
            240
        );
    }

    #[test]
    fn readonly_tool_allowlist_and_declared_cwd_confinement() {
        let (_art_dir, ws) = make_test_workspace();
        let docs_cwd = ws.root_path.join("docs");
        let ok_find = execute_worker_action(
            &ws.root_path,
            &docs_cwd,
            &WorkerAction::RunTool {
                program: "find".into(),
                args: vec![".".into(), "-name".into(), "notes.txt".into()],
                cwd: None,
            },
        )
        .expect("read-only find in declared cwd should succeed");
        assert!(ok_find.contains("./notes.txt"));

        let ok_read = execute_worker_action(
            &ws.root_path,
            &docs_cwd,
            &WorkerAction::ReadFile {
                path: "notes.txt".into(),
                offset_lines: 0,
                max_lines: 10,
            },
        )
        .expect("relative read_file in declared cwd should succeed");
        assert!(ok_read.contains("hello-from-ro-mount"));

        assert!(
            execute_worker_action(
                &ws.root_path,
                &docs_cwd,
                &WorkerAction::RunTool {
                    program: "find".into(),
                    args: vec![".".into(), "-delete".into()],
                    cwd: None,
                },
            )
            .is_err()
        );
        assert!(
            execute_worker_action(
                &ws.root_path,
                &docs_cwd,
                &WorkerAction::RunTool {
                    program: "git".into(),
                    args: vec!["push".into()],
                    cwd: None,
                },
            )
            .is_err()
        );
        assert!(
            execute_worker_action(
                &ws.root_path,
                &docs_cwd,
                &WorkerAction::RunTool {
                    program: "git".into(),
                    args: vec!["status".into(), "-c".into(), "core.editor=evil".into()],
                    cwd: None,
                },
            )
            .is_err()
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
