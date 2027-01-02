use crate::Error;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::Command;

/// A host-admitted read-only directory or regular file exposed inside the confined
/// connector sandbox at a deterministic mount path.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct ReadOnlyMount {
    name: String,
    host_path: PathBuf,
    is_dir: bool,
}

#[cfg(unix)]
impl ReadOnlyMount {
    pub fn directory(name: impl Into<String>, path: PathBuf) -> Result<Self, Error> {
        let name = validate_mount_name(name.into())?;
        let host_path = validate_mount_path(&path, true)?;
        Ok(Self {
            name,
            host_path,
            is_dir: true,
        })
    }

    pub fn file(name: impl Into<String>, path: PathBuf) -> Result<Self, Error> {
        let name = validate_mount_name(name.into())?;
        let host_path = validate_mount_path(&path, false)?;
        Ok(Self {
            name,
            host_path,
            is_dir: false,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn guest_path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            PathBuf::from(format!("/mnt/{}", self.name))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.host_path.clone()
        }
    }
}

/// A host-admitted read-write directory exposed inside the confined connector
/// sandbox at a deterministic mount path.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct ReadWriteMount {
    name: String,
    host_path: PathBuf,
}

#[cfg(unix)]
impl ReadWriteMount {
    pub fn directory(name: impl Into<String>, path: PathBuf) -> Result<Self, Error> {
        let name = validate_mount_name(name.into())?;
        let host_path = validate_mount_path(&path, true)?;
        Ok(Self { name, host_path })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn guest_path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            PathBuf::from(format!("/mnt/{}", self.name))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.host_path.clone()
        }
    }
}

#[cfg(unix)]
const MAX_PATH_MOUNTS: usize = 16;

#[cfg(unix)]
fn validate_mount_name(name: String) -> Result<String, Error> {
    if !(1..=64).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::InvalidDeclaration);
    }
    Ok(name)
}

#[cfg(unix)]
fn validate_mount_path(path: &Path, is_dir: bool) -> Result<PathBuf, Error> {
    if !path.is_absolute() {
        return Err(Error::InvalidDeclaration);
    }
    let canonical = path.canonicalize().map_err(|_| Error::MountUnavailable)?;
    if canonical != path {
        return Err(Error::InvalidDeclaration);
    }
    if (is_dir && !canonical.is_dir()) || (!is_dir && !canonical.is_file()) {
        return Err(Error::MountUnavailable);
    }
    Ok(canonical)
}

/// Launchers are selected by the host, with no PATH lookup or unconfined fallback.
pub fn command(program: &Path) -> Result<Command, Error> {
    let program = executable(program)?;
    let mut command = platform_command(&program)?;
    command.env_clear();
    #[cfg(unix)]
    command.current_dir("/");
    Ok(command)
}

#[cfg(unix)]
pub(crate) fn command_with_mounts(
    program: &Path,
    ro_mounts: &[ReadOnlyMount],
    rw_mounts: &[ReadWriteMount],
) -> Result<Command, Error> {
    if ro_mounts.is_empty() && rw_mounts.is_empty() {
        return command(program);
    }
    if ro_mounts.len().saturating_add(rw_mounts.len()) > MAX_PATH_MOUNTS {
        return Err(Error::InvalidDeclaration);
    }
    let mut names = BTreeSet::new();
    for mount in ro_mounts {
        if !names.insert(mount.name.as_str()) {
            return Err(Error::InvalidDeclaration);
        }
        let _ = validate_mount_path(&mount.host_path, mount.is_dir)?;
    }
    for mount in rw_mounts {
        if !names.insert(mount.name.as_str()) {
            return Err(Error::InvalidDeclaration);
        }
        let _ = validate_mount_path(&mount.host_path, true)?;
    }
    let program = executable(program)?;
    let mut command = platform_command_with_mounts(&program, ro_mounts, rw_mounts)?;
    command.env_clear().current_dir("/");
    Ok(command)
}

fn executable(program: &Path) -> Result<std::path::PathBuf, Error> {
    if !program.is_absolute() {
        return Err(Error::InvalidDeclaration);
    }
    let program = program
        .canonicalize()
        .map_err(|_| Error::ConfinementUnavailable)?;
    if !program.is_file() {
        return Err(Error::ConfinementUnavailable);
    }
    Ok(program)
}

/// One bounded command over an admitted writable tree and optional read-only cache.
#[cfg(unix)]
pub struct OverlayInvocation<'a> {
    pub program: &'a Path,
    pub tree: &'a Path,
    pub vendor: Option<&'a Path>,
    /// Host-selected Git plumbing may read the Linux temporary-file entropy device.
    pub git_entropy: bool,
    pub arguments: &'a [&'a str],
    pub environment: &'a [(&'a str, &'a str)],
    pub input: Option<Vec<u8>>,
    pub deadline: std::time::Instant,
    pub cancellation: &'a std::sync::atomic::AtomicBool,
    pub output_limit: usize,
}

/// Maximum UTF-8 byte length of a screened overlay stderr diagnostic, including any
/// truncation marker.
#[cfg(unix)]
pub const MAX_OVERLAY_STDERR_BYTES: usize = 2048;

#[cfg(unix)]
const OVERLAY_STDERR_TRUNCATION_MARKER: &str = "\n<truncated>";

#[cfg(unix)]
pub struct OverlayOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    /// Screened, sanitized, host-path-scrubbed, and byte-bounded stderr diagnostic
    /// (`<= MAX_OVERLAY_STDERR_BYTES`), populated only when the process exited non-zero,
    /// stderr was neither held nor truncated by the supervisor, and whole-capture
    /// `af-redact` screening found no credential or auth material.
    pub stderr_diagnostic: Option<String>,
    pub complete: bool,
}

#[cfg(unix)]
fn strip_ansi_and_controls(text: &str, replace_controls_with_space: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: ESC '[' ... final byte in '@'..'~'
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: ESC ']' ... BEL or ST (ESC '\')
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{07}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // DCS / APC / PM / SOS: ESC ('P'|'_'|'^'|'X') ... ST (ESC '\') or BEL
                Some('P' | '_' | '^' | 'X') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{07}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Intermediate bytes + final byte, or single 2-byte ESC sequence.
                Some(next) if (' '..='/').contains(&next) => {
                    for ch in chars.by_ref() {
                        if ('0'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            // 8-bit C1 CSI
            '\u{009b}' => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            // 8-bit C1 OSC
            '\u{009d}' => {
                while let Some(next) = chars.next() {
                    if matches!(next, '\u{07}' | '\u{009c}') {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push(' '),
            other if other.is_control() => {
                if replace_controls_with_space {
                    out.push(' ');
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Strip ANSI escape sequences and non-newline control characters from diagnostic text,
/// normalizing CRLF/CR to LF and tabs to spaces.
#[cfg(unix)]
pub fn sanitize_diagnostic_text(raw: &str) -> String {
    strip_ansi_and_controls(raw, false)
}

/// Screen complete diagnostic text against the shared `af-redact` rules before any
/// truncation. Checks the raw text as well as both control-stripped and control-spaced
/// views so terminal escapes or control bytes cannot split markers or hide spaced secrets.
#[cfg(unix)]
pub fn diagnostic_has_credential_material(raw: &str) -> bool {
    let stripped = strip_ansi_and_controls(raw, false);
    let spaced = strip_ansi_and_controls(raw, true);
    af_redact::carries_auth_material(raw.as_bytes())
        || af_redact::carries_auth_material(stripped.as_bytes())
        || af_redact::carries_auth_material(spaced.as_bytes())
        || af_redact::looks_like_credential(&stripped)
        || stripped.lines().any(af_redact::looks_like_credential)
        || af_redact::looks_like_credential(&spaced)
        || spaced.lines().any(af_redact::looks_like_credential)
}

#[cfg(unix)]
fn replace_path_prefix(text: &str, prefix: &str, replacement: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    if prefix.len() <= 1 || !text.contains(prefix) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(prefix) {
        let after = &rest[at + prefix.len()..];
        let bounded = after.is_empty()
            || after.starts_with('/')
            || after.starts_with(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | ':' | ';' | ',' | ')' | ']' | '}')
            });
        let starts = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        out.push_str(&rest[..at]);
        out.push_str(if bounded && starts {
            replacement
        } else {
            prefix
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(unix)]
fn scrub_host_paths_with_home(
    text: &str,
    tree_root: Option<&Path>,
    home: Option<&std::ffi::OsStr>,
) -> String {
    let mut out = text.to_owned();
    if let Some(root) = tree_root {
        let mut prefixes = Vec::new();
        if let Some(raw) = root.to_str() {
            prefixes.push(raw.trim_end_matches('/').to_owned());
        }
        if let Ok(canon) = root.canonicalize()
            && let Some(raw) = canon.to_str()
        {
            let trimmed = raw.trim_end_matches('/').to_owned();
            if !prefixes.contains(&trimmed) {
                prefixes.push(trimmed);
            }
        }
        prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
        for prefix in prefixes {
            out = replace_path_prefix(&out, &prefix, "<overlay>");
        }
    }
    if let Some(home_os) = home
        && let Some(home_str) = home_os.to_str()
        && home_str.starts_with('/')
    {
        let mut prefixes = vec![home_str.trim_end_matches('/').to_owned()];
        if let Ok(canon) = Path::new(home_str).canonicalize()
            && let Some(raw) = canon.to_str()
        {
            let trimmed = raw.trim_end_matches('/').to_owned();
            if !prefixes.contains(&trimmed) {
                prefixes.push(trimmed);
            }
        }
        prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
        for prefix in prefixes {
            out = replace_path_prefix(&out, &prefix, "~");
        }
    }
    out
}

/// Bound diagnostic text strictly to `<= max_bytes` UTF-8 bytes, reserving space for the
/// `\n<truncated>` marker when truncation occurs and cutting only on UTF-8 char boundaries.
#[cfg(unix)]
pub fn bound_diagnostic_utf8(text: &str, max_bytes: usize) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_bytes == 0 {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_owned());
    }
    if max_bytes <= OVERLAY_STDERR_TRUNCATION_MARKER.len() {
        let mut end = max_bytes.min(trimmed.len());
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        return (!trimmed[..end].is_empty()).then(|| trimmed[..end].to_owned());
    }
    let prefix_budget = max_bytes - OVERLAY_STDERR_TRUNCATION_MARKER.len();
    let mut end = prefix_budget.min(trimmed.len());
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + OVERLAY_STDERR_TRUNCATION_MARKER.len());
    out.push_str(&trimmed[..end]);
    out.push_str(OVERLAY_STDERR_TRUNCATION_MARKER);
    debug_assert!(out.len() <= max_bytes);
    Some(out)
}

/// Screen a complete overlay child stderr capture before any truncation:
/// 1. Withhold completely when the supervisor truncated or held stderr (`!stderr_complete`).
/// 2. Screen the entire stream (raw, control-stripped, and control-spaced) with `af-redact`.
/// 3. Strip ANSI escapes and non-newline control characters.
/// 4. Scrub overlay scratch root and `$HOME` host path prefixes.
/// 5. Bound strictly to `<= MAX_OVERLAY_STDERR_BYTES` UTF-8 bytes including any marker.
#[cfg(unix)]
pub fn screen_overlay_stderr(
    stderr: &[u8],
    stderr_complete: bool,
    tree_root: Option<&Path>,
) -> Option<String> {
    screen_overlay_stderr_with_home(
        stderr,
        stderr_complete,
        tree_root,
        std::env::var_os("HOME").as_deref(),
    )
}

#[cfg(unix)]
fn screen_overlay_stderr_with_home(
    stderr: &[u8],
    stderr_complete: bool,
    tree_root: Option<&Path>,
    home: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if !stderr_complete || stderr.is_empty() {
        return None;
    }
    let raw = String::from_utf8_lossy(stderr);
    if af_redact::carries_auth_material(stderr) || diagnostic_has_credential_material(&raw) {
        return None;
    }
    let sanitized = sanitize_diagnostic_text(&raw);
    let scrubbed = scrub_host_paths_with_home(&sanitized, tree_root, home);
    bound_diagnostic_utf8(&scrubbed, MAX_OVERLAY_STDERR_BYTES)
}

#[cfg(unix)]
impl OverlayInvocation<'_> {
    pub fn run(self) -> Result<OverlayOutput, Error> {
        use af_process::{ExitPolicy, SupervisedError, run_supervised_captured_bounded_until};

        let program = executable(self.program)?;
        let tree = directory(self.tree)?;
        let vendor = self.vendor.map(directory).transpose()?;
        let mut command = platform_overlay(&program, &tree, vendor.as_deref(), self.git_entropy)?;
        if self.environment.iter().any(|(key, _)| {
            !matches!(
                *key,
                "LC_ALL"
                    | "GIT_CONFIG_NOSYSTEM"
                    | "GIT_CONFIG_GLOBAL"
                    | "GIT_ATTR_NOSYSTEM"
                    | "GIT_AUTHOR_NAME"
                    | "GIT_AUTHOR_EMAIL"
                    | "GIT_AUTHOR_DATE"
                    | "GIT_COMMITTER_NAME"
                    | "GIT_COMMITTER_EMAIL"
                    | "GIT_COMMITTER_DATE"
                    | "CARGO_NET_OFFLINE"
            )
        }) {
            return Err(Error::InvalidDeclaration);
        }
        command
            .args(self.arguments)
            .envs(self.environment.iter().copied());
        let output = run_supervised_captured_bounded_until(
            &mut command,
            self.input,
            self.deadline,
            ExitPolicy::KillProcessGroup,
            Some(self.cancellation),
            self.output_limit,
        )
        .into_result()
        .map_err(|error| match error {
            SupervisedError::Spawn(_) => Error::ConfinementUnavailable,
            SupervisedError::Cancelled => Error::Cancelled,
            SupervisedError::TimedOut { .. } => Error::TimedOut,
            _ => Error::AgentFailed,
        })?;
        let stderr_complete = !output.stderr_held && output.truncation.stderr.is_none();
        let stderr_diagnostic = (!output.status.success())
            .then(|| screen_overlay_stderr(&output.stderr, stderr_complete, Some(&tree)))
            .flatten();
        Ok(OverlayOutput {
            status: output.status,
            stdout: output.stdout,
            stderr_diagnostic,
            complete: !output.stderr_held && output.truncation.stdout.is_none(),
        })
    }
}

/// One bounded, confined child-process invocation with explicit read-only and read-write
/// mounts, a cleared environment, no network access, and no inherited RPC descriptors.
#[cfg(unix)]
pub struct ConfinedInvocation<'a> {
    pub program: &'a Path,
    pub ro_mounts: &'a [ReadOnlyMount],
    pub rw_mounts: &'a [ReadWriteMount],
    pub arguments: &'a [&'a str],
    pub deadline: std::time::Instant,
    pub cancellation: &'a std::sync::atomic::AtomicBool,
    pub output_limit: usize,
}

#[cfg(unix)]
pub struct ConfinedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub complete: bool,
}

#[cfg(unix)]
impl ConfinedInvocation<'_> {
    pub fn run(self) -> Result<ConfinedOutput, Error> {
        use af_process::{ExitPolicy, SupervisedError, run_supervised_captured_bounded_until};

        let mut command = command_with_mounts(self.program, self.ro_mounts, self.rw_mounts)?;
        command.args(self.arguments);
        let output = run_supervised_captured_bounded_until(
            &mut command,
            None,
            self.deadline,
            ExitPolicy::KillProcessGroup,
            Some(self.cancellation),
            self.output_limit,
        )
        .into_result()
        .map_err(|error| match error {
            SupervisedError::Spawn(_) => Error::ConfinementUnavailable,
            SupervisedError::Cancelled => Error::Cancelled,
            SupervisedError::TimedOut { .. } => Error::TimedOut,
            _ => Error::AgentFailed,
        })?;
        Ok(ConfinedOutput {
            status: output.status,
            stdout: output.stdout,
            complete: !output.stderr_held && output.truncation.stdout.is_none(),
        })
    }
}

#[cfg(unix)]
fn directory(path: &Path) -> Result<std::path::PathBuf, Error> {
    if !path.is_absolute() {
        return Err(Error::InvalidDeclaration);
    }
    let path = path.canonicalize().map_err(|_| Error::InvalidDeclaration)?;
    if !path.is_dir() {
        return Err(Error::InvalidDeclaration);
    }
    Ok(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const DESCRIPTOR_WRAPPER: &str = "/usr/bin/perl";

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_launcher_files(launcher: &Path, wrapper: &Path) -> Result<(), Error> {
    for path in [launcher, wrapper] {
        if !path.is_file() || rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_err() {
            return Err(Error::ConfinementUnavailable);
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn confinement_requires_both_launcher_and_descriptor_wrapper() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("absent");
    let executable = std::env::current_exe().unwrap();
    assert_eq!(check_launcher_files(&executable, &executable), Ok(()));
    for (launcher, wrapper) in [(&file, &executable), (&executable, &file)] {
        assert_eq!(
            check_launcher_files(launcher, wrapper),
            Err(Error::ConfinementUnavailable)
        );
    }
    std::fs::write(&file, b"not executable").unwrap();
    assert_eq!(
        check_launcher_files(&file, &executable),
        Err(Error::ConfinementUnavailable)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn descriptor_clean_command(program: &str, descriptor_directory: &str) -> Command {
    // The platform launchers can pass inherited descriptors through to the worker.
    // Close them in the trusted launcher while keeping the three stdio streams.
    const CLOSE_DESCRIPTORS: &str = r#"
use POSIX ();
my $directory = shift @ARGV;
opendir(my $fds, $directory) or die "cannot enumerate descriptors: $!";
my $directory_fd = fileno($fds);
$! = 0;
my @entries = readdir($fds);
die "cannot read descriptor directory: $!" if $!;
closedir($fds) or die "cannot close descriptor directory: $!";
for my $fd (@entries) {
    next unless $fd =~ /^[0-9]+$/ && $fd > 2 && $fd != $directory_fd;
    defined POSIX::close($fd) or die "cannot close descriptor $fd: $!";
}
exec { $ARGV[0] } @ARGV or die "cannot start sandbox: $!";
"#;
    let mut command = Command::new(DESCRIPTOR_WRAPPER);
    command.args(["-e", CLOSE_DESCRIPTORS, "--", descriptor_directory, program]);
    command
}

/// Launch a host-selected Node entrypoint with private stdio and a disposable home.
#[cfg(unix)]
pub fn node_prompt(
    program: &Path,
    entrypoint: &Path,
    modules: Option<&Path>,
    home: &Path,
    arguments: &[String],
) -> Result<Command, Error> {
    let program = executable(program)?;
    let entrypoint = executable(entrypoint)?;
    let home = directory(home)?;
    let modules = modules.map(directory).transpose()?;
    let mut command = platform_node_prompt(&program, &entrypoint, modules.as_deref(), &home)?;
    command.args(arguments);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn platform_node_prompt(
    program: &Path,
    entrypoint: &Path,
    modules: Option<&Path>,
    home: &Path,
) -> Result<Command, Error> {
    let mut command = bubblewrap()?;
    command.env_clear().current_dir("/");
    if let Some(modules) = modules {
        command.arg("--ro-bind").arg(modules).arg("/node_modules");
    }
    command
        .args(["--ro-bind"])
        .arg(program)
        .arg("/node")
        .args(["--ro-bind"])
        .arg(entrypoint)
        .arg("/kimi.mjs")
        .args(["--bind"])
        .arg(home)
        .arg("/home")
        .args([
            "--setenv",
            "HOME",
            "/home",
            "--setenv",
            "TMPDIR",
            "/home",
            "--setenv",
            "KIMI_CODE_HOME",
            "/home/.kimi-code",
            "--chdir",
            "/home/work",
            "--",
            "/node",
            "--require",
            "/home/bridge.cjs",
            "/kimi.mjs",
        ]);
    Ok(command)
}

#[cfg(target_os = "macos")]
fn platform_node_prompt(
    program: &Path,
    entrypoint: &Path,
    modules: Option<&Path>,
    home: &Path,
) -> Result<Command, Error> {
    const PROFILE: &str = r#"
(version 1)
(deny default)
(allow file-read* file-test-existence (literal (param "WORKER") (param "ENTRY") "/dev/null")
                  (subpath "/usr/lib" "/System/Library" (param "HOME") (param "MODULES")))
(allow file-map-executable (subpath "/usr/lib" "/System/Library"))
(allow file-read-metadata file-test-existence (path-ancestors (param "WORKER"))
                  (path-ancestors (param "ENTRY")) (path-ancestors (param "HOME")))
(allow file-write* (subpath (param "HOME")))
(allow file-write-data (literal "/dev/null"))
(allow process-exec (literal (param "WORKER")))
(allow sysctl-read)
(deny network*)
"#;
    let mut command = seatbelt(
        PROFILE,
        program,
        &[
            ("ENTRY", entrypoint),
            ("HOME", home),
            ("MODULES", modules.unwrap_or(home)),
        ],
    )?;
    command
        .env_clear()
        .current_dir(home.join("work"))
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("KIMI_CODE_HOME", home.join(".kimi-code"))
        .arg("--require")
        .arg(home.join("bridge.cjs"))
        .arg(entrypoint);
    Ok(command)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn platform_node_prompt(_: &Path, _: &Path, _: Option<&Path>, _: &Path) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}

#[cfg(target_os = "linux")]
pub(crate) fn worker_launcher(command: &Command) -> std::io::Result<Command> {
    // The trusted descriptor wrapper runs first. The namespace pipe belongs
    // to bubblewrap, before its options and the connector argument delimiter.
    let mut launcher = descriptor_clean_command("/usr/bin/bwrap", "/proc/self/fd");
    let mut args = command.get_args();
    if launcher.get_program() != command.get_program()
        || launcher.get_args().any(|arg| args.next() != Some(arg))
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    launcher.args(["--info-fd", "1"]).args(args);
    Ok(launcher)
}

#[cfg(target_os = "linux")]
fn bubblewrap() -> Result<Command, Error> {
    let launcher = "/usr/bin/bwrap";
    check_launcher_files(Path::new(launcher), Path::new(DESCRIPTOR_WRAPPER))?;
    let mut command = descriptor_clean_command(launcher, "/proc/self/fd");
    command.args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--dev-bind",
        "/dev/null",
        "/dev/null",
    ]);
    for path in ["/usr/lib", "/lib", "/lib64"] {
        if Path::new(path).is_dir() {
            command.args(["--ro-bind", path, path]);
        }
    }
    Ok(command)
}

#[cfg(target_os = "linux")]
fn platform_command(program: &Path) -> Result<Command, Error> {
    platform_command_with_mounts(program, &[], &[])
}

#[cfg(target_os = "linux")]
fn platform_command_with_mounts(
    program: &Path,
    ro_mounts: &[ReadOnlyMount],
    rw_mounts: &[ReadWriteMount],
) -> Result<Command, Error> {
    let mut command = bubblewrap()?;
    command.arg("--clearenv");
    let env_program = "/usr/bin/env";
    if !rw_mounts.is_empty() {
        if !Path::new(env_program).is_file() {
            return Err(Error::ConfinementUnavailable);
        }
        // Expose standard read-only toolchain binaries and kernel entropy when a confined
        // benchmark harness has admitted writable workspace/staging mounts, while keeping
        // `--unshare-all` (CLONE_NEWNET) network isolation intact.
        for path in ["/usr/bin", "/bin"] {
            if Path::new(path).is_dir() {
                command.args(["--ro-bind", path, path]);
            }
        }
        command.args(["--dev-bind", "/dev/urandom", "/dev/urandom"]);
    }
    for mount in ro_mounts {
        command
            .arg("--ro-bind")
            .arg(&mount.host_path)
            .arg(mount.guest_path());
    }
    for mount in rw_mounts {
        command
            .arg("--bind")
            .arg(&mount.host_path)
            .arg(mount.guest_path());
    }
    command
        .arg("--ro-bind")
        .arg(program)
        .args(["/worker", "--chdir", "/", "--"]);
    if !rw_mounts.is_empty() {
        // Bubblewrap sets PWD after --clearenv. Clear it inside the sandbox
        // using env from the already admitted read-only toolchain mount.
        command.args([env_program, "-i"]);
    }
    command.arg("/worker");
    Ok(command)
}

#[cfg(target_os = "linux")]
fn platform_overlay(
    program: &Path,
    tree: &Path,
    vendor: Option<&Path>,
    git_entropy: bool,
) -> Result<Command, Error> {
    let mut command = bubblewrap()?;
    // Mount an isolated /proc for the unshared PID namespace so confined Rust build
    // scripts and test binaries can resolve /proc/self/exe without seeing host PIDs.
    command.args(["--proc", "/proc"]);
    if git_entropy {
        // Bubblewrap adds nodev on regular binds and on --remount-ro.
        // Git needs an operable kernel entropy device for temporary files.
        command.args(["--dev-bind", "/dev/urandom", "/dev/urandom"]);
    }
    command.env_clear().current_dir("/");
    command.args(["--bind"]).arg(tree).arg("/tree");
    if let Some(vendor) = vendor {
        command.args(["--ro-bind"]).arg(vendor).arg("/vendor");
        command.env("CARGO_HOME", "/vendor");
    }
    command
        .args(["--ro-bind"])
        .arg(program)
        .args(["/tool", "--chdir", "/tree", "--", "/tool"]);
    Ok(command)
}

#[cfg(target_os = "macos")]
const DYLD: &str = r#"
; libignition opens / as its openat root before locating the OS cryptex.
(allow file-read-data file-read-metadata file-test-existence (literal "/"))
(allow file-read-metadata file-test-existence
       (path-ancestors "/System/Cryptexes/OS/System/Library/dyld")
       (path-ancestors "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld"))
(allow file-read* file-test-existence file-map-executable
       (subpath "/System/Library/dyld"
                "/System/Cryptexes/OS/System/Library/dyld"
                "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld"))
; Match the native bootstrap operations in dyld-support.sb. Path rules still
; govern these operations' filesystem access.
(allow syscall-unix
       (syscall-number SYS_open SYS_openat SYS_fstatat SYS_fstatat64 SYS_dup
                       SYS_getfsstat SYS_getfsstat64 SYS_map_with_linking_np SYS___mac_syscall))
(allow system-fcntl (fcntl-command F_ADDFILESIGS_RETURN F_CHECK_LV F_GETPATH))
(allow system-mac-syscall (require-all (mac-policy-name "Sandbox") (mac-syscall-number 2)))
"#;

#[cfg(target_os = "macos")]
fn platform_command(program: &Path) -> Result<Command, Error> {
    platform_command_with_mounts(program, &[], &[])
}

#[cfg(target_os = "macos")]
fn build_seatbelt_mounts_profile<'a>(
    ro_mounts: &'a [ReadOnlyMount],
    rw_mounts: &'a [ReadWriteMount],
) -> (String, Vec<(String, &'a Path)>) {
    // Deny fork as well as network for single-process connectors. When host-admitted
    // read-write workspace mounts are provided (e.g. benchmark harness), allow bounded
    // workspace writes, read-only toolchain execution under `/usr/bin` and `/bin`, and
    // candidate binary execution inside the bounded `work` directory while strictly
    // preserving `(deny network*)`.
    let mut profile = String::from(
        r#"
(version 1)
(deny default)
(allow file-read* file-test-existence (literal (param "WORKER") "/dev/null")
                  (subpath "/usr/lib" "/System/Library"))
(allow process-exec (literal (param "WORKER")))
; Rust's guard-page setup uses sysconf(_SC_PAGESIZE). Darwin's libc reads
; the numeric CTL_HW/HW_PAGESIZE MIB, which Seatbelt sees as hw.pagesize_compat.
(allow sysctl-read (sysctl-name "hw.pagesize_compat"))
(deny network*)
"#,
    );
    if !rw_mounts.is_empty() {
        profile.push_str(
            "(allow file-write-data (literal \"/dev/null\"))\n\
             (allow file-read* file-test-existence (literal \"/dev/urandom\") (subpath \"/usr/bin\" \"/bin\"))\n\
             (allow process-fork)\n\
             (allow process-exec (subpath \"/usr/bin\" \"/bin\"))\n",
        );
    }
    let mut params: Vec<(String, &Path)> = Vec::with_capacity(ro_mounts.len() + rw_mounts.len());
    for (index, mount) in ro_mounts.iter().enumerate() {
        let key = format!("RO_{index}");
        let matcher = if mount.is_dir { "subpath" } else { "literal" };
        profile.push_str(&format!(
            "(allow file-read* file-test-existence ({matcher} (param \"{key}\")))\n\
             (allow file-read-metadata file-test-existence (path-ancestors (param \"{key}\")))\n"
        ));
        if !rw_mounts.is_empty() && mount.is_dir && mount.name.starts_with("toolchain_") {
            profile.push_str(&format!(
                "(allow process-exec file-map-executable (subpath (param \"{key}\")))\n"
            ));
        }
        params.push((key, mount.host_path.as_path()));
    }
    for (index, mount) in rw_mounts.iter().enumerate() {
        let key = format!("RW_{index}");
        profile.push_str(&format!(
            "(allow file-read* file-write* file-test-existence (subpath (param \"{key}\")))\n\
             (allow file-read-metadata file-test-existence (path-ancestors (param \"{key}\")))\n"
        ));
        if mount.name == "work" {
            profile.push_str(&format!(
                "(allow process-exec file-map-executable (subpath (param \"{key}\")))\n"
            ));
        }
        params.push((key, mount.host_path.as_path()));
    }
    (profile, params)
}

#[cfg(target_os = "macos")]
fn platform_command_with_mounts(
    program: &Path,
    ro_mounts: &[ReadOnlyMount],
    rw_mounts: &[ReadWriteMount],
) -> Result<Command, Error> {
    let (profile, params) = build_seatbelt_mounts_profile(ro_mounts, rw_mounts);
    let param_refs: Vec<(&str, &Path)> = params.iter().map(|(k, p)| (k.as_str(), *p)).collect();
    seatbelt(&profile, program, &param_refs)
}

#[cfg(target_os = "macos")]
fn platform_overlay(
    program: &Path,
    tree: &Path,
    vendor: Option<&Path>,
    _git_entropy: bool,
) -> Result<Command, Error> {
    // Git opens /dev/null read-write and resolves the working directory via its
    // ancestors. Allow lookup of those directories without exposing their data.
    const PROFILE: &str = r#"
(version 1)
(deny default)
(allow file-read* file-test-existence (literal (param "WORKER") "/dev/null")
                  (subpath "/usr/lib" "/System/Library" (param "TREE") (param "VENDOR")))
(allow file-read-metadata file-test-existence
       (path-ancestors (param "TREE")) (path-ancestors (param "VENDOR")))
(allow file-write-data (literal "/dev/null"))
(allow file-write* (subpath (param "TREE")))
(allow process-exec (literal (param "WORKER")))
(deny network*)
"#;
    let vendor_parameter = vendor.unwrap_or(tree);
    let mut command = seatbelt(
        PROFILE,
        program,
        &[("TREE", tree), ("VENDOR", vendor_parameter)],
    )?;
    command.env_clear().current_dir(tree);
    if let Some(vendor) = vendor {
        command.env("CARGO_HOME", vendor);
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn seatbelt(profile: &str, program: &Path, paths: &[(&str, &Path)]) -> Result<Command, Error> {
    let program = program.to_str().ok_or(Error::InvalidDeclaration)?;
    let launcher = "/usr/bin/sandbox-exec";
    check_launcher_files(Path::new(launcher), Path::new(DESCRIPTOR_WRAPPER))?;
    let mut command = descriptor_clean_command(launcher, "/dev/fd");
    command
        .arg("-p")
        .arg(format!("{profile}{DYLD}"))
        .arg("-D")
        .arg(format!("WORKER={program}"));
    for (key, path) in paths {
        let path = path.to_str().ok_or(Error::InvalidDeclaration)?;
        command.arg("-D").arg(format!("{key}={path}"));
    }
    command.arg(program);
    Ok(command)
}

#[cfg(windows)]
fn platform_command(program: &Path) -> Result<Command, Error> {
    crate::default_windows_sandbox(program, "local", "extension")?.prepare_command()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_command(_: &Path) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn platform_command_with_mounts(
    _: &Path,
    _: &[ReadOnlyMount],
    _: &[ReadWriteMount],
) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn platform_overlay(_: &Path, _: &Path, _: Option<&Path>, _: bool) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}

#[cfg(target_os = "macos")]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_profile_allows_page_size_but_denies_argument_limit() {
        let getconf = Path::new("/usr/bin/getconf");
        let plain = Command::new(getconf).arg("PAGESIZE").output().unwrap();
        assert!(plain.status.success(), "{plain:?}");
        let page_size: usize = std::str::from_utf8(&plain.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(page_size.is_power_of_two());
        let confined = command(getconf).unwrap().arg("PAGESIZE").output().unwrap();
        assert!(confined.status.success(), "{confined:?}");
        assert_eq!(confined.stdout, plain.stdout);

        // ARG_MAX queries the unrelated kern.argmax sysctl via the same libc API.
        let plain = Command::new(getconf).arg("ARG_MAX").output().unwrap();
        assert!(plain.status.success(), "{plain:?}");
        let denied = command(getconf).unwrap().arg("ARG_MAX").output().unwrap();
        assert_eq!(denied.status.code(), Some(71), "{denied:?}"); // EX_OSERR
        let argument_limit_denied = String::from_utf8_lossy(&denied.stderr)
            .contains("sysconf: ARG_MAX: Operation not permitted");
        assert!(argument_limit_denied, "{denied:?}");
        let confined_page_size = std::str::from_utf8(&confined.stdout).unwrap().trim();
        println!(
            "darwin_confinement plain_page_size={page_size} confined_page_size={confined_page_size} arg_max_plain_exit={} arg_max_confined_exit={} arg_max_denied={argument_limit_denied}",
            plain.status.code().unwrap(),
            denied.status.code().unwrap()
        );
    }

    #[test]
    fn macos_bench_seatbelt_profile_permits_work_dir_exec_while_preserving_restrictions() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo_dir = root.path().join("repo");
        let toolchain_dir = root.path().join("toolchain");
        let work_dir = root.path().join("work");
        let artifact_out_dir = root.path().join("artifact_out");
        for dir in [&repo_dir, &toolchain_dir, &work_dir, &artifact_out_dir] {
            std::fs::create_dir(dir).expect("create mount dir");
        }
        let repo_dir = std::fs::canonicalize(repo_dir).expect("canonical repo");
        let toolchain_dir = std::fs::canonicalize(toolchain_dir).expect("canonical toolchain");
        let work_dir = std::fs::canonicalize(work_dir).expect("canonical work");
        let artifact_out_dir =
            std::fs::canonicalize(artifact_out_dir).expect("canonical artifact_out");

        let ro_mounts = vec![
            ReadOnlyMount::directory("repo", repo_dir.clone()).expect("repo mount"),
            ReadOnlyMount::directory("toolchain_0", toolchain_dir.clone())
                .expect("toolchain mount"),
        ];
        let rw_mounts = vec![
            ReadWriteMount::directory("work", work_dir.clone()).expect("work mount"),
            ReadWriteMount::directory("artifact_out", artifact_out_dir.clone())
                .expect("artifact_out mount"),
        ];

        let (profile, params) = build_seatbelt_mounts_profile(&ro_mounts, &rw_mounts);

        // Retains deny-default and deny-network restrictions.
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(deny network*)"));

        // Work directory (RW_0) permits read/write plus process-exec and file-map-executable
        // so candidate binaries built in the bounded work directory can execute.
        assert!(
            profile.contains(
                "(allow file-read* file-write* file-test-existence (subpath (param \"RW_0\")))"
            ),
            "work dir must be read-write:\n{profile}"
        );
        assert!(
            profile.contains("(allow process-exec file-map-executable (subpath (param \"RW_0\")))"),
            "work dir must permit process-exec and file-map-executable:\n{profile}"
        );

        // artifact_out (RW_1) remains writable but NOT executable.
        assert!(
            profile.contains(
                "(allow file-read* file-write* file-test-existence (subpath (param \"RW_1\")))"
            ),
            "artifact_out must be read-write:\n{profile}"
        );
        assert!(
            !profile.contains("process-exec file-map-executable (subpath (param \"RW_1\"))"),
            "artifact_out must NOT permit process-exec/file-map-executable:\n{profile}"
        );

        // Repository mount (RO_0) stays strictly read-only and non-executable.
        assert!(
            profile.contains("(allow file-read* file-test-existence (subpath (param \"RO_0\")))"),
            "repo mount must be readable:\n{profile}"
        );
        assert!(
            !profile.contains("file-write* (subpath (param \"RO_0\"))")
                && !profile.contains(
                    "file-read* file-write* file-test-existence (subpath (param \"RO_0\"))"
                ),
            "repo mount must NOT be writable:\n{profile}"
        );
        assert!(
            !profile.contains("process-exec file-map-executable (subpath (param \"RO_0\"))"),
            "repo mount must NOT permit process-exec/file-map-executable:\n{profile}"
        );

        // Toolchain mount (RO_1) permits execution without write access.
        assert!(
            profile.contains("(allow process-exec file-map-executable (subpath (param \"RO_1\")))"),
            "toolchain mount must permit process-exec/file-map-executable:\n{profile}"
        );
        assert!(
            !profile.contains("file-write* file-test-existence (subpath (param \"RO_1\"))"),
            "toolchain mount must NOT be writable:\n{profile}"
        );

        assert_eq!(
            params,
            vec![
                ("RO_0".to_owned(), repo_dir.as_path()),
                ("RO_1".to_owned(), toolchain_dir.as_path()),
                ("RW_0".to_owned(), work_dir.as_path()),
                ("RW_1".to_owned(), artifact_out_dir.as_path()),
            ]
        );
    }
}

#[cfg(all(test, unix))]
mod overlay_stderr_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn screen_overlay_stderr_rejects_credentials_crossing_2048_byte_boundary() {
        // 32-char mixed-case/digit credential straddling byte 2048 (16 chars before, 16 after).
        // The 2048-byte prefix alone is benign (proving truncation-before-screening would leak it).
        let mixed_run = format!("{}{}", "x ".repeat(1016), "Zx7Q".repeat(8));
        assert!(
            !diagnostic_has_credential_material(&mixed_run[..MAX_OVERLAY_STDERR_BYTES]),
            "2048-byte prefix alone must not trigger detector"
        );
        assert!(
            screen_overlay_stderr_with_home(mixed_run.as_bytes(), true, None, None).is_none(),
            "mixed-case credential crossing byte 2048 must be withheld whole"
        );

        // URL with userinfo straddling byte 2048 so '@' falls past 2048.
        let url_userinfo = format!("{}https://alice:s3cr3tpass@host/repo", "x ".repeat(1012));
        assert!(
            !diagnostic_has_credential_material(&url_userinfo[..MAX_OVERLAY_STDERR_BYTES]),
            "2048-byte prefix without '@' must not trigger detector"
        );
        assert!(
            screen_overlay_stderr_with_home(url_userinfo.as_bytes(), true, None, None).is_none(),
            "URL userinfo crossing byte 2048 must be withheld whole"
        );

        // JWT straddling byte 2048 so the header is <32 chars and dots fall past 2048.
        let jwt = format!(
            "{}eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0In0.sig",
            "x ".repeat(1010)
        );
        assert!(
            !diagnostic_has_credential_material(&jwt[..MAX_OVERLAY_STDERR_BYTES]),
            "2048-byte prefix of JWT must not trigger detector"
        );
        assert!(
            screen_overlay_stderr_with_home(jwt.as_bytes(), true, None, None).is_none(),
            "JWT crossing byte 2048 must be withheld whole"
        );

        // AWS access key straddling byte 2048.
        let aws = format!("{}AKIAIOSFODNN7EXAMPLE", "x ".repeat(1018));
        assert!(
            !diagnostic_has_credential_material(&aws[..MAX_OVERLAY_STDERR_BYTES]),
            "2048-byte prefix of AWS key must not trigger detector"
        );
        assert!(
            screen_overlay_stderr_with_home(aws.as_bytes(), true, None, None).is_none(),
            "AWS key crossing byte 2048 must be withheld whole"
        );
    }

    #[test]
    fn screen_overlay_stderr_withholds_incomplete_or_held_captures() {
        let benign = b"error: patch failed: answer:1\nerror: answer: patch does not apply\n";
        assert!(
            screen_overlay_stderr_with_home(benign, false, None, None).is_none(),
            "supervisor-truncated or held stderr must be withheld"
        );
        let screened = screen_overlay_stderr_with_home(benign, true, None, None)
            .expect("complete benign stderr should pass");
        assert!(screened.contains("error: patch failed: answer:1"));

        // Verify real supervisor stderr truncation indicator (`truncation.stderr.is_some()`)
        // withholds diagnostics through `OverlayInvocation::run` (or directly via supervisor
        // if nested confinement is unavailable).
        let dir = tempfile::tempdir().unwrap();
        let shell = if cfg!(target_os = "macos") {
            Path::new("/bin/bash")
        } else {
            Path::new("/bin/sh")
        };
        let args = [
            "-c",
            "i=0; while [ $i -lt 20 ]; do printf 'error: patch failed: answer:1\\n' >&2; i=$((i+1)); done; exit 1",
        ];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        match (OverlayInvocation {
            program: shell,
            tree: dir.path(),
            vendor: None,
            git_entropy: false,
            arguments: &args,
            environment: &[],
            input: None,
            deadline,
            cancellation: &cancel,
            output_limit: 64,
        })
        .run()
        {
            Ok(out) => {
                assert!(!out.status.success());
                assert_eq!(
                    out.stderr_diagnostic, None,
                    "OverlayInvocation::run must withhold stderr when supervisor truncates stderr"
                );
            }
            Err(Error::ConfinementUnavailable) => {
                let mut cmd = Command::new(shell);
                cmd.args(args);
                let out = af_process::run_supervised_captured_bounded_until(
                    &mut cmd,
                    None,
                    deadline,
                    af_process::ExitPolicy::KillProcessGroup,
                    Some(&cancel),
                    64,
                )
                .into_result()
                .unwrap();
                assert!(out.truncation.stderr.is_some());
                assert_eq!(
                    screen_overlay_stderr(
                        &out.stderr,
                        !out.stderr_held && out.truncation.stderr.is_none(),
                        Some(dir.path()),
                    ),
                    None
                );
            }
            Err(other) => panic!("unexpected overlay invocation error: {other:?}"),
        }
    }

    #[test]
    fn screen_overlay_stderr_strips_ansi_escapes_and_control_bytes_before_screening() {
        // ANSI CSI embedded inside an auth marker must still be detected and withheld.
        assert!(
            screen_overlay_stderr_with_home(
                b"error: patch failed near refresh\x1b[0m_token=secret",
                true,
                None,
                None,
            )
            .is_none()
        );
        // Backspace splitting a marker must still be detected and withheld.
        assert!(
            screen_overlay_stderr_with_home(
                b"error: patch failed near to\x08ken=secret",
                true,
                None,
                None,
            )
            .is_none()
        );
        // Control byte separating password and value must still be detected and withheld.
        assert!(
            screen_overlay_stderr_with_home(b"error: password\x08hunter2", true, None, None,)
                .is_none()
        );
        // Benign ANSI and control bytes are stripped from surfaced output.
        let cleaned = screen_overlay_stderr_with_home(
            b"\x1b[31merror:\x1b[0m \x1b]0;title\x07patch failed: answer:1\x07\r\n",
            true,
            None,
            None,
        )
        .expect("benign stderr after stripping controls");
        assert_eq!(cleaned, "error: patch failed: answer:1");
        assert!(!cleaned.chars().any(|c| c.is_control() && c != '\n'));
    }

    #[test]
    fn screen_overlay_stderr_scrubs_overlay_and_home_paths() {
        let tree = Path::new("/private/var/folders/xx/afl-overlay-123");
        let home = OsStr::new("/Users/alice");
        let raw = concat!(
            "fatal: Unable to create '/private/var/folders/xx/afl-overlay-123/.git/index.lock': File exists\n",
            "hint: check /Users/alice/work/repo and /Users/alice2/other\n",
        );
        let scrubbed =
            screen_overlay_stderr_with_home(raw.as_bytes(), true, Some(tree), Some(home))
                .expect("benign scrubbed stderr");
        assert!(
            scrubbed.contains("'<overlay>/.git/index.lock'"),
            "{scrubbed}"
        );
        assert!(scrubbed.contains("~/work/repo"), "{scrubbed}");
        assert!(scrubbed.contains("/Users/alice2/other"), "{scrubbed}");
        assert!(!scrubbed.contains("/Users/alice/work"), "{scrubbed}");
        assert!(!scrubbed.contains("afl-overlay-123"), "{scrubbed}");
    }

    #[test]
    fn bound_diagnostic_utf8_strictly_enforces_2048_byte_cap_with_marker() {
        // Exact 2048 ASCII bytes fits without truncation marker.
        let exact_ascii = "x".repeat(MAX_OVERLAY_STDERR_BYTES);
        let out = bound_diagnostic_utf8(&exact_ascii, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert_eq!(out.len(), MAX_OVERLAY_STDERR_BYTES);
        assert!(!out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));

        // 2049 ASCII bytes truncates to strictly <= 2048 bytes including the 12-byte marker.
        let over_ascii = "x".repeat(MAX_OVERLAY_STDERR_BYTES + 1);
        let out = bound_diagnostic_utf8(&over_ascii, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert_eq!(out.len(), MAX_OVERLAY_STDERR_BYTES);
        assert!(out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));

        // Exact 2048 UTF-8 bytes of 2-byte chars (1024 * 'é') fits without marker.
        let exact_utf8 = "é".repeat(1024);
        assert_eq!(exact_utf8.len(), MAX_OVERLAY_STDERR_BYTES);
        let out = bound_diagnostic_utf8(&exact_utf8, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert_eq!(out.len(), MAX_OVERLAY_STDERR_BYTES);
        assert!(!out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));

        // 1025 * 'é' (2050 bytes) truncates cleanly on char boundary to <= 2048 bytes.
        let over_utf8 = "é".repeat(1025);
        let out = bound_diagnostic_utf8(&over_utf8, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert!(out.len() <= MAX_OVERLAY_STDERR_BYTES, "len={}", out.len());
        assert!(out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));

        // Offset multibyte boundary: 'a' + 1024 * 'é' (2049 bytes) backs up to 2035 + 12 = 2047.
        let offset_utf8 = format!("a{}", "é".repeat(1024));
        let out = bound_diagnostic_utf8(&offset_utf8, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert_eq!(out.len(), 2047);
        assert!(out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));

        // 3-byte and 4-byte UTF-8 characters.
        let three_byte = "€".repeat(683);
        let out = bound_diagnostic_utf8(&three_byte, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert!(out.len() <= MAX_OVERLAY_STDERR_BYTES);
        assert!(out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));

        let four_byte = "😀".repeat(513);
        let out = bound_diagnostic_utf8(&four_byte, MAX_OVERLAY_STDERR_BYTES).unwrap();
        assert!(out.len() <= MAX_OVERLAY_STDERR_BYTES);
        assert!(out.ends_with(OVERLAY_STDERR_TRUNCATION_MARKER));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use af_process::{ExitPolicy, run_supervised_socket};
    use rustix::io::{FdFlags, fcntl_dupfd_cloexec, fcntl_setfd};
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    #[test]
    fn descriptor_launcher_closes_high_fds_and_preserves_duplex_stdio() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let inherited = fcntl_dupfd_cloexec(&file, 64).unwrap();
        fcntl_setfd(&inherited, FdFlags::empty()).unwrap();
        let mut command = descriptor_clean_command("/bin/sh", "/proc/self/fd");
        command
            .env_clear()
            .args([
                "-c",
                r#"test ! -e "/proc/self/fd/$1" && IFS= read -r request && printf 'reply:%s' "$request" >&0"#,
                "--",
                &inherited.as_raw_fd().to_string(),
            ]);
        let result = run_supervised_socket(
            &mut command,
            Instant::now() + Duration::from_secs(5),
            ExitPolicy::KillProcessGroup,
            &[],
            |socket| crate::rpc_fd::FrameWriter(socket).write_all(b"bench\n"),
            |socket| {
                let mut reply = [0; 11];
                socket.read_exact(&mut reply).map(|()| reply)
            },
        )
        .expect("run descriptor launcher");
        assert!(result.status.success(), "{:?}", result.stderr);
        result.input.expect("send request");
        assert_eq!(&result.output.expect("read reply"), b"reply:bench");
    }
}
