//! ADR-0112 terminal login. The setup coordinator checks the operator's opt-in and owns the
//! context lock. The native CLI inherits the terminal streams directly.

use super::*;
use af_runner::provider::{TerminalContext, TerminalLogin};

pub(super) fn run_interactive_login(spec: &ProviderSpec) -> Result<(), String> {
    availability::check(spec)?;
    let TerminalLogin::Cli {
        args,
        setup_args,
        context,
    } = &spec.kind.descriptor().terminal_login
    else {
        return Err(login_command(spec));
    };
    let cli = spec.kind.cli().ok_or("terminal login requires a CLI")?;
    let executable = cli.invocation.program;
    let program =
        resolve_program(executable).ok_or_else(|| format!("{executable} is not on PATH"))?;
    let auth_dir = spec
        .auth_dir
        .as_deref()
        .ok_or("provider setup requires an explicit auth directory")?;
    validate_private_auth_directory(auth_dir)?;
    protect_login_memory()?;
    eprintln!("{LOGIN_SECURITY_WARNING}");
    eprintln!(
        "starting interactive {} login for {}",
        spec.kind.name(),
        auth_dir.display()
    );
    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir(Path::new("/"))
        .env("PATH", sanitized_path());
    for name in [
        "HOME",
        "USER",
        "TERM",
        "COLORTERM",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.args(*args).args(*setup_args);
    match context {
        TerminalContext::Selector(selector) => {
            command.env(selector, auth_dir);
        }
        TerminalContext::DirectoryArg {
            flag,
            trailing_args,
        } => {
            command.arg(flag).arg(auth_dir).args(*trailing_args);
        }
    }
    let status = af_process::reap::status(&mut command)
        .map_err(|error| format!("cannot start {} login: {error}", spec.kind.name()))?;
    if !status.success() {
        return Err(format!(
            "{} login exited with {status}; no provider was registered",
            spec.kind.name()
        ));
    }
    Ok(())
}

/// Render the command for the exact context the CLI would use.
pub(super) fn login_command(spec: &ProviderSpec) -> String {
    format_login_command(spec.kind, spec.auth_dir.as_deref())
}

pub(super) fn format_login_command(kind: ProviderKind, auth_dir: Option<&Path>) -> String {
    let (args, context) = match &kind.descriptor().terminal_login {
        TerminalLogin::Unsupported { guidance } => return (*guidance).into(),
        TerminalLogin::Cli { args, context, .. } => (args, context),
    };
    let cli = kind.cli().expect("terminal login requires a CLI");
    let command = format!("{} {}", cli.invocation.program, args.join(" "));
    let Some(auth_dir) = auth_dir else {
        return command;
    };
    match (context, auth_dir.to_str()) {
        (TerminalContext::Selector(selector), Some(dir)) => {
            format!("{selector}={} {command}", shell_words::quote(dir))
        }
        (TerminalContext::Selector(selector), None) => format!(
            "set {selector} to the displayed non-UTF-8 auth directory, then run `{command}`"
        ),
        (
            TerminalContext::DirectoryArg {
                flag,
                trailing_args,
            },
            Some(dir),
        ) => format!(
            "{command} {flag} {} {}",
            shell_words::quote(dir),
            trailing_args.join(" ")
        ),
        (
            TerminalContext::DirectoryArg {
                flag,
                trailing_args,
            },
            None,
        ) => {
            format!("run `{command} {flag} <dir> {}`", trailing_args.join(" "))
        }
    }
}
