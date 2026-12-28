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

#[cfg(unix)]
pub struct OverlayOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub complete: bool,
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
        Ok(OverlayOutput {
            status: output.status,
            stdout: output.stdout,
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
    let path = path
        .canonicalize()
        .map_err(|_| Error::ConfinementUnavailable)?;
    if !path.is_dir() {
        return Err(Error::InvalidDeclaration);
    }
    Ok(path)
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
    let mut command = Command::new("/usr/bin/perl");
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
    if !Path::new("/usr/bin/bwrap").is_file() || !Path::new("/usr/bin/perl").is_file() {
        return Err(Error::ConfinementUnavailable);
    }
    let mut command = descriptor_clean_command("/usr/bin/bwrap", "/proc/self/fd");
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
    let mut command = descriptor_clean_command("/usr/bin/sandbox-exec", "/dev/fd");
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
