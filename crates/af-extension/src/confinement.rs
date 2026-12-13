use crate::Error;
use std::path::Path;
use std::process::Command;

/// Launchers are selected by the host, with no PATH lookup or unconfined fallback.
pub(crate) fn command(program: &Path) -> Result<Command, Error> {
    let program = executable(program)?;
    let mut command = platform_command(&program)?;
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
    let mut command = bubblewrap();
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
fn bubblewrap() -> Command {
    let mut command = Command::new("/usr/bin/bwrap");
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
    command
}

#[cfg(target_os = "linux")]
fn platform_command(program: &Path) -> Result<Command, Error> {
    let mut command = bubblewrap();
    command
        .arg("--ro-bind")
        .arg(program)
        .args(["/worker", "--chdir", "/", "--", "/worker"]);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn platform_overlay(
    program: &Path,
    tree: &Path,
    vendor: Option<&Path>,
    git_entropy: bool,
) -> Result<Command, Error> {
    let mut command = bubblewrap();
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
    // Deny fork as well as network: the one-process harness cannot leave descendants holding
    // its pipes or escape the supervisor's process group. Grant only the runtime and binary.
    const PROFILE: &str = r#"
(version 1)
(deny default)
(allow file-read* file-test-existence (literal (param "WORKER") "/dev/null")
                  (subpath "/usr/lib" "/System/Library"))
(allow process-exec (literal (param "WORKER")))
(deny network*)
"#;
    seatbelt(PROFILE, program, &[])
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
    // sandbox-exec does not close inherited descriptors. Close them in the trusted launcher
    // before loading the profile, so the agent has only the three anonymous stdio pipes.
    const CLOSE_DESCRIPTORS: &str = r#"
use POSIX ();
opendir(my $fds, '/dev/fd') or die "cannot enumerate descriptors";
my @fds = grep { /^[0-9]+$/ && $_ > 2 } readdir($fds);
closedir($fds) or die "cannot close descriptor directory";
POSIX::close($_) for @fds;
exec { $ARGV[0] } @ARGV or die "cannot start sandbox";
"#;
    let mut command = Command::new("/usr/bin/perl");
    command
        .args(["-e", CLOSE_DESCRIPTORS, "--", "/usr/bin/sandbox-exec"])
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

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_command(_: &Path) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn platform_overlay(_: &Path, _: &Path, _: Option<&Path>, _: bool) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}
