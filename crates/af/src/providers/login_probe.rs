//! Shared token-free login classification for add, setup, status and detect. Callers own
//! compatibility checks, directory policy, probe scheduling and publication.

use super::*;

pub(super) enum AuthenticationProbe {
    Failed(String),
    CliCannotStart(CliInstallationFailure),
    CliIncompatible(CliIncompatibility),
    Denied(DeniedProbe),
}

impl From<String> for AuthenticationProbe {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<CliRefusal> for AuthenticationProbe {
    fn from(refusal: CliRefusal) -> Self {
        match refusal {
            CliRefusal::CannotStart(failure) => Self::CliCannotStart(failure),
            CliRefusal::Incompatible(incompatibility) => Self::CliIncompatible(incompatibility),
            CliRefusal::Denied(denied) => Self::Denied(denied),
            CliRefusal::Unchecked(reason) => Self::Failed(reason),
        }
    }
}

pub(super) enum LoginAnswer {
    Cli {
        output: ProbeOutput,
        status: String,
        auth_type: String,
        detail: String,
    },
    Session {
        auth_type: Option<&'static str>,
        subscription: String,
    },
}

pub(super) fn authentication_ready(spec: &ProviderSpec) -> Result<bool, AuthenticationProbe> {
    availability::check(spec)?;
    if let Some(auth_dir) = spec.auth_dir.as_deref() {
        validate_private_auth_directory(auth_dir)?;
    }
    let program = locate_cli(spec).map_err(AuthenticationProbe::CliCannotStart)?;
    let probe_path = sanitized_path();
    let cancelled = AtomicBool::new(false);
    check_invocation(&program, spec, &probe_path, &cancelled, None)?;
    match probe_login(&program, spec, &probe_path, &cancelled, None)? {
        LoginAnswer::Session { auth_type, .. } => Ok(auth_type.is_some()),
        LoginAnswer::Cli { status, detail, .. } => match status.as_str() {
            "authenticated" => Ok(true),
            "not authenticated" => Ok(false),
            _ => Err(if detail.is_empty() {
                format!("{} authentication status is {status}", spec.kind.name())
            } else {
                detail
            }
            .into()),
        },
    }
}

pub(super) fn probe_login(
    program: &Path,
    spec: &ProviderSpec,
    probe_path: &std::ffi::OsStr,
    cancelled: &AtomicBool,
    cap: Option<Duration>,
) -> Result<LoginAnswer, AuthenticationProbe> {
    let probe = spec.kind.login_probe().ok_or_else(|| {
        AuthenticationProbe::Failed(format!("{} has no CLI login probe", spec.kind.name()))
    })?;
    probe(&LoginProbe {
        program,
        spec,
        probe_path,
        cancelled,
        cap,
    })
}

pub(super) type LoginProbeFn = fn(&LoginProbe<'_>) -> Result<LoginAnswer, AuthenticationProbe>;

/// Machine-local inputs to a registered, token-free authentication probe.
pub(super) struct LoginProbe<'a> {
    pub(super) program: &'a Path,
    pub(super) spec: &'a ProviderSpec,
    pub(super) probe_path: &'a std::ffi::OsStr,
    pub(super) cancelled: &'a AtomicBool,
    pub(super) cap: Option<Duration>,
}

pub(super) struct CommandLogin {
    pub(super) args: &'static [&'static str],
    pub(super) timeout: Duration,
    pub(super) status_on_stderr: bool,
    pub(super) recognizes: fn(&str) -> bool,
    pub(super) parse: fn(bool, &str) -> (String, String, String),
}

impl LoginProbe<'_> {
    fn diagnose_start(&self) -> Option<CliInstallationFailure> {
        diagnose_cli(
            self.program,
            self.spec,
            self.probe_path,
            self.cancelled,
            None,
        )
    }

    pub(super) fn classify_silence(&self, error: String) -> AuthenticationProbe {
        if !probe_gave_up(&error)
            && let Some(failure) = self.diagnose_start()
        {
            return AuthenticationProbe::CliCannotStart(failure);
        }
        AuthenticationProbe::Failed(error)
    }

    pub(super) fn command(&self, login: &CommandLogin) -> Result<LoginAnswer, AuthenticationProbe> {
        let output = run_probe_capped(
            login,
            self.program,
            self.spec,
            self.probe_path,
            self.cancelled,
            None,
            self.cap,
        )
        .map_err(|error| self.classify_silence(error))?;
        let success = output.status.success();
        if !success
            && !(login.recognizes)(&output.stdout)
            && let Some(failure) = self.diagnose_start()
        {
            return Err(AuthenticationProbe::CliCannotStart(failure));
        }
        let (status, auth_type, detail) = (login.parse)(success, &output.stdout);
        Ok(LoginAnswer::Cli {
            output,
            status,
            auth_type,
            detail,
        })
    }
}
