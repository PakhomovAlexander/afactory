use crate::Error;
use std::path::Path;
use std::process::Command;

/// Launchers are selected by the host, with no PATH lookup or unconfined fallback.
pub(crate) fn command(program: &Path) -> Result<Command, Error> {
    if !program.is_absolute() {
        return Err(Error::InvalidDeclaration);
    }
    let program = program
        .canonicalize()
        .map_err(|_| Error::ConfinementUnavailable)?;
    if !program.is_file() {
        return Err(Error::ConfinementUnavailable);
    }
    let mut command = platform_command(&program)?;
    command.env_clear().current_dir("/");
    Ok(command)
}

#[cfg(target_os = "linux")]
fn platform_command(program: &Path) -> Result<Command, Error> {
    let mut command = Command::new("/usr/bin/bwrap");
    command.args([
        "--unshare-all",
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
        .arg("--ro-bind")
        .arg(program)
        .args(["/worker", "--chdir", "/", "--", "/worker"]);
    Ok(command)
}

#[cfg(target_os = "macos")]
fn platform_command(program: &Path) -> Result<Command, Error> {
    // Deny fork as well as network: the one-process harness cannot leave descendants holding
    // its pipes or escape the supervisor's process group. Grant only the runtime and binary.
    const PROFILE: &str = r#"
(version 1)
(deny default)
(allow file-read* (literal (param "WORKER") "/dev/null")
                  (subpath "/usr/lib" "/System/Library"))
(allow process-exec (literal (param "WORKER")))
(deny network*)
"#;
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
        .args(["-p", PROFILE, "-D"])
        .arg(format!("WORKER={program}"))
        .arg(program);
    Ok(command)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_command(_: &Path) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}
