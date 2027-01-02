//! AF-mediated read-only workspace inspection for `workspace_access: readonly` provider turns.
//!
//! Provider CLIs (`agy`, `codex`) always execute in strict zero-tool mode with no shell or
//! filesystem permissions. When a workflow declares `workspace_access: readonly`, AF drives a
//! bounded multi-turn loop over those zero-tool turns and executes only an explicit, pure-Rust,
//! workspace-confined allowlist (`list_files`, `read_file`, `search`) anchored to an opened
//! workspace directory descriptor using descriptor-relative `openat`/`statat` with `O_NOFOLLOW`.

use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::Read,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use af_connector::Error;
use afl_engine::reducer::{
    self,
    execution::{Allowance, Call},
};
use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat},
    io::Errno,
};
use serde_json::{Value, json};

use super::{OptionalWireFormat, normalize_optional_fields, with_observed_usage};

const MAX_TURNS: usize = 8;
pub(super) const HARD_MAX_TURNS: usize = 32;

pub(in crate::lang::lifecycle) fn effective_turns(
    configured: Option<usize>,
) -> super::Result<usize> {
    let turns = configured.unwrap_or(MAX_TURNS);
    if !(1..=HARD_MAX_TURNS).contains(&turns) {
        return Err(super::refused(format!(
            "max_readonly_turns ({turns}) must be between 1 and {HARD_MAX_TURNS}"
        )));
    }
    Ok(turns)
}
pub(in crate::lang::lifecycle) const LIST_FILES_TOOL: &str = "@af/workspace@1.list_files@1";
pub(in crate::lang::lifecycle) const READ_FILE_TOOL: &str = "@af/workspace@1.read_file@1";
pub(in crate::lang::lifecycle) const SEARCH_TOOL: &str = "@af/workspace@1.search@1";

pub(super) fn is_supported_tool(tool: &Value) -> bool {
    afl_ir::workspace_tool(tool).is_some()
}

pub(in crate::lang::lifecycle) fn required_grant_mode(
    read_only: bool,
    workspace_access: Option<&str>,
    tools: &[Value],
) -> crate::auth::GrantMode {
    let tools_readonly_ok = tools.is_empty()
        || (workspace_access == Some("readonly") && tools.iter().all(is_supported_tool));
    if read_only && tools_readonly_ok {
        crate::auth::GrantMode::ReadOnly
    } else {
        crate::auth::GrantMode::All
    }
}

fn tool_action_name(tool: &str) -> Option<&'static str> {
    match tool {
        LIST_FILES_TOOL => Some("list_files"),
        READ_FILE_TOOL => Some("read_file"),
        SEARCH_TOOL => Some("search"),
        _ => None,
    }
}

fn protocol_directive(allowed: &[&str]) -> String {
    if allowed.is_empty() {
        return "\
[AF READONLY WORKSPACE PROTOCOL: No workspace inspection tools are permitted for this call \
(do NOT invoke any CLI tools or request `inspect` actions). Respond directly with a JSON object \
matching the turn schema:\n\
- Return {\"action\":\"finish\",\"tool\":null,\"path\":null,\"pattern\":null,\
\"result\":<object matching the required result schema>}.]"
            .to_owned();
    }
    let tools_list = allowed
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "\
[AF READONLY WORKSPACE PROTOCOL: You have read-only access to the admitted workspace strictly \
through AF-mediated JSON actions (do NOT invoke any CLI tools). Respond with a JSON object \
matching the turn schema:\n\
- To inspect the workspace, return {{\"action\":\"inspect\",\"tool\":{tools_list},\
\"path\":\"<bound relative path>\",\"pattern\":\"<literal search string or null>\",\"result\":null}}.\n\
- When ready to conclude, return {{\"action\":\"finish\",\"tool\":null,\"path\":null,\"pattern\":null,\
\"result\":<object matching the required result schema>}}.]"
    )
}
const MAX_LIST_ENTRIES: usize = 200;
const MAX_LIST_DEPTH: usize = 6;
const MAX_DIR_SCAN_ENTRIES: usize = 4_096;
const MAX_TOTAL_DIR_ENTRIES: usize = 16_384;
const MAX_READ_BYTES: usize = 32 * 1024;
const MAX_SEARCH_MATCHES: usize = 64;
const MAX_SEARCH_FILE_BYTES: u64 = 128 * 1024;
const MAX_SEARCH_FILES_SCANNED: usize = 512;
const MAX_OBSERVATION_BYTES: usize = 32 * 1024;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn dispatch_turns<G, F>(
    admitted_workspace: &Path,
    call: &Call<'_>,
    arguments: Value,
    result_schema: &Value,
    deadline: Instant,
    request_limit: usize,
    per_turn_ceiling: u64,
    verify_turn: G,
    run_turn: F,
) -> reducer::Result<(Value, Option<Allowance>)>
where
    G: FnMut() -> reducer::Result<()>,
    F: FnMut(Value, Option<&Value>) -> reducer::Result<(Value, Option<Allowance>)>,
{
    dispatch_turns_with_limit(
        admitted_workspace,
        call,
        arguments,
        result_schema,
        OptionalWireFormat::BareNullable,
        deadline,
        request_limit,
        per_turn_ceiling,
        MAX_TURNS,
        verify_turn,
        run_turn,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_turns_with_limit<G, F>(
    admitted_workspace: &Path,
    call: &Call<'_>,
    mut arguments: Value,
    result_schema: &Value,
    optional_wire_format: OptionalWireFormat,
    deadline: Instant,
    request_limit: usize,
    per_turn_ceiling: u64,
    max_turns: usize,
    mut verify_turn: G,
    mut run_turn: F,
) -> reducer::Result<(Value, Option<Allowance>)>
where
    G: FnMut() -> reducer::Result<()>,
    F: FnMut(Value, Option<&Value>) -> reducer::Result<(Value, Option<Allowance>)>,
{
    let turn_limit = max_turns.clamp(1, HARD_MAX_TURNS);
    let mut bindings = std::collections::BTreeMap::new();
    for tool in call.tools {
        let (operation, path) = afl_ir::workspace_tool(tool).ok_or(Error::PermitDenied)?;
        let action = tool_action_name(operation).ok_or(Error::PermitDenied)?;
        if bindings.insert(action, path).is_some() {
            return Err(Error::PermitDenied.into());
        }
    }
    let allowed_tools: Vec<_> = bindings.keys().copied().collect();
    let root_fd = open_workspace_root(admitted_workspace)?;
    let result_validator =
        jsonschema::validator_for(result_schema).map_err(|_| Error::InvalidDeclaration)?;
    let turn_schema = readonly_turn_schema(result_schema, &allowed_tools);

    append_include(&mut arguments, protocol_directive(&allowed_tools))?;
    for (action, path) in &bindings {
        append_include(
            &mut arguments,
            format!(
                "[AF INSPECT TARGET] For {action}, pass path: {}",
                json!(path)
            ),
        )?;
    }

    let mut tracker = TurnUsageTracker::new(per_turn_ceiling);
    let outcome: reducer::Result<Value> = (|| {
        for turn_index in 0..turn_limit {
            if Instant::now() >= deadline {
                return Err(reducer::Error::Deadline);
            }
            if call.cancellation.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::AgentDiagnostic(
                    "[E_CANCELLED] readonly workspace turn cancelled".into(),
                )
                .into());
            }
            // Enforce live grant / execution authority and remaining attempt token ceiling
            // immediately before launching every provider turn.
            verify_turn()?;
            if !tracker.can_cover_next_turn(call.pin.ceiling.tokens) {
                return Err(afl_engine::storage::Error::Budget.into());
            }
            let turn = match run_turn(arguments.clone(), Some(&turn_schema)) {
                // An earlier turn already reached the provider.
                Err(reducer::Error::NotDispatched(source)) if turn_index > 0 => {
                    return Err(*source);
                }
                turn => turn,
            };
            let reply = tracker.record_turn(turn)?;
            let action = reply
                .get("action")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResult)?;
            match action {
                "finish" => {
                    let result = reply
                        .get("result")
                        .filter(|v| !v.is_null())
                        .cloned()
                        .ok_or(Error::InvalidResult)?;
                    if let Some(detail) = super::format_schema_violation(&result_validator, &result)
                    {
                        return Err(Error::AgentDiagnostic(format!(
                            "[E_SCHEMA_MISMATCH] readonly workspace finish result violated schema ({detail})"
                        ))
                        .into());
                    }
                    return normalize_optional_fields(
                        call.result_type,
                        result,
                        optional_wire_format,
                    )
                    .map_err(|detail| {
                        Error::AgentDiagnostic(format!(
                            "[E_SCHEMA_MISMATCH] readonly workspace finish result violated schema: {detail}"
                        ))
                        .into()
                    });
                }
                "inspect" => {
                    if turn_index + 1 == turn_limit {
                        return Err(Error::AgentDiagnostic(format!(
                            "[E_READONLY_TURNS_EXHAUSTED] agent did not finish within {turn_limit} readonly inspection turns"
                        ))
                        .into());
                    }
                    let tool = reply
                        .get("tool")
                        .and_then(Value::as_str)
                        .ok_or(Error::PermitDenied)?;
                    let target = bindings.get(tool).ok_or(Error::PermitDenied)?;
                    let rel_path = reply.get("path").and_then(Value::as_str);
                    if Some(*target) != rel_path {
                        return Err(Error::PermitDenied.into());
                    }
                    let pattern = reply.get("pattern").and_then(Value::as_str);
                    verify_turn()?;
                    let observation = execute_inspect(
                        root_fd.as_fd(),
                        tool,
                        rel_path,
                        pattern,
                        deadline,
                        call.cancellation,
                    )?;
                    let current_len = serde_json::to_vec(&arguments)
                        .map(|v| v.len())
                        .unwrap_or(usize::MAX);
                    let schema_len = serde_json::to_vec(&turn_schema)
                        .map(|v| v.len())
                        .unwrap_or(0);
                    let remaining_turns = turn_limit - (turn_index + 1);
                    let header = format!(
                        "[AF INSPECT RESULT ({tool}, {remaining_turns} turn(s) remaining)]\n"
                    );
                    // Reserve headroom for turn_schema, JSON escaping overhead, and the header line
                    // so multi-file inspection truncates gracefully instead of failing with InvalidArguments.
                    let reserved = current_len
                        .saturating_add(schema_len)
                        .saturating_add(header.len())
                        .saturating_add(1024);
                    let obs_cap =
                        MAX_OBSERVATION_BYTES.min(request_limit.saturating_sub(reserved) / 2);
                    let msg = if obs_cap < 128 {
                        format!(
                            "[AF INSPECT RESULT ({tool}, {remaining_turns} turn(s) remaining)]\n\
                             <omitted: context request_limit reached; finish with observations already gathered>"
                        )
                    } else {
                        let bounded = bound_and_scrub(&observation, obs_cap);
                        format!("{header}{bounded}")
                    };
                    append_include(&mut arguments, msg)?;
                    let approx_len = serde_json::to_vec(&arguments)
                        .map(|v| v.len())
                        .unwrap_or(usize::MAX);
                    let total_len = approx_len.saturating_add(schema_len);
                    if total_len > request_limit {
                        let provider_label = call.provider.unwrap_or("readonly-workspace");
                        return Err(Error::AgentDiagnostic(format!(
                            "[E_PROMPT_TOO_LARGE] provider `{provider_label}` readonly inspection prompt+schema ({total_len} bytes) exceeded request_limit ({request_limit} bytes)"
                        ))
                        .into());
                    }
                }
                _ => return Err(Error::PermitDenied.into()),
            }
        }
        Err(Error::AgentDiagnostic(format!(
            "[E_READONLY_TURNS_EXHAUSTED] agent did not finish within {turn_limit} readonly inspection turns"
        ))
        .into())
    })();
    with_observed_usage(outcome, tracker.known_total())
}

fn open_workspace_root(admitted_workspace: &Path) -> reducer::Result<OwnedFd> {
    let canonical =
        fs::canonicalize(admitted_workspace).map_err(|_| Error::ConfinementUnavailable)?;
    open(&canonical, DIR_FLAGS, Mode::empty()).map_err(|_| Error::ConfinementUnavailable.into())
}

fn readonly_turn_schema(result_schema: &Value, allowed_tools: &[&str]) -> Value {
    let action_enum = if allowed_tools.is_empty() {
        json!(["finish"])
    } else {
        json!(["inspect", "finish"])
    };
    let tool_schema = if allowed_tools.is_empty() {
        json!({ "type": "null" })
    } else {
        json!({
            "anyOf": [
                {
                    "type": "string",
                    "enum": allowed_tools
                },
                { "type": "null" }
            ]
        })
    };
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["action", "tool", "path", "pattern", "result"],
        "properties": {
            "action": {
                "type": "string",
                "enum": action_enum
            },
            "tool": tool_schema,
            "path": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "null" }
                ]
            },
            "pattern": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "null" }
                ]
            },
            "result": {
                "anyOf": [
                    result_schema,
                    { "type": "null" }
                ]
            }
        }
    })
}

fn append_include(arguments: &mut Value, entry: String) -> reducer::Result<()> {
    let context = arguments
        .as_object_mut()
        .ok_or(Error::InvalidDeclaration)?
        .entry("context")
        .or_insert_with(|| json!({}));
    let include = context
        .as_object_mut()
        .ok_or(Error::InvalidDeclaration)?
        .entry("include")
        .or_insert_with(|| json!([]));
    include
        .as_array_mut()
        .ok_or(Error::InvalidDeclaration)?
        .push(Value::String(entry));
    Ok(())
}

fn parse_relative_components(rel_str: &str) -> reducer::Result<Vec<OsString>> {
    let trimmed = rel_str.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(Vec::new());
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(Error::PermitDenied.into());
    }
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name.to_os_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::PermitDenied.into());
            }
        }
    }
    Ok(parts)
}

fn map_openat_error(trimmed: &str, err: Errno) -> reducer::Error {
    if err == Errno::LOOP {
        return Error::PermitDenied.into();
    }
    Error::AgentDiagnostic(format!(
        "[E_READONLY_PATH] cannot resolve `{trimmed}`: {err}"
    ))
    .into()
}

fn dup_dir_fd(dir: BorrowedFd<'_>) -> reducer::Result<OwnedFd> {
    openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| Error::ConfinementUnavailable.into())
}

fn open_dir_relative(
    root_fd: BorrowedFd<'_>,
    rel_str: &str,
) -> reducer::Result<(OwnedFd, PathBuf)> {
    let trimmed = rel_str.trim();
    let components = parse_relative_components(trimmed)?;
    let mut current = dup_dir_fd(root_fd)?;
    let mut rel_path = PathBuf::new();
    for part in components {
        current = openat(&current, &part, DIR_FLAGS, Mode::empty()).map_err(|err| {
            if err == Errno::NOTDIR {
                Error::AgentDiagnostic(format!("[E_READONLY_PATH] `{trimmed}` is not a directory"))
                    .into()
            } else {
                map_openat_error(trimmed, err)
            }
        })?;
        rel_path.push(part);
    }
    Ok((current, rel_path))
}

fn open_regular_relative(root_fd: BorrowedFd<'_>, rel_str: &str) -> reducer::Result<File> {
    let trimmed = rel_str.trim();
    let components = parse_relative_components(trimmed)?;
    let Some((leaf, parents)) = components.split_last() else {
        return Err(Error::PermitDenied.into());
    };
    let mut current = dup_dir_fd(root_fd)?;
    for part in parents {
        current = openat(&current, part, DIR_FLAGS, Mode::empty())
            .map_err(|err| map_openat_error(trimmed, err))?;
    }
    let fd = openat(&current, leaf, FILE_FLAGS, Mode::empty())
        .map_err(|err| map_openat_error(trimmed, err))?;
    let file = File::from(fd);
    let metadata = file.metadata().map_err(|err| {
        Error::AgentDiagnostic(format!("[E_READONLY_IO] stat `{trimmed}`: {err}"))
    })?;
    if !metadata.is_file() {
        return Err(Error::AgentDiagnostic(format!(
            "[E_READONLY_PATH] `{trimmed}` is not a regular file"
        ))
        .into());
    }
    Ok(file)
}

enum SearchTarget {
    Directory(OwnedFd, PathBuf),
    File(File, PathBuf),
}

fn open_search_target(root_fd: BorrowedFd<'_>, rel_str: &str) -> reducer::Result<SearchTarget> {
    let trimmed = rel_str.trim();
    let components = parse_relative_components(trimmed)?;
    let Some((leaf, parents)) = components.split_last() else {
        return Ok(SearchTarget::Directory(
            dup_dir_fd(root_fd)?,
            PathBuf::new(),
        ));
    };
    let mut parent = dup_dir_fd(root_fd)?;
    let mut rel_path = PathBuf::new();
    for part in parents {
        parent = openat(&parent, part, DIR_FLAGS, Mode::empty())
            .map_err(|err| map_openat_error(trimmed, err))?;
        rel_path.push(part);
    }
    rel_path.push(leaf);
    let st = statat(&parent, leaf, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| map_openat_error(trimmed, err))?;
    match FileType::from_raw_mode(st.st_mode) {
        FileType::Symlink => Err(Error::PermitDenied.into()),
        FileType::Directory => {
            let dir_fd = openat(&parent, leaf, DIR_FLAGS, Mode::empty())
                .map_err(|err| map_openat_error(trimmed, err))?;
            Ok(SearchTarget::Directory(dir_fd, rel_path))
        }
        FileType::RegularFile => {
            let fd = openat(&parent, leaf, FILE_FLAGS, Mode::empty())
                .map_err(|err| map_openat_error(trimmed, err))?;
            let file = File::from(fd);
            if !file.metadata().is_ok_and(|meta| meta.is_file()) {
                return Err(Error::PermitDenied.into());
            }
            Ok(SearchTarget::File(file, rel_path))
        }
        _ => Err(Error::AgentDiagnostic(format!(
            "[E_READONLY_PATH] `{trimmed}` is neither a regular file nor a directory"
        ))
        .into()),
    }
}

fn check_inspect_budget(deadline: Instant, cancellation: &AtomicBool) -> reducer::Result<()> {
    if cancellation.load(Ordering::Acquire) {
        return Err(Error::Cancelled.into());
    }
    if Instant::now() >= deadline {
        return Err(Error::TimedOut.into());
    }
    Ok(())
}

fn read_bounded_checked(
    mut file: File,
    limit: usize,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<std::io::Result<(Vec<u8>, bool)>> {
    let mut bytes = Vec::with_capacity(limit.min(4096));
    let mut chunk = [0u8; 8192];
    let cap = limit.saturating_add(1);
    while bytes.len() < cap {
        check_inspect_budget(deadline, cancellation)?;
        let want = (cap - bytes.len()).min(chunk.len());
        match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(err) => return Ok(Err(err)),
        }
    }
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    Ok(Ok((bytes, truncated)))
}

fn execute_inspect(
    root_fd: BorrowedFd<'_>,
    tool: &str,
    rel_path: Option<&str>,
    pattern: Option<&str>,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<String> {
    check_inspect_budget(deadline, cancellation)?;
    match tool {
        "list_files" => {
            let (target_fd, target_rel) = open_dir_relative(root_fd, rel_path.unwrap_or("."))?;
            list_files_bounded(target_fd, target_rel, deadline, cancellation)
        }
        "read_file" => {
            let path_str = rel_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(Error::PermitDenied)?;
            let file = open_regular_relative(root_fd, path_str)?;
            let (bytes, truncated) =
                read_bounded_checked(file, MAX_READ_BYTES, deadline, cancellation)?.map_err(
                    |err| {
                        Error::AgentDiagnostic(format!(
                            "[E_READONLY_IO] reading `{path_str}`: {err}"
                        ))
                    },
                )?;
            let mut out = String::from_utf8_lossy(&bytes).into_owned();
            if truncated {
                out.push_str("\n...<truncated>");
            }
            Ok(out)
        }
        "search" => {
            let needle = pattern
                .filter(|p| !p.is_empty() && p.len() <= 256)
                .ok_or(Error::PermitDenied)?;
            let target = open_search_target(root_fd, rel_path.unwrap_or("."))?;
            search_bounded(target, needle, deadline, cancellation)
        }
        _ => Err(Error::PermitDenied.into()),
    }
}

fn is_skipped_dir(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules")
}

struct DirEnumeration {
    names: Vec<OsString>,
    truncated: bool,
    errors: usize,
}

fn sorted_child_names_bounded(
    dir_fd: BorrowedFd<'_>,
    max_per_dir: usize,
    remaining_total: &mut usize,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<DirEnumeration> {
    check_inspect_budget(deadline, cancellation)?;
    let Ok(read_dir) = Dir::read_from(dir_fd) else {
        return Ok(DirEnumeration {
            names: Vec::new(),
            truncated: false,
            errors: 1,
        });
    };
    let cap = max_per_dir.min(*remaining_total);
    let mut names = Vec::new();
    let mut truncated = false;
    let mut errors = 0usize;
    let mut seen = 0usize;
    for entry in read_dir {
        seen += 1;
        if seen.is_multiple_of(64) {
            check_inspect_budget(deadline, cancellation)?;
        }
        let Ok(entry) = entry else {
            errors += 1;
            continue;
        };
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        if names.len() >= cap {
            truncated = true;
            break;
        }
        names.push(OsStr::from_bytes(bytes).to_os_string());
    }
    *remaining_total = remaining_total.saturating_sub(names.len());
    names.sort();
    Ok(DirEnumeration {
        names,
        truncated,
        errors,
    })
}

fn list_files_bounded(
    start_fd: OwnedFd,
    start_rel: PathBuf,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<String> {
    let mut queue = VecDeque::new();
    queue.push_back((start_fd, start_rel, 0usize));
    let mut entries = Vec::new();
    let mut remaining_dir_entries = MAX_TOTAL_DIR_ENTRIES;
    let mut entry_limit_hit = false;
    let mut depth_limit_hit = false;
    let mut dir_scan_truncated = false;
    let mut skipped_errors = 0usize;

    while let Some((dir_fd, dir_rel, depth)) = queue.pop_front() {
        check_inspect_budget(deadline, cancellation)?;
        if entries.len() >= MAX_LIST_ENTRIES {
            entry_limit_hit = true;
            break;
        }
        let enumerated = sorted_child_names_bounded(
            dir_fd.as_fd(),
            MAX_DIR_SCAN_ENTRIES,
            &mut remaining_dir_entries,
            deadline,
            cancellation,
        )?;
        if enumerated.truncated {
            dir_scan_truncated = true;
        }
        skipped_errors = skipped_errors.saturating_add(enumerated.errors);

        for name in enumerated.names {
            check_inspect_budget(deadline, cancellation)?;
            let Ok(st) = statat(&dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) else {
                skipped_errors += 1;
                continue;
            };
            let ft = FileType::from_raw_mode(st.st_mode);
            if ft == FileType::Symlink {
                continue;
            }
            let name_str = name.to_string_lossy();
            if ft == FileType::Directory && is_skipped_dir(&name_str) {
                continue;
            }
            if entries.len() >= MAX_LIST_ENTRIES {
                entry_limit_hit = true;
                break;
            }
            let child_rel = if dir_rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                dir_rel.join(&name)
            };
            if ft == FileType::Directory {
                let Ok(child_fd) = openat(&dir_fd, &name, DIR_FLAGS, Mode::empty()) else {
                    skipped_errors += 1;
                    continue;
                };
                entries.push(format!("{}/", child_rel.display()));
                if depth + 1 < MAX_LIST_DEPTH {
                    queue.push_back((child_fd, child_rel, depth + 1));
                } else {
                    depth_limit_hit = true;
                }
            } else if ft == FileType::RegularFile {
                entries.push(child_rel.display().to_string());
            }
        }
        if entry_limit_hit {
            break;
        }
    }

    let mut notes = Vec::new();
    if entry_limit_hit {
        notes.push(format!("entry limit ({MAX_LIST_ENTRIES}) reached"));
    }
    if depth_limit_hit {
        notes.push(format!("max depth ({MAX_LIST_DEPTH}) reached"));
    }
    if dir_scan_truncated {
        notes.push("directory enumeration bound reached".to_owned());
    }
    if skipped_errors > 0 {
        notes.push(format!("{skipped_errors} entry error(s) skipped"));
    }

    let mut out = if entries.is_empty() {
        "(empty)".to_owned()
    } else {
        entries.join("\n")
    };
    if !notes.is_empty() {
        out.push_str(&format!("\n[INCOMPLETE LISTING: {}]", notes.join("; ")));
    }
    Ok(out)
}

enum ScanOutcome {
    Complete { truncated_bytes: bool },
    NonUtf8OrBinary,
    IoError,
}

fn scan_file_for_matches(
    file: File,
    rel: &Path,
    needle: &str,
    matches: &mut Vec<String>,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<(ScanOutcome, bool)> {
    let (bytes, truncated_bytes) =
        match read_bounded_checked(file, MAX_SEARCH_FILE_BYTES as usize, deadline, cancellation)? {
            Ok(res) => res,
            Err(_) => return Ok((ScanOutcome::IoError, false)),
        };
    if bytes.contains(&0) {
        return Ok((ScanOutcome::NonUtf8OrBinary, false));
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok((ScanOutcome::NonUtf8OrBinary, false));
    };
    let mut match_limit_hit = false;
    for (idx, line) in text.lines().enumerate() {
        if idx.is_multiple_of(256) {
            check_inspect_budget(deadline, cancellation)?;
        }
        if line.contains(needle) {
            if matches.len() >= MAX_SEARCH_MATCHES {
                match_limit_hit = true;
                break;
            }
            let excerpt: String = line.chars().take(200).collect();
            matches.push(format!("{}:{}: {}", rel.display(), idx + 1, excerpt));
        }
    }
    Ok((ScanOutcome::Complete { truncated_bytes }, match_limit_hit))
}

fn search_bounded(
    target: SearchTarget,
    needle: &str,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> reducer::Result<String> {
    let mut matches = Vec::new();
    let mut queue = VecDeque::new();
    let mut remaining_dir_entries = MAX_TOTAL_DIR_ENTRIES;
    let mut match_limit_hit = false;
    let mut file_limit_hit = false;
    let mut depth_limit_hit = false;
    let mut dir_scan_truncated = false;
    let mut file_bytes_truncated_count = 0usize;
    let mut skipped_errors = 0usize;

    match target {
        SearchTarget::File(file, rel) => {
            let (outcome, hit_matches) =
                scan_file_for_matches(file, &rel, needle, &mut matches, deadline, cancellation)?;
            match_limit_hit |= hit_matches;
            match outcome {
                ScanOutcome::Complete {
                    truncated_bytes: true,
                } => file_bytes_truncated_count += 1,
                ScanOutcome::IoError => skipped_errors += 1,
                ScanOutcome::Complete {
                    truncated_bytes: false,
                }
                | ScanOutcome::NonUtf8OrBinary => {}
            }
        }
        SearchTarget::Directory(dir_fd, dir_rel) => {
            queue.push_back((dir_fd, dir_rel, 0usize));
        }
    }

    let mut files_scanned = 0usize;
    while let Some((dir_fd, dir_rel, depth)) = queue.pop_front() {
        check_inspect_budget(deadline, cancellation)?;
        if match_limit_hit {
            break;
        }
        let enumerated = sorted_child_names_bounded(
            dir_fd.as_fd(),
            MAX_DIR_SCAN_ENTRIES,
            &mut remaining_dir_entries,
            deadline,
            cancellation,
        )?;
        if enumerated.truncated {
            dir_scan_truncated = true;
        }
        skipped_errors = skipped_errors.saturating_add(enumerated.errors);

        for name in enumerated.names {
            check_inspect_budget(deadline, cancellation)?;
            if match_limit_hit {
                break;
            }
            let Ok(st) = statat(&dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) else {
                skipped_errors += 1;
                continue;
            };
            let ft = FileType::from_raw_mode(st.st_mode);
            if ft == FileType::Symlink {
                continue;
            }
            let child_rel = if dir_rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                dir_rel.join(&name)
            };
            if ft == FileType::Directory {
                if is_skipped_dir(&name.to_string_lossy()) {
                    continue;
                }
                if depth + 1 >= MAX_LIST_DEPTH {
                    depth_limit_hit = true;
                    continue;
                }
                match openat(&dir_fd, &name, DIR_FLAGS, Mode::empty()) {
                    Ok(child_fd) => queue.push_back((child_fd, child_rel, depth + 1)),
                    Err(_) => skipped_errors += 1,
                }
            } else if ft == FileType::RegularFile {
                if files_scanned >= MAX_SEARCH_FILES_SCANNED {
                    file_limit_hit = true;
                    break;
                }
                files_scanned += 1;
                let Ok(fd) = openat(&dir_fd, &name, FILE_FLAGS, Mode::empty()) else {
                    skipped_errors += 1;
                    continue;
                };
                let file = File::from(fd);
                if !file.metadata().is_ok_and(|meta| meta.is_file()) {
                    continue;
                }
                let (outcome, hit_matches) = scan_file_for_matches(
                    file,
                    &child_rel,
                    needle,
                    &mut matches,
                    deadline,
                    cancellation,
                )?;
                match_limit_hit |= hit_matches;
                match outcome {
                    ScanOutcome::Complete {
                        truncated_bytes: true,
                    } => file_bytes_truncated_count += 1,
                    ScanOutcome::IoError => skipped_errors += 1,
                    ScanOutcome::Complete {
                        truncated_bytes: false,
                    }
                    | ScanOutcome::NonUtf8OrBinary => {}
                }
            }
        }
        if match_limit_hit || file_limit_hit {
            break;
        }
    }

    let mut notes = Vec::new();
    if match_limit_hit {
        notes.push(format!("match limit ({MAX_SEARCH_MATCHES}) reached"));
    }
    if file_limit_hit {
        notes.push(format!(
            "file scan limit ({MAX_SEARCH_FILES_SCANNED}) reached"
        ));
    }
    if depth_limit_hit {
        notes.push(format!("max depth ({MAX_LIST_DEPTH}) reached"));
    }
    if dir_scan_truncated {
        notes.push("directory enumeration bound reached".to_owned());
    }
    if file_bytes_truncated_count > 0 {
        notes.push(format!(
            "{file_bytes_truncated_count} file(s) exceeded {MAX_SEARCH_FILE_BYTES}-byte scan cap"
        ));
    }
    if skipped_errors > 0 {
        notes.push(format!("{skipped_errors} file/entry error(s) skipped"));
    }

    let mut out = if matches.is_empty() {
        "(no matches)".to_owned()
    } else {
        matches.join("\n")
    };
    if !notes.is_empty() {
        out.push_str(&format!("\n[INCOMPLETE SEARCH: {}]", notes.join("; ")));
    }
    Ok(out)
}

fn bound_and_scrub(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for line in raw.lines() {
        let safe = if af_telemetry::redact::carries_auth_material(line.as_bytes())
            || af_telemetry::redact::looks_like_credential(line)
        {
            "<redacted: matched auth-material filter>"
        } else {
            line
        };
        if out.len().saturating_add(safe.len()).saturating_add(1) > max_bytes {
            out.push_str("\n...<truncated>");
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(safe);
    }
    out
}

struct TurnUsageTracker {
    launched_turns: usize,
    all_known: bool,
    total: Allowance,
    worst_case_tokens: u64,
    per_turn_ceiling: u64,
}

impl TurnUsageTracker {
    fn new(per_turn_ceiling: u64) -> Self {
        Self {
            launched_turns: 0,
            all_known: true,
            total: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            worst_case_tokens: 0,
            per_turn_ceiling,
        }
    }

    fn can_cover_next_turn(&self, ceiling_tokens: u64) -> bool {
        self.per_turn_ceiling > 0
            && self
                .worst_case_tokens
                .checked_add(self.per_turn_ceiling)
                .is_some_and(|needed| needed <= ceiling_tokens)
    }

    fn record_turn<T>(
        &mut self,
        result: reducer::Result<(T, Option<Allowance>)>,
    ) -> reducer::Result<T> {
        self.launched_turns += 1;
        match result {
            Ok((value, Some(usage))) => {
                self.total = Allowance {
                    cost_microusd: self.total.cost_microusd.saturating_add(usage.cost_microusd),
                    tokens: self.total.tokens.saturating_add(usage.tokens),
                };
                self.worst_case_tokens = self.worst_case_tokens.saturating_add(usage.tokens);
                Ok(value)
            }
            Ok((value, None)) => {
                self.all_known = false;
                self.worst_case_tokens =
                    self.worst_case_tokens.saturating_add(self.per_turn_ceiling);
                Ok(value)
            }
            Err(reducer::Error::ObservedProviderUsage { source, usage }) => {
                self.total = Allowance {
                    cost_microusd: self.total.cost_microusd.saturating_add(usage.cost_microusd),
                    tokens: self.total.tokens.saturating_add(usage.tokens),
                };
                self.worst_case_tokens = self.worst_case_tokens.saturating_add(usage.tokens);
                Err(*source)
            }
            Err(other) => {
                self.all_known = false;
                self.worst_case_tokens =
                    self.worst_case_tokens.saturating_add(self.per_turn_ceiling);
                Err(other)
            }
        }
    }

    fn known_total(&self) -> Option<Allowance> {
        (self.launched_turns > 0 && self.all_known).then_some(self.total)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    use afl_engine::{
        reducer::execution::{DispatchKind, OperationPin},
        storage::FrameKey,
    };

    use super::*;

    fn test_pin(ceiling_tokens: u64) -> OperationPin {
        OperationPin {
            adapter_digest: "sha256:test".into(),
            authority_instance_id: "test".into(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: ceiling_tokens,
            },
        }
    }

    fn test_call<'a>(
        frame: &'a FrameKey,
        arguments: &'a Value,
        result_type: &'a Value,
        pin: &'a OperationPin,
        cancel: &'a AtomicBool,
        tools: &'a [Value],
    ) -> Call<'a> {
        Call {
            frame,
            operation: "@std/agent@1.run@1",
            provider: Some("test_provider"),
            arguments,
            result_type,
            read_only: true,
            tools,
            workspace_access: Some("readonly"),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            timeout: Duration::from_secs(30),
            pin,
            cancellation: cancel,
        }
    }

    fn all_readonly_tools() -> Vec<Value> {
        vec![
            json!({"operation": LIST_FILES_TOOL, "path": "docs"}),
            json!({"operation": READ_FILE_TOOL, "path": "docs/a.txt"}),
            json!({"operation": SEARCH_TOOL, "path": "docs"}),
        ]
    }

    #[test]
    fn execute_inspect_confines_paths_and_rejects_symlink_intermediates() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("hello.txt"), "alpha\nbeta\n").unwrap();
        fs::write(dir.path().join("sub/nested.txt"), "gamma\n").unwrap();
        fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("escape_link.txt"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape_dir")).unwrap();

        let root_fd = open_workspace_root(dir.path()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let cancel = AtomicBool::new(false);
        let listed =
            execute_inspect(root_fd.as_fd(), "list_files", None, None, deadline, &cancel).unwrap();
        assert!(listed.contains("hello.txt"));
        assert!(listed.contains("sub/nested.txt"));
        assert!(!listed.contains("escape_link.txt"));
        assert!(!listed.contains("escape_dir"));

        let read = execute_inspect(
            root_fd.as_fd(),
            "read_file",
            Some("hello.txt"),
            None,
            deadline,
            &cancel,
        )
        .unwrap();
        assert!(read.contains("alpha"));

        let found = execute_inspect(
            root_fd.as_fd(),
            "search",
            None,
            Some("beta"),
            deadline,
            &cancel,
        )
        .unwrap();
        assert!(found.contains("hello.txt:2: beta"));

        let found_outside = execute_inspect(
            root_fd.as_fd(),
            "search",
            None,
            Some("top-secret"),
            deadline,
            &cancel,
        )
        .unwrap();
        assert_eq!(found_outside, "(no matches)");

        // Path traversal, absolute path, leaf symlink, intermediate directory symlink,
        // and unknown tool must all be rejected.
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "read_file",
                Some("../secret.txt"),
                None,
                deadline,
                &cancel
            )
            .is_err()
        );
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "read_file",
                Some(&outside.path().join("secret.txt").display().to_string()),
                None,
                deadline,
                &cancel
            )
            .is_err()
        );
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "read_file",
                Some("escape_link.txt"),
                None,
                deadline,
                &cancel
            )
            .is_err()
        );
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "read_file",
                Some("escape_dir/secret.txt"),
                None,
                deadline,
                &cancel
            )
            .is_err()
        );
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "list_files",
                Some("escape_dir"),
                None,
                deadline,
                &cancel
            )
            .is_err()
        );
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "search",
                Some("escape_dir"),
                Some("top-secret"),
                deadline,
                &cancel
            )
            .is_err()
        );
        assert!(
            execute_inspect(
                root_fd.as_fd(),
                "run_command",
                Some("."),
                Some("ls"),
                deadline,
                &cancel
            )
            .is_err()
        );
    }

    #[test]
    fn execute_inspect_bounds_enumeration_honors_cancel_and_reports_incomplete_coverage() {
        let dir = tempfile::tempdir().unwrap();
        // Create a file larger than MAX_SEARCH_FILE_BYTES with needle only past the cap.
        let mut big = "a".repeat(MAX_SEARCH_FILE_BYTES as usize + 128);
        big.push_str("NEEDLE_PAST_CAP");
        fs::write(dir.path().join("huge.txt"), &big).unwrap();
        // Create deep directories exceeding MAX_LIST_DEPTH.
        let mut deep = dir.path().to_path_buf();
        for i in 0..=MAX_LIST_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("hidden.txt"), "NEEDLE_DEEP").unwrap();

        let root_fd = open_workspace_root(dir.path()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let cancel = AtomicBool::new(false);

        // Search must report incomplete coverage even when no matches are found.
        let search_out = execute_inspect(
            root_fd.as_fd(),
            "search",
            None,
            Some("NEEDLE_PAST_CAP"),
            deadline,
            &cancel,
        )
        .unwrap();
        assert!(search_out.contains("(no matches)"));
        assert!(search_out.contains("[INCOMPLETE SEARCH:"));
        assert!(search_out.contains("scan cap"));
        assert!(search_out.contains("max depth"));

        // Listing must report depth truncation.
        let list_out =
            execute_inspect(root_fd.as_fd(), "list_files", None, None, deadline, &cancel).unwrap();
        assert!(list_out.contains("[INCOMPLETE LISTING:"));
        assert!(list_out.contains("max depth"));

        // Bounded child enumeration stops at max_per_dir and reports truncation.
        let many_dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            fs::write(many_dir.path().join(format!("f{i:02}.txt")), "x").unwrap();
        }
        let many_fd = open_workspace_root(many_dir.path()).unwrap();
        let mut remaining = 100usize;
        let enumerated =
            sorted_child_names_bounded(many_fd.as_fd(), 5, &mut remaining, deadline, &cancel)
                .unwrap();
        assert_eq!(enumerated.names.len(), 5);
        assert!(enumerated.truncated);
        assert_eq!(remaining, 95);

        // Cancelled and expired calls fail closed immediately.
        let cancelled = AtomicBool::new(true);
        assert!(matches!(
            execute_inspect(
                root_fd.as_fd(),
                "search",
                None,
                Some("a"),
                deadline,
                &cancelled
            ),
            Err(reducer::Error::Connector(Error::Cancelled))
        ));
        let expired = Instant::now() - Duration::from_secs(1);
        assert!(matches!(
            execute_inspect(root_fd.as_fd(), "list_files", None, None, expired, &cancel),
            Err(reducer::Error::Connector(Error::TimedOut))
        ));
    }

    #[test]
    fn dispatch_turns_enforces_remaining_ceiling_before_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("docs/a.txt"), "hello").unwrap();
        let frame = FrameKey::new("fk1:readonly").unwrap();
        let args = json!({"context": {"include": []}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let result_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["summary"],
            "properties": {"summary": {"type": "string"}}
        });
        // Ceiling only covers 1 turn of 100 tokens; turn 1 spends 60 tokens so remaining 40 < 100.
        let pin = test_pin(100);
        let cancel = AtomicBool::new(false);
        let tools = all_readonly_tools();
        let call = test_call(&frame, &args, &result_type, &pin, &cancel, &tools);
        let launched = AtomicUsize::new(0);

        let err = dispatch_turns(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || Ok(()),
            |_, _| {
                launched.fetch_add(1, Ordering::SeqCst);
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "list_files",
                        "path": "docs",
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 60,
                    }),
                ))
            },
        )
        .unwrap_err();

        assert_eq!(launched.load(Ordering::SeqCst), 1);
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert!(matches!(
                    *source,
                    reducer::Error::Store(afl_engine::storage::Error::Budget)
                ));
                assert_eq!(usage.tokens, 60);
            }
            other => panic!("expected ObservedProviderUsage(Budget), got {other:?}"),
        }
    }

    #[test]
    fn dispatch_turns_rechecks_grant_before_subsequent_turn() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("docs/a.txt"), "hello").unwrap();
        let frame = FrameKey::new("fk1:readonly").unwrap();
        let args = json!({"context": {"include": []}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let result_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["summary"],
            "properties": {"summary": {"type": "string"}}
        });
        let pin = test_pin(800);
        let cancel = AtomicBool::new(false);
        let tools = all_readonly_tools();
        let call = test_call(&frame, &args, &result_type, &pin, &cancel, &tools);
        let checks = AtomicUsize::new(0);
        let launched = AtomicUsize::new(0);

        let err = dispatch_turns(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || {
                let n = checks.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(())
                } else {
                    Err(reducer::Error::Reference("grant revoked".into()))
                }
            },
            |_, _| {
                launched.fetch_add(1, Ordering::SeqCst);
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "list_files",
                        "path": "docs",
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 40,
                    }),
                ))
            },
        )
        .unwrap_err();

        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert_eq!(launched.load(Ordering::SeqCst), 1);
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert!(matches!(*source, reducer::Error::Reference(_)));
                assert_eq!(usage.tokens, 40);
            }
            other => panic!("expected ObservedProviderUsage(Reference), got {other:?}"),
        }
    }

    #[test]
    fn dispatch_turns_preserves_unknown_usage_when_any_turn_lacks_usage() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("docs/a.txt"), "hello").unwrap();
        let frame = FrameKey::new("fk1:readonly").unwrap();
        let args = json!({"context": {"include": []}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let result_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["summary"],
            "properties": {"summary": {"type": "string"}}
        });
        let pin = test_pin(800);
        let cancel = AtomicBool::new(false);
        let tools = all_readonly_tools();
        let call = test_call(&frame, &args, &result_type, &pin, &cancel, &tools);

        // Case 1: Turn 1 returns None usage, Turn 2 returns Some(50) -> overall usage must be None.
        let turn = AtomicUsize::new(0);
        let (val, usage) = dispatch_turns(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || Ok(()),
            |_, _| {
                if turn.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok((
                        json!({
                            "action": "inspect",
                            "tool": "list_files",
                            "path": "docs",
                            "pattern": null,
                            "result": null
                        }),
                        None,
                    ))
                } else {
                    Ok((
                        json!({
                            "action": "finish",
                            "tool": null,
                            "path": null,
                            "pattern": null,
                            "result": {"summary": "done"}
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 50,
                        }),
                    ))
                }
            },
        )
        .unwrap();
        assert_eq!(val, json!({"summary": "done"}));
        assert!(
            usage.is_none(),
            "partial turn usage must not be reported as complete"
        );

        // Case 2: Turn 1 returns Some(50), Turn 2 fails without ObservedProviderUsage ->
        // error must NOT carry partial ObservedProviderUsage.
        let turn = AtomicUsize::new(0);
        let err = dispatch_turns(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || Ok(()),
            |_, _| {
                if turn.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok((
                        json!({
                            "action": "inspect",
                            "tool": "list_files",
                            "path": "docs",
                            "pattern": null,
                            "result": null
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 50,
                        }),
                    ))
                } else {
                    Err(Error::AgentDiagnostic("cli crashed".into()).into())
                }
            },
        )
        .unwrap_err();
        assert!(
            !matches!(err, reducer::Error::ObservedProviderUsage { .. }),
            "failed turn without observed usage must preserve unknown spend"
        );

        // Case 3: Turn 2 is refused before its process starts. Turn 1 already reached the
        // provider, so the call must stay unresolved. A refused first turn launched nothing.
        // Only the usage that the first turn reported is known then.
        let reported = Allowance {
            cost_microusd: 0,
            tokens: 50,
        };
        for (refused_turn, first_usage) in [(0, None), (1, None), (1, Some(reported))] {
            let turn = AtomicUsize::new(0);
            let err = dispatch_turns(
                dir.path(),
                &call,
                args.clone(),
                &result_schema,
                Instant::now() + Duration::from_secs(30),
                65_536,
                100,
                || Ok(()),
                |_, _| {
                    if turn.fetch_add(1, Ordering::SeqCst) == refused_turn {
                        return Err(super::super::context::not_dispatched(
                            Error::InvalidArguments,
                        ));
                    }
                    let reply = json!({
                        "action": "inspect",
                        "tool": "list_files",
                        "path": null,
                        "pattern": null,
                        "result": null
                    });
                    Ok((reply, first_usage))
                },
            )
            .unwrap_err();
            let observed = match &err {
                reducer::Error::ObservedProviderUsage { usage, .. } => Some(*usage),
                _ => None,
            };
            assert_eq!(observed, first_usage, "{err:?}");
            let not_started = matches!(err, reducer::Error::NotDispatched(_));
            assert_eq!(not_started, refused_turn == 0, "{err:?}");
        }
    }

    #[test]
    fn oneshot_plan_tools_are_independent_at_both_mediated_sites() {
        let source = include_str!(
            "../../../../../../docs/design/afl-v1/scenarios/oneshot-readonly-codebase-plan.afl"
        );
        let sites = [
            ("draft", "agy_neon", "crates/afl-ir", "README.md"),
            ("audit", "codex_astra", "crates/af", "Cargo.toml"),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (site, _, scope, file) in sites {
            fs::create_dir_all(dir.path().join(scope)).unwrap();
            fs::write(
                dir.path().join(scope).join(file),
                format!("{site} fixture observation"),
            )
            .unwrap();
        }
        let frame = FrameKey::new("fk1:oneshot-plan").unwrap();
        let arguments = json!({"context": {"include": []}});
        let pin = test_pin(800);
        let cancel = AtomicBool::new(false);
        let returns = [
            json!({"executive_summary": "Plan", "steps": [], "risks": []}),
            json!({"approved": true, "blocking_gaps": [], "feedback": "Verified"}),
        ];
        for (remove_draft, remove_audit, replacement) in [
            (false, false, ""),
            (true, false, ""),
            (false, true, ""),
            (true, true, ""),
            (true, false, "    tools: []\n"),
            (false, true, "    tools: []\n"),
        ] {
            let removed = [remove_draft, remove_audit];
            let mut input = source.to_owned();
            for ((site, _, _, _), remove) in sites.into_iter().zip(removed) {
                if remove {
                    input = input.replace(
                        &format!("    tools: [{site}_list, {site}_read, {site}_search]\n"),
                        replacement,
                    );
                }
            }
            let ir = afl_ir::compile("oneshot-readonly-codebase-plan.afl", &input)
                .unwrap()
                .ir;
            for (index, (site, provider, scope, file)) in sites.into_iter().enumerate() {
                let operands = &ir
                    .opcodes
                    .iter()
                    .find(|op| op.path == site)
                    .unwrap()
                    .operands;
                let tools = operands["tools"].as_array().unwrap();
                let result_type = &operands["result_type"];
                let result_schema = super::super::json_schema_from_ir_type(result_type).unwrap();
                let call = Call {
                    provider: super::super::alias(&operands["args"]["provider"]),
                    ..test_call(&frame, &arguments, result_type, &pin, &cancel, tools)
                };
                assert_eq!(call.provider, Some(provider));
                let path = format!("{scope}/{file}");
                let expected_tools = [
                    json!({"operation": LIST_FILES_TOOL, "path": scope}),
                    json!({"operation": READ_FILE_TOOL, "path": path}),
                    json!({"operation": SEARCH_TOOL, "path": scope}),
                ];
                assert_eq!(
                    operands["accepts"],
                    json!([LIST_FILES_TOOL, READ_FILE_TOOL, SEARCH_TOOL])
                );
                let unauthorized = removed[index];
                let selected: &[Value] = if unauthorized { &[] } else { &expected_tools };
                assert_eq!(tools, selected);
                let mut inspected = false;
                let result = dispatch_turns(
                    dir.path(),
                    &call,
                    arguments.clone(),
                    &result_schema,
                    Instant::now() + Duration::from_secs(30),
                    65_536,
                    100,
                    || Ok(()),
                    |turn, _| {
                        let reply = if inspected {
                            assert!(turn["context"]["include"].as_array().unwrap().iter().any(
                                |entry| {
                                    entry.as_str().is_some_and(|text| {
                                        text.contains(&format!("{site} fixture observation"))
                                    })
                                }
                            ));
                            json!({"action": "finish", "tool": null, "path": null,
                                   "pattern": null, "result": returns[index]})
                        } else {
                            inspected = true;
                            json!({"action": "inspect", "tool": "read_file", "path": path,
                                   "pattern": null, "result": null})
                        };
                        Ok((reply, None))
                    },
                );
                if unauthorized {
                    assert!(matches!(
                        result,
                        Err(reducer::Error::Connector(Error::PermitDenied))
                    ));
                } else {
                    assert_eq!(result.unwrap().0, returns[index]);
                    let (_, _, other_scope, other_file) = sites[1 - index];
                    let mut turns = 0;
                    let denied = dispatch_turns(
                        dir.path(),
                        &call,
                        arguments.clone(),
                        &result_schema,
                        Instant::now() + Duration::from_secs(30),
                        65_536,
                        100,
                        || Ok(()),
                        |_, _| {
                            turns += 1;
                            Ok((
                                json!({"action": "inspect", "tool": "read_file",
                                       "path": format!("{other_scope}/{other_file}"),
                                       "pattern": null, "result": null}),
                                None,
                            ))
                        },
                    );
                    assert!(matches!(
                        denied,
                        Err(reducer::Error::Connector(Error::PermitDenied))
                    ));
                    assert_eq!(turns, 1);
                }
            }
        }
    }

    #[test]
    fn dispatch_turns_enforces_call_tool_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "hello world").unwrap();
        let frame = FrameKey::new("fk1:readonly").unwrap();
        let args = json!({"context": {"include": []}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let result_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["summary"],
            "properties": {"summary": {"type": "string"}}
        });
        let pin = test_pin(800);
        let cancel = AtomicBool::new(false);

        // Empty tools list must deny any inspect action.
        let empty_tools: Vec<Value> = Vec::new();
        let empty_call = test_call(&frame, &args, &result_type, &pin, &cancel, &empty_tools);
        let err = dispatch_turns(
            dir.path(),
            &empty_call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || Ok(()),
            |_, _| {
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "read_file",
                        "path": "a.txt",
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 20,
                    }),
                ))
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            reducer::Error::ObservedProviderUsage { ref source, .. }
                if matches!(**source, reducer::Error::Connector(Error::PermitDenied))
        ));

        // Subset tools list (only read_file) allows read_file but denies list_files and search.
        let read_only_tool = vec![json!({"operation": READ_FILE_TOOL, "path": "a.txt"})];
        let subset_call = test_call(&frame, &args, &result_type, &pin, &cancel, &read_only_tool);
        let turn = AtomicUsize::new(0);
        let (val, usage) = dispatch_turns(
            dir.path(),
            &subset_call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || Ok(()),
            |_, _| {
                if turn.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok((
                        json!({
                            "action": "inspect",
                            "tool": "read_file",
                            "path": "a.txt",
                            "pattern": null,
                            "result": null
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 25,
                        }),
                    ))
                } else {
                    Ok((
                        json!({
                            "action": "finish",
                            "tool": null,
                            "path": null,
                            "pattern": null,
                            "result": {"summary": "read a.txt"}
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 25,
                        }),
                    ))
                }
            },
        )
        .unwrap();
        assert_eq!(val, json!({"summary": "read a.txt"}));
        assert_eq!(usage.unwrap().tokens, 50);

        let denied_list = dispatch_turns(
            dir.path(),
            &subset_call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            || Ok(()),
            |_, _| {
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "list_files",
                        "path": null,
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 20,
                    }),
                ))
            },
        )
        .unwrap_err();
        assert!(matches!(
            denied_list,
            reducer::Error::ObservedProviderUsage { ref source, .. }
                if matches!(**source, reducer::Error::Connector(Error::PermitDenied))
        ));

        // Unbound reads and unsupported tools are denied before any turn launches.
        for tool in [READ_FILE_TOOL, "@std/exec@1.run@1"] {
            let bad_tools = [json!(tool)];
            let bad_call = test_call(&frame, &args, &result_type, &pin, &cancel, &bad_tools);
            let launched = AtomicUsize::new(0);
            let denied_bad = dispatch_turns(
                dir.path(),
                &bad_call,
                args.clone(),
                &result_schema,
                Instant::now() + Duration::from_secs(30),
                65_536,
                100,
                || Ok(()),
                |_, _| {
                    launched.fetch_add(1, Ordering::SeqCst);
                    unreachable!()
                },
            )
            .unwrap_err();
            assert_eq!(launched.load(Ordering::SeqCst), 0);
            assert!(matches!(
                denied_bad,
                reducer::Error::Connector(Error::PermitDenied)
            ));
        }
    }

    #[test]
    fn dispatch_turns_clamps_observations_to_remaining_request_limit() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.txt"), "A".repeat(40_000)).unwrap();

        let frame = FrameKey::new("fk1:clamp").unwrap();
        let args = json!({"prompt": "inspect big.txt"});
        let result_type = json!({
            "kind": "record",
            "value": {"summary": {"kind": "scalar", "value": "Text"}}
        });
        let result_schema = json!({
            "type": "object",
            "properties": {"summary": {"type": "string"}},
            "required": ["summary"],
            "additionalProperties": false
        });
        let pin = test_pin(800);
        let cancel = AtomicBool::new(false);
        let tools = vec![json!({"operation": READ_FILE_TOOL, "path": "big.txt"})];
        let call = test_call(&frame, &args, &result_type, &pin, &cancel, &tools);

        let turn = AtomicUsize::new(0);
        let (val, usage) = dispatch_turns(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            Instant::now() + Duration::from_secs(30),
            16_000,
            500,
            || Ok(()),
            |turn_args, _| {
                let idx = turn.fetch_add(1, Ordering::SeqCst);
                if idx < 2 {
                    Ok((
                        json!({
                            "action": "inspect",
                            "tool": "read_file",
                            "path": "big.txt",
                            "pattern": null,
                            "result": null
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 20,
                        }),
                    ))
                } else {
                    let serialized = serde_json::to_vec(&turn_args).unwrap();
                    assert!(
                        serialized.len() <= 16_000,
                        "clamped arguments exceeded request_limit: {}",
                        serialized.len()
                    );
                    Ok((
                        json!({
                            "action": "finish",
                            "tool": null,
                            "path": null,
                            "pattern": null,
                            "result": {"summary": "clamped cleanly"}
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 20,
                        }),
                    ))
                }
            },
        )
        .unwrap();
        assert_eq!(val, json!({"summary": "clamped cleanly"}));
        assert_eq!(usage.unwrap().tokens, 60);
    }

    #[test]
    fn effective_turns_validates_bounds() {
        assert_eq!(effective_turns(None).unwrap(), MAX_TURNS);
        assert_eq!(effective_turns(Some(1)).unwrap(), 1);
        assert_eq!(effective_turns(Some(16)).unwrap(), 16);
        assert_eq!(
            effective_turns(Some(HARD_MAX_TURNS)).unwrap(),
            HARD_MAX_TURNS
        );
        assert!(effective_turns(Some(0)).is_err());
        assert!(effective_turns(Some(HARD_MAX_TURNS + 1)).is_err());
    }

    #[test]
    fn dispatch_turns_with_limit_enforces_configured_limit_above_and_below_default() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("docs/a.txt"), "hello").unwrap();
        let frame = FrameKey::new("fk1:turn-limit").unwrap();
        let args = json!({"context": {"include": []}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let result_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["summary"],
            "properties": {"summary": {"type": "string"}}
        });
        let pin = test_pin(2000);
        let cancel = AtomicBool::new(false);
        let tools = all_readonly_tools();
        let call = test_call(&frame, &args, &result_type, &pin, &cancel, &tools);

        // 1. max_turns = 10 (> default 8): 9 inspections + 10th-turn finish succeeds and
        //    reports accurate remaining-turn countdown (9 down to 1).
        let turn = AtomicUsize::new(0);
        let seen_remaining = std::sync::Mutex::new(Vec::<String>::new());
        let (val, usage) = dispatch_turns_with_limit(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            OptionalWireFormat::BareNullable,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            10,
            || Ok(()),
            |turn_args, _| {
                let idx = turn.fetch_add(1, Ordering::SeqCst);
                if idx > 0 {
                    let last = turn_args["context"]["include"]
                        .as_array()
                        .unwrap()
                        .last()
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_owned();
                    seen_remaining.lock().unwrap().push(last);
                }
                if idx < 9 {
                    Ok((
                        json!({
                            "action": "inspect",
                            "tool": "list_files",
                            "path": "docs",
                            "pattern": null,
                            "result": null
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 15,
                        }),
                    ))
                } else {
                    Ok((
                        json!({
                            "action": "finish",
                            "tool": null,
                            "path": null,
                            "pattern": null,
                            "result": {"summary": "finished on turn 10"}
                        }),
                        Some(Allowance {
                            cost_microusd: 0,
                            tokens: 15,
                        }),
                    ))
                }
            },
        )
        .unwrap();
        assert_eq!(val, json!({"summary": "finished on turn 10"}));
        assert_eq!(usage.unwrap().tokens, 150);
        assert_eq!(turn.load(Ordering::SeqCst), 10);
        let msgs = seen_remaining.lock().unwrap();
        assert_eq!(msgs.len(), 9);
        assert!(
            msgs[0].contains("9 turn(s) remaining"),
            "first observation must report 9 remaining turns, got: {}",
            msgs[0]
        );
        assert!(
            msgs[8].contains("1 turn(s) remaining"),
            "ninth observation must report 1 remaining turn, got: {}",
            msgs[8]
        );

        // 2. max_turns = 10: inspecting on the 10th turn fails with E_READONLY_TURNS_EXHAUSTED
        //    reporting 10 turns (not 8) and without executing workspace inspection on turn 10.
        let turn = AtomicUsize::new(0);
        let err = dispatch_turns_with_limit(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            OptionalWireFormat::BareNullable,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            10,
            || Ok(()),
            |_, _| {
                let idx = turn.fetch_add(1, Ordering::SeqCst);
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "read_file",
                        // On turn 10, pass an invalid absolute path: if execute_inspect ran it
                        // would return PermitDenied instead of E_READONLY_TURNS_EXHAUSTED.
                        "path": if idx == 9 { "/etc/passwd" } else { "docs/a.txt" },
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 10,
                    }),
                ))
            },
        )
        .unwrap_err();
        assert_eq!(turn.load(Ordering::SeqCst), 10);
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                let msg = source.to_string();
                assert!(
                    msg.contains("E_READONLY_TURNS_EXHAUSTED") && msg.contains("10 readonly"),
                    "{msg}"
                );
                assert_eq!(usage.tokens, 100);
            }
            other => {
                panic!("expected ObservedProviderUsage(E_READONLY_TURNS_EXHAUSTED), got {other:?}")
            }
        }

        // 3. max_turns = 1 (< default 8): inspecting on turn 1 immediately returns
        //    E_READONLY_TURNS_EXHAUSTED reporting 1 turn WITHOUT calling execute_inspect.
        let err_one = dispatch_turns_with_limit(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            OptionalWireFormat::BareNullable,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            1,
            || Ok(()),
            |_, _| {
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "read_file",
                        "path": "/etc/passwd",
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 12,
                    }),
                ))
            },
        )
        .unwrap_err();
        match err_one {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                let msg = source.to_string();
                assert!(
                    msg.contains("E_READONLY_TURNS_EXHAUSTED") && msg.contains("1 readonly"),
                    "{msg}"
                );
                assert_eq!(usage.tokens, 12);
            }
            other => {
                panic!("expected ObservedProviderUsage(E_READONLY_TURNS_EXHAUSTED), got {other:?}")
            }
        }

        // 4. max_turns = 2: first observation reports 1 turn remaining (not 7), and turn 2
        //    inspect refuses with 2 turns without running execute_inspect.
        let turn = AtomicUsize::new(0);
        let turn2_obs = std::sync::Mutex::new(String::new());
        let err_two = dispatch_turns_with_limit(
            dir.path(),
            &call,
            args.clone(),
            &result_schema,
            OptionalWireFormat::BareNullable,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            2,
            || Ok(()),
            |turn_args, _| {
                let idx = turn.fetch_add(1, Ordering::SeqCst);
                if idx == 1 {
                    *turn2_obs.lock().unwrap() = turn_args["context"]["include"]
                        .as_array()
                        .unwrap()
                        .last()
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_owned();
                }
                Ok((
                    json!({
                        "action": "inspect",
                        "tool": "read_file",
                        "path": if idx == 1 { "/etc/passwd" } else { "docs/a.txt" },
                        "pattern": null,
                        "result": null
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 10,
                    }),
                ))
            },
        )
        .unwrap_err();
        assert!(
            turn2_obs.lock().unwrap().contains("1 turn(s) remaining"),
            "got: {}",
            turn2_obs.lock().unwrap()
        );
        match err_two {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                let msg = source.to_string();
                assert!(
                    msg.contains("E_READONLY_TURNS_EXHAUSTED") && msg.contains("2 readonly"),
                    "{msg}"
                );
                assert_eq!(usage.tokens, 20);
            }
            other => {
                panic!("expected ObservedProviderUsage(E_READONLY_TURNS_EXHAUSTED), got {other:?}")
            }
        }
    }

    #[test]
    fn dispatch_turns_normalizes_optional_some_record_and_rejects_extra_tuple_elements() {
        let dir = tempfile::tempdir().unwrap();
        let frame = FrameKey::new("fk1:norm").unwrap();
        let args = json!({"context": {"include": []}});
        let pin = test_pin(800);
        let cancel = AtomicBool::new(false);
        let tools = all_readonly_tools();

        // 1. Optional<Record { some: Text }> under BareNullable wraps once.
        let some_rec_ty = json!({
            "kind": "record",
            "value": {
                "payload": {
                    "kind": "optional",
                    "value": {
                        "kind": "record",
                        "value": {"some": {"kind": "scalar", "value": "Text"}}
                    }
                }
            }
        });
        let some_rec_schema = super::super::json_schema_from_ir_type(&some_rec_ty).unwrap();
        let call = test_call(&frame, &args, &some_rec_ty, &pin, &cancel, &tools);
        let (val, usage) = dispatch_turns_with_limit(
            dir.path(),
            &call,
            args.clone(),
            &some_rec_schema,
            OptionalWireFormat::BareNullable,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            4,
            || Ok(()),
            |_, _| {
                Ok((
                    json!({
                        "action": "finish",
                        "tool": null,
                        "path": null,
                        "pattern": null,
                        "result": {"payload": {"some": "value"}}
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 18,
                    }),
                ))
            },
        )
        .unwrap();
        assert_eq!(val, json!({"payload": {"some": {"some": "value"}}}));
        assert_eq!(usage.unwrap().tokens, 18);

        // 2. Permissive configured schema allowing a 3-element array for a 2-element AFL tuple
        //    must fail with E_SCHEMA_MISMATCH and preserve observed usage.
        let tuple_rec_ty = json!({
            "kind": "record",
            "value": {
                "pair": {
                    "kind": "tuple",
                    "value": [
                        {"kind": "scalar", "value": "Int"},
                        {"kind": "scalar", "value": "Text"}
                    ]
                }
            }
        });
        let permissive_schema = json!({
            "type": "object",
            "required": ["pair"],
            "properties": {"pair": {"type": "array"}}
        });
        let tuple_call = test_call(&frame, &args, &tuple_rec_ty, &pin, &cancel, &tools);
        let err = dispatch_turns_with_limit(
            dir.path(),
            &tuple_call,
            args.clone(),
            &permissive_schema,
            OptionalWireFormat::Configured,
            Instant::now() + Duration::from_secs(30),
            65_536,
            100,
            4,
            || Ok(()),
            |_, _| {
                Ok((
                    json!({
                        "action": "finish",
                        "tool": null,
                        "path": null,
                        "pattern": null,
                        "result": {"pair": [1, "ok", "extra"]}
                    }),
                    Some(Allowance {
                        cost_microusd: 0,
                        tokens: 27,
                    }),
                ))
            },
        )
        .unwrap_err();
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert!(source.to_string().contains("E_SCHEMA_MISMATCH"), "{source}");
                assert_eq!(usage.tokens, 27);
            }
            other => panic!("expected ObservedProviderUsage(E_SCHEMA_MISMATCH), got {other:?}"),
        }
    }
}
