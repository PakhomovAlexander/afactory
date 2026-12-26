//! Ephemeral read-only filesystem materialization for `context.filesystem`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};

use af_connector::Error;
use afl_ir::value::ArtifactRef;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{LocalGit, digest};
use crate::lang::lifecycle::open_regular;

const REPO_TREE_MEDIA: &str = "application/vnd.afl.local-tree+json";
const DIR_REF_MEDIA: &str = "application/vnd.afl.fs-dir+json";

pub(super) struct MaterializedWorkspace {
    _root: TempDir,
    pub(super) root_path: PathBuf,
    pub(super) cwd: PathBuf,
    expected_digest: String,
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
/// Binds ONLY:
/// - `<attempt_root>` read-only (`--ro-bind`),
/// - minimal system runtime paths + TLS/DNS files (never `/etc/af`, `runs.sqlite`, or sibling attempts),
/// - private ephemeral writable `$TMPDIR` (`scratch`),
/// - admitted provider CLI home/auth profile (`rw_binds`), and
/// - required read-only helper/binary paths (`ro_binds`).
///
/// Retains `--share-net` so native subscription CLIs can reach their model API over HTTPS
/// while CLI-level web/MCP/write tools remain disabled and `Transcript::parse` enforces
/// default-deny allowlists as defense in depth.
pub(super) struct NativeCliConfinement<'a> {
    pub(super) ro_binds: &'a [&'a Path],
    pub(super) rw_binds: &'a [&'a Path],
    pub(super) env_vars: &'a [(&'a str, &'a std::ffi::OsStr)],
}

pub(super) fn build_native_cli_confined_command(
    program: &Path,
    workspace: &MaterializedWorkspace,
    scratch: &Path,
    confinement: &NativeCliConfinement<'_>,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> Result<std::process::Command, Error> {
    probe_kernel_confinement(workspace, scratch, deadline, cancellation)?;
    #[cfg(target_os = "linux")]
    {
        let bwrap = Path::new("/usr/bin/bwrap");
        if !bwrap.is_file() {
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
            .env("GIT_ATTR_NOSYSTEM", "1");
        for (key, val) in confinement.env_vars {
            cmd.env(key, val);
        }
        cmd.args([
            "--unshare-all",
            "--share-net",
            "--die-with-parent",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/bin",
            "/bin",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/etc/ssl",
            "/etc/ssl",
            "--ro-bind-try",
            "/etc/ca-certificates",
            "/etc/ca-certificates",
            "--ro-bind-try",
            "/etc/resolv.conf",
            "/etc/resolv.conf",
            "--ro-bind-try",
            "/etc/hosts",
            "/etc/hosts",
            "--ro-bind-try",
            "/etc/nsswitch.conf",
            "/etc/nsswitch.conf",
            "--ro-bind-try",
            "/etc/passwd",
            "/etc/passwd",
            "--ro-bind-try",
            "/etc/group",
            "/etc/group",
        ])
        .arg("--ro-bind")
        .arg(&workspace.root_path)
        .arg(&workspace.root_path);

        let mut seen = BTreeSet::new();
        seen.insert(workspace.root_path.clone());
        for path in confinement.ro_binds {
            if !path.starts_with("/usr/")
                && !path.starts_with("/bin/")
                && path.exists()
                && seen.insert(path.to_path_buf())
            {
                cmd.arg("--ro-bind").arg(path).arg(path);
            }
        }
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
        if !program.starts_with("/usr/")
            && !program.starts_with("/bin/")
            && seen.insert(program.to_path_buf())
        {
            cmd.arg("--ro-bind").arg(program).arg(program);
        }
        cmd.arg("--chdir")
            .arg(&workspace.cwd)
            .arg("--")
            .arg(program);
        Ok(cmd)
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

fn build_confined_command_raw(
    program: &Path,
    workspace: &MaterializedWorkspace,
    scratch: &Path,
) -> Result<std::process::Command, Error> {
    #[cfg(target_os = "linux")]
    {
        let bwrap = Path::new("/usr/bin/bwrap");
        if !bwrap.is_file() {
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
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/bin",
                "/bin",
                "--ro-bind-try",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
            ])
            .arg("--ro-bind")
            .arg(&workspace.root_path)
            .arg(&workspace.root_path)
            .arg("--bind")
            .arg(scratch)
            .arg(scratch);
        if !program.starts_with("/usr/") && !program.starts_with("/bin/") {
            cmd.arg("--ro-bind").arg(program).arg(program);
        }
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
) -> Result<Option<MaterializedWorkspace>, Error> {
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
    let root = tempfile::tempdir().map_err(|_| {
        Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: failed to create attempt root".into())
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
            ));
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
                    )));
                }
                let bytes = read_artifact(artifact_directory, &reference)?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|_| {
                        Error::AgentDiagnostic(
                            "E_FILESYSTEM_MOUNT_ERROR: failed to create parent directory".into(),
                        )
                    })?;
                }
                fs::write(&target, &bytes).map_err(|_| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: failed to materialize artifact file".into(),
                    )
                })?;
            }
            "repo_tree" => {
                if reference.media_type != REPO_TREE_MEDIA {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: repo_tree mount `{mount_path}` has unexpected media type `{}`",
                        reference.media_type
                    )));
                }
                let git = local_git.ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: local_git adapter required for repo_tree mount"
                            .into(),
                    )
                })?;
                git.materialize_repo_tree(source_str, &target, deadline, cancellation)
                    .map_err(|err| {
                        Error::AgentDiagnostic(format!("E_FILESYSTEM_MOUNT_ERROR: {err:?}"))
                    })?;
            }
            "dir_ref" => {
                if reference.media_type != DIR_REF_MEDIA {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: dir_ref mount `{mount_path}` has unexpected media type `{}`",
                        reference.media_type
                    )));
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
                    )));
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
                )));
            }
        }
    }

    let logical_cwd = fs_obj.get("cwd").and_then(Value::as_str).unwrap_or(".");
    let cwd = if logical_cwd == "." {
        root_path.clone()
    } else {
        validate_relative_mount_path(logical_cwd)?;
        let candidate = root_path.join(logical_cwd);
        let canon_root = fs::canonicalize(&root_path).map_err(|_| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: failed to canonicalize root".into())
        })?;
        let canon_cwd = fs::canonicalize(&candidate).map_err(|_| {
            Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: cwd `{logical_cwd}` does not exist"
            ))
        })?;
        if !canon_cwd.is_dir() || !canon_cwd.starts_with(&canon_root) {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: cwd `{logical_cwd}` must be a directory confined to attempt root"
            )));
        }
        candidate
    };

    #[cfg(unix)]
    make_tree_readonly(&root_path).map_err(|_| {
        Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: failed to set read-only permissions".into(),
        )
    })?;

    let expected_digest = tree_integrity_digest(&root_path).map_err(|_| {
        Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: failed to hash workspace".into())
    })?;

    Ok(Some(MaterializedWorkspace {
        _root: root,
        root_path,
        cwd,
        expected_digest,
    }))
}

fn validate_relative_mount_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || path.starts_with('/') || path.ends_with('/') {
        return Err(Error::AgentDiagnostic(format!(
            "E_FILESYSTEM_MOUNT_ERROR: invalid mount path `{path}`"
        )));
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

fn read_artifact(directory: Option<&Path>, reference: &ArtifactRef<'_>) -> Result<Vec<u8>, Error> {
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
    let file = open_regular(&dir.join(hex)).map_err(|_| {
        Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: artifact blob missing".into())
    })?;
    let mut bytes = Vec::new();
    file.take(reference.size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| {
            Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: failed reading artifact blob".into())
        })?;
    if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
        return Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_MOUNT_ERROR: artifact size/digest mismatch".into(),
        ));
    }
    Ok(bytes)
}

fn materialize_dir_ref(
    descriptor: &DirDescriptor,
    filters: Option<&[&str]>,
    artifact_directory: Option<&Path>,
    target_root: &Path,
) -> Result<(), Error> {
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
        if let Some(prev) = prev_path
            && entry.path.as_str() <= prev
        {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: DirRef entries must be strictly sorted and unique"
                    .into(),
            ));
        }
        prev_path = Some(entry.path.as_str());
        match entry.kind.as_str() {
            "file" => {
                if !matches!(entry.mode.as_str(), "0644" | "0755") {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: unsupported DirRef file mode `{}`",
                        entry.mode
                    )));
                }
            }
            "symlink" => {
                if !matches!(entry.mode.as_str(), "0777" | "120000") {
                    return Err(Error::AgentDiagnostic(format!(
                        "E_FILESYSTEM_MOUNT_ERROR: unsupported DirRef symlink mode `{}`",
                        entry.mode
                    )));
                }
            }
            other => {
                return Err(Error::AgentDiagnostic(format!(
                    "E_FILESYSTEM_MOUNT_ERROR: unsupported dir_ref entry kind `{other}`"
                )));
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
        ));
    }

    fs::create_dir_all(target_root).map_err(|_| {
        Error::AgentDiagnostic("E_FILESYSTEM_MOUNT_ERROR: failed to create dir_ref root".into())
    })?;
    let mut selected_paths = BTreeSet::new();
    let mut folded_seen = BTreeSet::new();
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
        if !folded_seen.insert(entry.path.to_lowercase()) {
            return Err(Error::AgentDiagnostic(format!(
                "E_FILESYSTEM_MOUNT_ERROR: intra-tree case-folded collision on `{}`",
                entry.path
            )));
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
        ));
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
                ));
            }
            selected_symlinks.insert(entry.path.clone(), target.to_owned());
        }
    }
    for link_path in selected_symlinks.keys() {
        let resolved = resolve_symlink_chain_within_root(link_path, &selected_symlinks)?;
        if !selected_paths.contains(resolved.as_str()) {
            return Err(Error::AgentDiagnostic(
                "E_FILESYSTEM_MOUNT_ERROR: symlink target omitted or dangling".into(),
            ));
        }
    }
    for entry in selected {
        let dest = target_root.join(&entry.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|_| {
                Error::AgentDiagnostic(
                    "E_FILESYSTEM_MOUNT_ERROR: failed creating dir_ref parent".into(),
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
                fs::write(&dest, bytes).map_err(|_| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: failed writing dir_ref file".into(),
                    )
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let perm = if entry.mode == "0755" { 0o755 } else { 0o644 };
                    fs::set_permissions(&dest, fs::Permissions::from_mode(perm)).map_err(|_| {
                        Error::AgentDiagnostic(
                            "E_FILESYSTEM_MOUNT_ERROR: failed setting dir_ref file mode".into(),
                        )
                    })?;
                }
            }
            "symlink" => {
                let target = entry.target.as_deref().ok_or_else(|| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: symlink missing target".into(),
                    )
                })?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, &dest).map_err(|_| {
                    Error::AgentDiagnostic(
                        "E_FILESYSTEM_MOUNT_ERROR: failed creating symlink".into(),
                    )
                })?;
            }
            other => {
                return Err(Error::AgentDiagnostic(format!(
                    "E_FILESYSTEM_MOUNT_ERROR: unsupported dir_ref entry kind `{other}`"
                )));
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
}
