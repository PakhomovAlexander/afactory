//! Built-in host-authenticated read-only GitHub and repository connectors for AFL workflows.
//!
//! Provides `@af/github@2.list_issues@1`, `@af/github@2.list_workflow_runs@1`, and
//! `@af/git@1.read_files@1` without requiring custom unauthenticated scripts. All outputs
//! are size-bounded and scrubbed against credential/auth-material leakage.

use std::{
    ffi::OsString,
    fs::{self, File},
    io::Read,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::{Component, Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{
    ExitPolicy, SupervisedError, run_supervised_captured_bounded_until, sanitized_path,
};
use afl_engine::{
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::EffectRequest,
};
use rustix::{
    fs::{Mode, OFlags, open, openat},
    io::Errno,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::digest;

pub(super) const GITHUB_LIST_ISSUES: &str = "@af/github@2.list_issues@1";
pub(super) const GITHUB_LIST_WORKFLOW_RUNS: &str = "@af/github@2.list_workflow_runs@1";
pub(super) const GIT_READ_FILES: &str = "@af/git@1.read_files@1";

const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_GITHUB_CAPTURE_BYTES: usize = 2 * 1024 * 1024;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AdmittedGitHub {
    pub(super) gh: PathBuf,
    pub(super) gh_digest: String,
    pub(super) gh_config_dir: Option<PathBuf>,
    pub(super) allow_ambient_credentials: bool,
}

pub(super) fn handles(operation: &str) -> bool {
    matches!(
        operation,
        GITHUB_LIST_ISSUES | GITHUB_LIST_WORKFLOW_RUNS | GIT_READ_FILES
    )
}

fn digest_file(path: &Path) -> super::Result<String> {
    let mut file = super::open_regular(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let len = file.read(&mut buffer).map_err(super::refused)?;
        if len == 0 {
            break;
        }
        hash.update(&buffer[..len]);
    }
    Ok(format!(
        "sha256:{}",
        af_contracts::hex::encode(&hash.finalize())
    ))
}

fn verify_gh_config_dir(dir: &Path) -> super::Result<()> {
    if !dir.is_absolute() {
        return Err(super::refused(
            "AFL read-only GitHub connector requires an absolute `gh_config_dir`",
        ));
    }
    let meta = fs::symlink_metadata(dir).map_err(|err| {
        super::refused(format!(
            "AFL read-only GitHub connector `gh_config_dir` `{}` is unavailable: {err}",
            dir.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(super::refused(
            "AFL read-only GitHub connector `gh_config_dir` must be a non-symlink directory",
        ));
    }
    let canonical = fs::canonicalize(dir).map_err(|err| {
        super::refused(format!(
            "AFL read-only GitHub connector `gh_config_dir` `{}` could not be canonicalized: {err}",
            dir.display()
        ))
    })?;
    if canonical != dir {
        return Err(super::refused(
            "AFL read-only GitHub connector `gh_config_dir` must be a canonical path",
        ));
    }
    Ok(())
}

pub(super) fn verify_admitted_gh(
    gh: &Path,
    gh_config_dir: Option<PathBuf>,
    allow_ambient_credentials: bool,
) -> super::Result<AdmittedGitHub> {
    if !gh.is_absolute() || gh.file_name().is_none_or(|name| name != "gh") {
        return Err(super::refused(
            "AFL read-only GitHub connector requires an absolute host-admitted `gh` executable",
        ));
    }
    match &gh_config_dir {
        Some(dir) => verify_gh_config_dir(dir)?,
        None if !allow_ambient_credentials => {
            return Err(super::refused(
                "strict signed AFL read-only GitHub connector requires a pinned `gh_config_dir`",
            ));
        }
        None => {}
    }
    super::local_git::verify_program(gh)?;
    let gh_digest = digest_file(gh)?;
    Ok(AdmittedGitHub {
        gh: gh.to_path_buf(),
        gh_digest,
        gh_config_dir,
        allow_ambient_credentials,
    })
}

fn verify_live_gh(admitted: &AdmittedGitHub) -> reducer::Result<()> {
    if !admitted.gh.is_absolute() || admitted.gh.file_name().is_none_or(|name| name != "gh") {
        return Err(Error::OperationUnavailable.into());
    }
    match &admitted.gh_config_dir {
        Some(dir) => verify_gh_config_dir(dir).map_err(|_| Error::OperationUnavailable)?,
        None if !admitted.allow_ambient_credentials => {
            return Err(Error::OperationUnavailable.into());
        }
        None => {}
    }
    super::local_git::verify_program(&admitted.gh).map_err(|_| Error::OperationUnavailable)?;
    let live_digest = digest_file(&admitted.gh).map_err(|_| Error::OperationUnavailable)?;
    if live_digest != admitted.gh_digest {
        return Err(Error::OperationUnavailable.into());
    }
    Ok(())
}

pub(super) fn declaration_github(
    operation: &str,
    admitted_repository: &str,
    admitted: &AdmittedGitHub,
) -> OperationPin {
    let config_dir = admitted
        .gh_config_dir
        .as_deref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    OperationPin {
        adapter_digest: digest(
            format!(
                "afl/builtin-readonly-connector@2:{operation}:repo={admitted_repository}:gh={}:gh_digest={}:gh_config_dir={config_dir}:ambient={}",
                admitted.gh.display(),
                admitted.gh_digest,
                admitted.allow_ambient_credentials,
            )
            .as_bytes(),
        ),
        authority_instance_id: format!("host-builtin-readonly:github:{admitted_repository}"),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    }
}

pub(super) fn declaration_git_read_files(
    admitted_repository: &str,
    admitted_root: &Path,
) -> OperationPin {
    OperationPin {
        adapter_digest: digest(
            format!(
                "afl/builtin-readonly-connector@1:{GIT_READ_FILES}:repo={admitted_repository}:root={}",
                admitted_root.display()
            )
            .as_bytes(),
        ),
        authority_instance_id: format!("host-builtin-readonly:git:{admitted_repository}"),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    }
}

pub(super) struct BuiltinReadOnlyAdapter {
    pub(super) admitted_repository: String,
    pub(super) admitted_git_root: Option<PathBuf>,
    pub(super) admitted_github: Option<AdmittedGitHub>,
}

impl Adapter for BuiltinReadOnlyAdapter {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> reducer::Result<Value> {
        match call.operation {
            GITHUB_LIST_ISSUES => {
                let admitted = self
                    .admitted_github
                    .as_ref()
                    .ok_or(Error::OperationUnavailable)?;
                list_issues(
                    call.arguments,
                    &self.admitted_repository,
                    admitted,
                    call.timeout,
                    call.cancellation,
                )
            }
            GITHUB_LIST_WORKFLOW_RUNS => {
                let admitted = self
                    .admitted_github
                    .as_ref()
                    .ok_or(Error::OperationUnavailable)?;
                list_workflow_runs(
                    call.arguments,
                    &self.admitted_repository,
                    admitted,
                    call.timeout,
                    call.cancellation,
                )
            }
            GIT_READ_FILES => {
                let bound_root = self
                    .admitted_git_root
                    .as_deref()
                    .ok_or(Error::OperationUnavailable)?;
                read_files(call.arguments, bound_root, call.timeout, call.cancellation)
            }
            _ => Err(Error::OperationUnavailable.into()),
        }
    }
}

const REDACTED_LINE: &str = "[line redacted: credential pattern]\n";

fn scrub_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_OUTPUT_BYTES));
    for line in raw.lines() {
        if out.len() >= MAX_OUTPUT_BYTES {
            out.push_str("\n...[truncated at 128 KiB]...\n");
            break;
        }
        if af_telemetry::redact::carries_auth_material(line.as_bytes())
            || af_telemetry::redact::looks_like_credential(line)
        {
            out.push_str(REDACTED_LINE);
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn scrub_text_exact(raw: &str, max_bytes: usize) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for line in raw.lines() {
        if af_telemetry::redact::carries_auth_material(line.as_bytes())
            || af_telemetry::redact::looks_like_credential(line)
        {
            if out.len().saturating_add(REDACTED_LINE.len()) > max_bytes {
                return None;
            }
            out.push_str(REDACTED_LINE);
        } else {
            let needed = line.len().saturating_add(1);
            if out.len().saturating_add(needed) > max_bytes {
                return None;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    Some(out)
}

pub(super) fn valid_repo_slug(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && !name.contains('/')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn run_github_api(
    op_label: &str,
    admitted: &AdmittedGitHub,
    endpoint: &str,
    timeout: Duration,
    cancellation: &AtomicBool,
) -> reducer::Result<Vec<u8>> {
    if cancellation.load(Ordering::Acquire) {
        return Err(Error::Cancelled.into());
    }
    if timeout.is_zero() {
        return Err(Error::TimedOut.into());
    }
    verify_live_gh(admitted)?;

    let mut command = Command::new(&admitted.gh);
    command
        .current_dir("/")
        .env_clear()
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_PAGER", "cat")
        .args([
            "api",
            "--hostname",
            "github.com",
            "--method",
            "GET",
            endpoint,
        ]);
    if let Some(dir) = &admitted.gh_config_dir {
        command.env("GH_CONFIG_DIR", dir);
        let bin = admitted.gh.parent().ok_or(Error::OperationUnavailable)?;
        let path = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")])
            .map_err(|_| Error::OperationUnavailable)?;
        command.env("PATH", path);
    } else if admitted.allow_ambient_credentials {
        command.env("PATH", sanitized_path());
        for name in [
            "HOME",
            "XDG_CONFIG_HOME",
            "GH_CONFIG_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    } else {
        return Err(Error::OperationUnavailable.into());
    }

    let deadline = Instant::now() + timeout;
    let output = run_supervised_captured_bounded_until(
        &mut command,
        None,
        deadline,
        ExitPolicy::KillProcessGroup,
        Some(cancellation),
        MAX_GITHUB_CAPTURE_BYTES,
    );
    let status = output.status.map_err(|err| match err {
        SupervisedError::Cancelled => reducer::Error::from(Error::Cancelled),
        SupervisedError::TimedOut { .. } => reducer::Error::from(Error::TimedOut),
        other => Error::AgentDiagnostic(format!(
            "{op_label} failed to run admitted `gh api`: {other}"
        ))
        .into(),
    })?;
    if output.stderr_held {
        return Err(Error::AgentDiagnostic(format!(
            "{op_label} `gh api` child retained output pipe"
        ))
        .into());
    }
    if !status.success() {
        let stderr =
            af_telemetry::redact::bounded_cli_line(&String::from_utf8_lossy(&output.stderr));
        return Err(Error::AgentDiagnostic(format!(
            "{op_label} `gh api` failed ({status}): {stderr}"
        ))
        .into());
    }
    if output.truncation.is_truncated() {
        return Err(Error::AgentDiagnostic(format!(
            "{op_label} `gh api` output exceeded {MAX_GITHUB_CAPTURE_BYTES} byte limit"
        ))
        .into());
    }
    Ok(output.stdout)
}

fn list_issues(
    args: &Value,
    admitted_repository: &str,
    admitted: &AdmittedGitHub,
    timeout: Duration,
    cancellation: &AtomicBool,
) -> reducer::Result<Value> {
    let repo = args
        .get("repo")
        .and_then(Value::as_str)
        .filter(|r| valid_repo_slug(r))
        .ok_or_else(|| Error::AgentDiagnostic("list_issues requires valid `owner/repo`".into()))?;
    if repo != admitted_repository {
        return Err(Error::AgentDiagnostic(format!(
            "list_issues rejected repository `{repo}` (run is bound to `{admitted_repository}`)"
        ))
        .into());
    }
    let state = args.get("state").and_then(Value::as_str).unwrap_or("all");
    if !matches!(state, "open" | "closed" | "all") {
        return Err(Error::AgentDiagnostic(
            "list_issues `state` must be `open`, `closed`, or `all`".into(),
        )
        .into());
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(50)
        .clamp(1, 100);
    let endpoint = format!("repos/{repo}/issues?state={state}&per_page={limit}");
    let stdout = run_github_api("list_issues", admitted, &endpoint, timeout, cancellation)?;
    let items: Vec<Value> = serde_json::from_slice(&stdout).map_err(|err| {
        Error::AgentDiagnostic(format!("list_issues invalid JSON from gh: {err}"))
    })?;
    let mut md = format!("# GitHub Issues ({repo}, state={state})\n\n");
    let mut count = 0i64;
    for item in &items {
        if item.get("pull_request").is_some() {
            continue;
        }
        count += 1;
        let num = item.get("number").and_then(Value::as_i64).unwrap_or(0);
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        let st = item.get("state").and_then(Value::as_str).unwrap_or("");
        let updated = item.get("updated_at").and_then(Value::as_str).unwrap_or("");
        let labels: Vec<&str> = item
            .get("labels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|l| l.get("name").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        md.push_str(&format!(
            "- **#{num}** [{st}] {title} (updated {updated}; labels: {})\n",
            if labels.is_empty() {
                "none".to_string()
            } else {
                labels.join(", ")
            }
        ));
    }
    Ok(json!({
        "count": count,
        "issues_markdown": scrub_text(&md),
    }))
}

fn list_workflow_runs(
    args: &Value,
    admitted_repository: &str,
    admitted: &AdmittedGitHub,
    timeout: Duration,
    cancellation: &AtomicBool,
) -> reducer::Result<Value> {
    let repo = args
        .get("repo")
        .and_then(Value::as_str)
        .filter(|r| valid_repo_slug(r))
        .ok_or_else(|| {
            Error::AgentDiagnostic("list_workflow_runs requires valid `owner/repo`".into())
        })?;
    if repo != admitted_repository {
        return Err(Error::AgentDiagnostic(format!(
            "list_workflow_runs rejected repository `{repo}` (run is bound to `{admitted_repository}`)"
        ))
        .into());
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(30)
        .clamp(1, 100);
    let workflow_filter = args.get("workflow").and_then(Value::as_str);
    let endpoint = match workflow_filter {
        Some(wf)
            if !wf.is_empty()
                && wf
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) =>
        {
            format!("repos/{repo}/actions/workflows/{wf}/runs?per_page={limit}")
        }
        Some(_) => {
            return Err(Error::AgentDiagnostic(
                "list_workflow_runs invalid workflow filename".into(),
            )
            .into());
        }
        None => format!("repos/{repo}/actions/runs?per_page={limit}"),
    };
    let stdout = run_github_api(
        "list_workflow_runs",
        admitted,
        &endpoint,
        timeout,
        cancellation,
    )?;
    let body: Value = serde_json::from_slice(&stdout).map_err(|err| {
        Error::AgentDiagnostic(format!("list_workflow_runs invalid JSON from gh: {err}"))
    })?;
    let runs = body
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Error::AgentDiagnostic(
                "list_workflow_runs expected JSON object with a `workflow_runs` array".into(),
            )
        })?;
    let mut md = format!("# GitHub Workflow Runs ({repo})\n\n");
    for run in runs {
        let id = run.get("id").and_then(Value::as_i64).unwrap_or(0);
        let name = run.get("name").and_then(Value::as_str).unwrap_or("");
        let status = run.get("status").and_then(Value::as_str).unwrap_or("");
        let conclusion = run.get("conclusion").and_then(Value::as_str).unwrap_or("-");
        let event = run.get("event").and_then(Value::as_str).unwrap_or("");
        let created = run.get("created_at").and_then(Value::as_str).unwrap_or("");
        let updated = run.get("updated_at").and_then(Value::as_str).unwrap_or("");
        md.push_str(&format!(
            "- run `{id}` **{name}** ({event}): status={status} conclusion={conclusion} created={created} updated={updated}\n"
        ));
    }
    Ok(json!({
        "count": runs.len() as i64,
        "runs_markdown": scrub_text(&md),
    }))
}

fn parse_relative_components(rel_str: &str) -> reducer::Result<Vec<OsString>> {
    let rel = Path::new(rel_str);
    if rel.is_absolute() {
        return Err(Error::AgentDiagnostic(format!(
            "read_files rejected unsafe path `{rel_str}` (must be relative within root)"
        ))
        .into());
    }
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name.to_os_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::AgentDiagnostic(format!(
                    "read_files rejected unsafe path `{rel_str}` (must be relative within root)"
                ))
                .into());
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::AgentDiagnostic(format!(
            "read_files rejected `{rel_str}` (escapes repository root or is not a file)"
        ))
        .into());
    }
    Ok(parts)
}

fn map_openat_error(rel_str: &str, err: Errno) -> reducer::Error {
    if err == Errno::LOOP {
        return Error::AgentDiagnostic(format!(
            "read_files rejected `{rel_str}` (symlink traversal not permitted)"
        ))
        .into();
    }
    Error::AgentDiagnostic(format!("read_files cannot open `{rel_str}`: {err}")).into()
}

fn check_call_budget(deadline: Instant, cancellation: &AtomicBool) -> reducer::Result<()> {
    if cancellation.load(Ordering::Acquire) {
        return Err(Error::Cancelled.into());
    }
    if Instant::now() >= deadline {
        return Err(Error::TimedOut.into());
    }
    Ok(())
}

fn open_regular_relative(
    root_fd: BorrowedFd<'_>,
    rel_str: &str,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<File> {
    check_call_budget(deadline, cancellation)?;
    let components = parse_relative_components(rel_str)?;
    let Some((leaf, parents)) = components.split_last() else {
        return Err(Error::AgentDiagnostic(format!(
            "read_files rejected `{rel_str}` (not a regular file)"
        ))
        .into());
    };
    let mut current: Option<OwnedFd> = None;
    for part in parents {
        check_call_budget(deadline, cancellation)?;
        let dir_fd = current.as_ref().map_or(root_fd, AsFd::as_fd);
        let next = openat(dir_fd, part, DIR_FLAGS, Mode::empty())
            .map_err(|err| map_openat_error(rel_str, err))?;
        current = Some(next);
    }
    check_call_budget(deadline, cancellation)?;
    let parent_fd = current.as_ref().map_or(root_fd, AsFd::as_fd);
    let fd = openat(parent_fd, leaf, FILE_FLAGS, Mode::empty())
        .map_err(|err| map_openat_error(rel_str, err))?;
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|err| Error::AgentDiagnostic(format!("read_files reading `{rel_str}`: {err}")))?;
    if !metadata.is_file() {
        return Err(Error::AgentDiagnostic(format!(
            "read_files rejected `{rel_str}` (escapes repository root or is not a file)"
        ))
        .into());
    }
    Ok(file)
}

fn read_files(
    args: &Value,
    admitted_root: &Path,
    timeout: Duration,
    cancellation: &AtomicBool,
) -> reducer::Result<Value> {
    if cancellation.load(Ordering::Acquire) {
        return Err(Error::Cancelled.into());
    }
    if timeout.is_zero() {
        return Err(Error::TimedOut.into());
    }
    let deadline = Instant::now() + timeout;
    let root = fs::canonicalize(admitted_root).map_err(|err| {
        Error::AgentDiagnostic(format!(
            "read_files cannot resolve admitted root `{}`: {err}",
            admitted_root.display()
        ))
    })?;
    if let Some(requested) = args.get("root").and_then(Value::as_str) {
        let requested_canonical = fs::canonicalize(requested).map_err(|err| {
            Error::AgentDiagnostic(format!(
                "read_files cannot resolve requested root `{requested}`: {err}"
            ))
        })?;
        if requested_canonical != root {
            return Err(Error::AgentDiagnostic(format!(
                "read_files rejected root `{requested}` (run is bound to `{}`)",
                root.display()
            ))
            .into());
        }
    }
    check_call_budget(deadline, cancellation)?;
    let root_fd = open(&root, DIR_FLAGS, Mode::empty()).map_err(|err| {
        Error::AgentDiagnostic(format!(
            "read_files cannot open admitted root `{}`: {err}",
            root.display()
        ))
    })?;
    let paths = args
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::AgentDiagnostic("read_files requires `paths: List<Text>`".into()))?;
    let mut requested_paths = Vec::with_capacity(paths.len());
    for entry in paths {
        let Some(rel_str) = entry.as_str() else {
            return Err(
                Error::AgentDiagnostic("read_files requires `paths: List<Text>`".into()).into(),
            );
        };
        requested_paths.push(rel_str);
    }
    let mut md = String::new();
    let mut count = 0i64;
    for (idx, &rel_str) in requested_paths.iter().enumerate() {
        check_call_budget(deadline, cancellation)?;
        let file = open_regular_relative(root_fd.as_fd(), rel_str, deadline, cancellation)?;
        let mut reader = file.take((MAX_FILE_BYTES as u64) + 1);
        let mut bytes = Vec::with_capacity(MAX_FILE_BYTES.min(4096));
        let mut chunk = [0u8; 8192];
        loop {
            check_call_budget(deadline, cancellation)?;
            let read_len = reader.read(&mut chunk).map_err(|err| {
                Error::AgentDiagnostic(format!("read_files reading `{rel_str}`: {err}"))
            })?;
            if read_len == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read_len]);
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(Error::AgentDiagnostic(format!(
                "read_files cannot return complete contents for `{rel_str}`: file exceeds {MAX_FILE_BYTES}-byte per-file limit"
            ))
            .into());
        }
        let text = String::from_utf8_lossy(&bytes);
        let section = format!("## File: `{rel_str}`\n\n```\n{text}\n```\n\n");
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(md.len());
        let Some(scrubbed_section) = scrub_text_exact(&section, remaining) else {
            let omitted = &requested_paths[idx..];
            return Err(Error::AgentDiagnostic(format!(
                "read_files cannot return complete contents: aggregate output exceeds {MAX_OUTPUT_BYTES}-byte limit at `{rel_str}` (omitted paths: {})",
                omitted.join(", ")
            ))
            .into());
        };
        md.push_str(&scrubbed_section);
        count += 1;
    }
    Ok(json!({
        "count": count,
        "content_markdown": md,
    }))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn write_executable_gh(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("gh");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        fs::canonicalize(&path).unwrap()
    }

    #[test]
    fn git_read_files_enforces_admitted_root() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        fs::write(dir_a.path().join("a.txt"), "hello-a").unwrap();
        fs::create_dir_all(dir_a.path().join("nested")).unwrap();
        fs::write(dir_a.path().join("nested/ok.txt"), "nested-ok").unwrap();
        fs::write(dir_b.path().join("b.txt"), "secret-b").unwrap();

        let cancel = AtomicBool::new(false);
        let timeout = Duration::from_secs(5);
        let args_ok = json!({"paths": ["a.txt", "nested/ok.txt"]});
        let out = read_files(&args_ok, dir_a.path(), timeout, &cancel).unwrap();
        assert_eq!(out["count"], 2);
        let md = out["content_markdown"].as_str().unwrap();
        assert!(md.contains("hello-a"));
        assert!(md.contains("nested-ok"));

        let args_bad = json!({"root": dir_b.path().to_string_lossy(), "paths": ["b.txt"]});
        assert!(read_files(&args_bad, dir_a.path(), timeout, &cancel).is_err());

        let args_escape = json!({"paths": ["../escape.txt"]});
        assert!(read_files(&args_escape, dir_a.path(), timeout, &cancel).is_err());

        // Exact per-file limit succeeds without truncation.
        let exact = "x".repeat(MAX_FILE_BYTES);
        fs::write(dir_a.path().join("exact.txt"), &exact).unwrap();
        let out_exact = read_files(
            &json!({"paths": ["exact.txt"]}),
            dir_a.path(),
            timeout,
            &cancel,
        )
        .unwrap();
        assert_eq!(out_exact["count"], 1);
        assert!(
            out_exact["content_markdown"]
                .as_str()
                .unwrap()
                .contains(&exact)
        );

        // Oversized files fail explicitly instead of silently returning truncated contents.
        let over_one = "x".repeat(MAX_FILE_BYTES + 1);
        fs::write(dir_a.path().join("over-one.txt"), &over_one).unwrap();
        let err_over = read_files(
            &json!({"paths": ["over-one.txt"]}),
            dir_a.path(),
            timeout,
            &cancel,
        )
        .unwrap_err();
        let err_over_msg = err_over.to_string();
        assert!(err_over_msg.contains("over-one.txt"), "{err_over_msg}");
        assert!(err_over_msg.contains("per-file limit"), "{err_over_msg}");

        // Multiple files that individually fit but exceed the aggregate limit fail explicitly
        // and name the overflowing and omitted paths instead of silently dropping them.
        let part = "y".repeat(50 * 1024);
        fs::write(dir_a.path().join("part1.txt"), &part).unwrap();
        fs::write(dir_a.path().join("part2.txt"), &part).unwrap();
        fs::write(dir_a.path().join("part3.txt"), &part).unwrap();
        fs::write(dir_a.path().join("tail.txt"), "tail").unwrap();
        let err_agg = read_files(
            &json!({"paths": ["part1.txt", "part2.txt", "part3.txt", "tail.txt"]}),
            dir_a.path(),
            timeout,
            &cancel,
        )
        .unwrap_err();
        let err_agg_msg = err_agg.to_string();
        assert!(
            err_agg_msg.contains("aggregate output exceeds"),
            "{err_agg_msg}"
        );
        assert!(err_agg_msg.contains("part3.txt"), "{err_agg_msg}");
        assert!(err_agg_msg.contains("tail.txt"), "{err_agg_msg}");
    }

    #[test]
    fn git_read_files_rejects_symlinks_in_leaf_and_parent_directory() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        fs::write(dir_a.path().join("a.txt"), "inside").unwrap();
        fs::write(dir_b.path().join("secret.txt"), "outside-secret").unwrap();

        symlink(
            dir_b.path().join("secret.txt"),
            dir_a.path().join("leaf-link.txt"),
        )
        .unwrap();
        symlink(dir_b.path(), dir_a.path().join("dir-link")).unwrap();
        symlink(
            dir_a.path().join("a.txt"),
            dir_a.path().join("internal-link.txt"),
        )
        .unwrap();

        let cancel = AtomicBool::new(false);
        let timeout = Duration::from_secs(5);
        assert!(
            read_files(
                &json!({"paths": ["leaf-link.txt"]}),
                dir_a.path(),
                timeout,
                &cancel
            )
            .is_err()
        );
        assert!(
            read_files(
                &json!({"paths": ["dir-link/secret.txt"]}),
                dir_a.path(),
                timeout,
                &cancel
            )
            .is_err()
        );
        assert!(
            read_files(
                &json!({"paths": ["internal-link.txt"]}),
                dir_a.path(),
                timeout,
                &cancel
            )
            .is_err()
        );
        assert!(read_files(&json!({"paths": ["."]}), dir_a.path(), timeout, &cancel).is_err());
    }

    #[test]
    fn git_read_files_rejects_fifo_without_blocking_and_honors_deadline_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ok.txt"), "hello").unwrap();
        let fifo = dir.path().join("pipe.fifo");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());

        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let err = read_files(
            &json!({"paths": ["pipe.fifo"]}),
            dir.path(),
            Duration::from_secs(5),
            &cancel,
        )
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(matches!(
            err,
            reducer::Error::Connector(Error::AgentDiagnostic(_))
        ));

        let cancelled = AtomicBool::new(true);
        let err = read_files(
            &json!({"paths": ["ok.txt"]}),
            dir.path(),
            Duration::from_secs(5),
            &cancelled,
        )
        .unwrap_err();
        assert!(matches!(err, reducer::Error::Connector(Error::Cancelled)));

        let err = read_files(
            &json!({"paths": ["ok.txt"]}),
            dir.path(),
            Duration::ZERO,
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(err, reducer::Error::Connector(Error::TimedOut)));
    }

    #[test]
    fn github_connectors_reject_mismatched_repository() {
        let bin = tempfile::tempdir().unwrap();
        let gh = write_executable_gh(bin.path(), "echo '[]'");
        let admitted = verify_admitted_gh(&gh, None, true).unwrap();
        let cancel = AtomicBool::new(false);
        let args_other = json!({"repo": "acme/b"});
        assert!(
            list_issues(
                &args_other,
                "acme/a",
                &admitted,
                Duration::from_secs(5),
                &cancel
            )
            .is_err()
        );
        assert!(
            list_workflow_runs(
                &args_other,
                "acme/a",
                &admitted,
                Duration::from_secs(5),
                &cancel
            )
            .is_err()
        );
    }

    #[test]
    fn github_connectors_pin_verified_binary_and_supervise_execution() {
        let bin = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let cfg_canon = fs::canonicalize(cfg.path()).unwrap();
        let gh = write_executable_gh(
            bin.path(),
            r#"if [ "$GH_PROMPT_DISABLED" != "1" ]; then exit 2; fi
if [ -n "${HOME:-}" ] || [ -n "${XDG_CONFIG_HOME:-}" ]; then exit 3; fi
if [ -z "${GH_CONFIG_DIR:-}" ]; then exit 4; fi
echo '[{"number":7,"title":"ok","state":"open","updated_at":"2026-01-01","labels":[]}]'"#,
        );
        // Strict admission without a pinned gh_config_dir must fail closed.
        assert!(verify_admitted_gh(&gh, None, false).is_err());

        let admitted = verify_admitted_gh(&gh, Some(cfg_canon.clone()), false).unwrap();
        let pin_before = declaration_github(GITHUB_LIST_ISSUES, "acme/a", &admitted);
        let cancel = AtomicBool::new(false);

        // Normal supervised execution succeeds with pinned GH_CONFIG_DIR and no ambient HOME/XDG.
        let out = list_issues(
            &json!({"repo": "acme/a"}),
            "acme/a",
            &admitted,
            Duration::from_secs(5),
            &cancel,
        )
        .unwrap();
        assert_eq!(out["count"], 1);
        assert!(out["issues_markdown"].as_str().unwrap().contains("#7"));

        // Pre-cancelled call fails immediately with Cancelled.
        let cancelled = AtomicBool::new(true);
        let err = list_issues(
            &json!({"repo": "acme/a"}),
            "acme/a",
            &admitted,
            Duration::from_secs(5),
            &cancelled,
        )
        .unwrap_err();
        assert!(matches!(err, reducer::Error::Connector(Error::Cancelled)));

        // Stalled child is terminated at the call deadline.
        let stall_bin = tempfile::tempdir().unwrap();
        let stall_gh = write_executable_gh(stall_bin.path(), "sleep 10");
        let stall_admitted = verify_admitted_gh(&stall_gh, Some(cfg_canon.clone()), false).unwrap();
        let start = Instant::now();
        let err = list_issues(
            &json!({"repo": "acme/a"}),
            "acme/a",
            &stall_admitted,
            Duration::from_millis(150),
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(err, reducer::Error::Connector(Error::TimedOut)));
        assert!(start.elapsed() < Duration::from_secs(5));

        // Oversized output is rejected by the bounded capture cap.
        let big_bin = tempfile::tempdir().unwrap();
        let big_gh =
            write_executable_gh(big_bin.path(), "head -c 2621440 /dev/zero | tr '\\0' 'a'");
        let big_admitted = verify_admitted_gh(&big_gh, Some(cfg_canon.clone()), false).unwrap();
        assert!(
            list_issues(
                &json!({"repo": "acme/a"}),
                "acme/a",
                &big_admitted,
                Duration::from_secs(5),
                &cancel,
            )
            .is_err()
        );

        // Tampering with the admitted binary after admission is rejected at dispatch,
        // and re-admitting produces a different OperationPin digest.
        write_executable_gh(bin.path(), "echo '[]'");
        let err = list_issues(
            &json!({"repo": "acme/a"}),
            "acme/a",
            &admitted,
            Duration::from_secs(5),
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            reducer::Error::Connector(Error::OperationUnavailable)
        ));
        let re_admitted = verify_admitted_gh(&gh, Some(cfg_canon), false).unwrap();
        let pin_after = declaration_github(GITHUB_LIST_ISSUES, "acme/a", &re_admitted);
        assert_ne!(pin_before.adapter_digest, pin_after.adapter_digest);
    }

    #[test]
    fn strict_github_admission_rejects_unpinned_or_symlink_config_dir_and_separates_pin() {
        let bin = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let cfg_canon = fs::canonicalize(cfg.path()).unwrap();
        let gh = write_executable_gh(bin.path(), "echo '[]'");

        // Strict admission without a pinned config dir is rejected.
        assert!(verify_admitted_gh(&gh, None, false).is_err());

        // Symlinked config dir is rejected.
        let link = bin.path().join("gh-cfg-link");
        std::os::unix::fs::symlink(&cfg_canon, &link).unwrap();
        assert!(verify_admitted_gh(&gh, Some(link), false).is_err());

        // Pinned vs ambient admissions produce distinct operation pins.
        let strict_pinned = verify_admitted_gh(&gh, Some(cfg_canon), false).unwrap();
        let local_ambient = verify_admitted_gh(&gh, None, true).unwrap();
        assert_ne!(
            declaration_github(GITHUB_LIST_ISSUES, "acme/a", &strict_pinned).adapter_digest,
            declaration_github(GITHUB_LIST_ISSUES, "acme/a", &local_ambient).adapter_digest
        );
    }

    #[test]
    fn list_workflow_runs_rejects_malformed_json_shapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (idx, payload) in [
            "{}",
            r#"{"message":"rate limit exceeded"}"#,
            r#"{"workflow_runs":"not-an-array"}"#,
            "[]",
        ]
        .iter()
        .enumerate()
        {
            let gh_dir = dir.path().join(format!("bad-{idx}"));
            std::fs::create_dir_all(&gh_dir).expect("mkdir");
            let gh = write_executable_gh(&gh_dir, &format!("printf '%s\n' '{payload}'"));
            let admitted = verify_admitted_gh(&gh, None, true).expect("admit gh");
            let err = list_workflow_runs(
                &json!({"repo": "org/repo"}),
                "org/repo",
                &admitted,
                Duration::from_secs(5),
                &AtomicBool::new(false),
            )
            .expect_err(&format!("payload {payload} must be rejected"));
            assert!(
                err.to_string().contains("workflow_runs"),
                "unexpected error for {payload}: {err}"
            );
        }

        let ok_dir = dir.path().join("empty-ok");
        std::fs::create_dir_all(&ok_dir).expect("mkdir");
        let gh_ok = write_executable_gh(&ok_dir, "printf '{\"workflow_runs\":[]}\n'");
        let admitted_ok = verify_admitted_gh(&gh_ok, None, true).expect("admit gh");
        let out = list_workflow_runs(
            &json!({"repo": "org/repo"}),
            "org/repo",
            &admitted_ok,
            Duration::from_secs(5),
            &AtomicBool::new(false),
        )
        .expect("empty workflow_runs array should succeed");
        assert_eq!(out["count"], 0);
    }
}
