//! Host-only transport for the signed AFL merge sink.

use af_process::{ExitPolicy, run_supervised_captured_bounded, sanitized_path};
use afl_engine::publication::{Error, GitHubIo, Subject};
use serde_json::Value;
use std::{collections::BTreeSet, process::Command, time::Duration};

pub(super) struct HostGitHub<'a> {
    pub(super) login: &'a str,
}

impl HostGitHub<'_> {
    fn api(&self, method: &str, endpoint: &str, body: Option<&Value>) -> Result<Value, Error> {
        let mut command = api_command(method, endpoint, body.is_some());
        let output = run_supervised_captured_bounded(
            &mut command,
            body.map(Value::to_string).map(String::into_bytes),
            Duration::from_secs(30),
            ExitPolicy::KillProcessGroup,
            None,
            4 * 1024 * 1024,
        );
        if output.stderr_held || output.truncation.is_truncated() {
            return Err(Error::AmbiguousEffect);
        }
        let value: Value =
            serde_json::from_slice(&output.stdout).map_err(|_| Error::AmbiguousEffect)?;
        match output.status {
            Ok(status) if status.success() => Ok(value),
            // gh reports GraphQL errors with a failing exit code. Preserve
            // the structured errors so the adapter can recognize refusals.
            Ok(status) if status.code() == Some(1) && endpoint == "graphql" => {
                if value["errors"]
                    .as_array()
                    .is_some_and(|errors| !errors.is_empty())
                    && (value["data"].is_null()
                        || value.pointer("/data/updateRefs") == Some(&Value::Null))
                {
                    Ok(value)
                } else {
                    Err(Error::AmbiguousEffect)
                }
            }
            _ => Err(Error::AmbiguousEffect),
        }
    }
}

fn api_command(method: &str, endpoint: &str, has_body: bool) -> Command {
    let mut command = Command::new("gh");
    command
        .current_dir("/")
        .env_clear()
        .env("PATH", sanitized_path())
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_PAGER", "cat")
        .args([
            "api",
            "--hostname",
            "github.com",
            "--method",
            method,
            endpoint,
        ]);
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
    if has_body {
        command.args(["--input", "-"]);
    }
    command
}

impl GitHubIo for HostGitHub<'_> {
    fn get(&mut self, endpoint: &str) -> Result<Value, Error> {
        self.api("GET", endpoint, None)
    }

    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value, Error> {
        self.api("POST", endpoint, Some(body))
    }

    fn publisher_login(&mut self) -> Result<String, Error> {
        self.get("user")?["login"]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error::AmbiguousEffect)
    }

    fn merge_actor(&mut self) -> Result<String, Error> {
        if self.publisher_login()? != self.login || self.login.is_empty() {
            return Err(Error::Invalid("GitHub merge actor admission"));
        }
        Ok(self.login.to_owned())
    }

    fn issue_actors(&mut self, _repository: &str, _issue: i64) -> Result<BTreeSet<String>, Error> {
        Err(Error::Invalid("GitHub host transport supports merge only"))
    }

    fn push_create(&mut self, _subject: &Subject, _full_ref: &str) -> Result<(), Error> {
        Err(Error::Invalid("GitHub host transport supports merge only"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_command_pins_origin_and_passes_body_on_stdin() {
        let command = api_command("POST", "graphql", true);
        assert_eq!(command.get_program(), "gh");
        assert_eq!(command.get_current_dir(), Some(std::path::Path::new("/")));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "api",
                "--hostname",
                "github.com",
                "--method",
                "POST",
                "graphql",
                "--input",
                "-"
            ]
        );
        for (key, _) in command.get_envs() {
            assert!(!key.to_string_lossy().contains("TOKEN"));
            assert_ne!(key, "GH_HOST");
            assert_ne!(key, "SSH_AUTH_SOCK");
        }
    }
}
