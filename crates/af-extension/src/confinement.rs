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

/// A separate no-network launcher for one host-selected command over a private
/// writable tree. The optional vendor cache is a host-pinned read-only snapshot.
#[cfg(unix)]
pub fn overlay_command(
    program: &Path,
    tree: &Path,
    vendor: Option<&Path>,
) -> Result<Command, Error> {
    let program = executable(program)?;
    if !tree.is_absolute()
        || !tree.is_dir()
        || vendor.is_some_and(|path| !path.is_absolute() || !path.is_dir())
    {
        return Err(Error::InvalidDeclaration);
    }
    platform_overlay(&program, tree, vendor)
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
fn platform_overlay(program: &Path, tree: &Path, vendor: Option<&Path>) -> Result<Command, Error> {
    let mut command = bubblewrap();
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
    seatbelt(PROFILE, program, &[])
}

#[cfg(target_os = "macos")]
fn platform_overlay(program: &Path, tree: &Path, vendor: Option<&Path>) -> Result<Command, Error> {
    const PROFILE: &str = r#"
(version 1)
(deny default)
(allow file-read* (literal (param "WORKER") "/dev/null")
                  (subpath "/usr/lib" "/System/Library" (param "TREE") (param "VENDOR")))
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
        .args(["-p", profile, "-D"])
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
fn platform_overlay(_: &Path, _: &Path, _: Option<&Path>) -> Result<Command, Error> {
    Err(Error::ConfinementUnavailable)
}
