//! Host-only transport for signed AFL GitHub publication.

use af_process::{ExitPolicy, run_supervised_captured_bounded, sanitized_path};
use afl_engine::publication::{Error, GitHubIo, Subject};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

pub(super) struct HostGitHub<'a> {
    pub(super) login: &'a str,
    pub(super) push_repo: Option<&'a Path>,
    pub(super) scope: Option<CredentialScope<'a>>,
}

pub(super) struct CredentialScope<'a> {
    pub(super) directory: &'a Path,
    pub(super) gh: &'a Path,
    pub(super) git: &'a Path,
    pub(super) deadline: Instant,
    pub(super) cancellation: &'a AtomicBool,
}

const API_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded to match `afl_engine::publication::MAX_OPEN_DISPATCH_AGE` (90 s)
/// so a real Git push lasting 30-90 s is not prematurely killed by the host
/// transport while still respecting the Run deadline and cancellation.
const PUSH_TIMEOUT: Duration = Duration::from_secs(90);

impl HostGitHub<'_> {
    fn credentials(&self, command: &mut Command) -> Result<(), Error> {
        if let Some(scope) = &self.scope {
            command.env("GH_CONFIG_DIR", scope.directory);
            let bin = scope
                .gh
                .parent()
                .ok_or(Error::Invalid("GitHub executable path"))?;
            let path = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")])
                .map_err(|_| Error::Invalid("GitHub executable directory"))?;
            command.env("PATH", path);
        } else {
            credential_environment(command);
        }
        Ok(())
    }

    fn timeout_capped(&self, cap: Duration) -> Result<Duration, Error> {
        if let Some(scope) = &self.scope {
            let remaining = scope.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || scope
                    .cancellation
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(Error::AmbiguousEffect);
            }
            Ok(remaining.min(cap))
        } else {
            Ok(cap)
        }
    }

    fn timeout(&self) -> Result<Duration, Error> {
        self.timeout_capped(API_TIMEOUT)
    }

    fn push_timeout(&self) -> Result<Duration, Error> {
        self.timeout_capped(PUSH_TIMEOUT)
    }
}

impl HostGitHub<'_> {
    fn api(
        &self,
        method: &str,
        endpoint: &str,
        body: Option<&Value>,
        authorize_send: &dyn Fn() -> Result<(), Error>,
    ) -> Result<Value, Error> {
        let gh = self
            .scope
            .as_ref()
            .map_or(Path::new("gh"), |scope| scope.gh);
        let mut command = api_command(gh, method, endpoint, body.is_some());
        self.credentials(&mut command)?;
        let input = body.map(Value::to_string).map(String::into_bytes);
        authorize_send()?;
        let output = run_supervised_captured_bounded(
            &mut command,
            input,
            self.timeout()?,
            ExitPolicy::KillProcessGroup,
            self.scope.as_ref().map(|scope| scope.cancellation),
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

fn api_command(gh: &Path, method: &str, endpoint: &str, has_body: bool) -> Command {
    let mut command = Command::new(gh);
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
    if has_body {
        command.args(["--input", "-"]);
    }
    command
}

fn credential_environment(command: &mut Command) {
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
}

impl GitHubIo for HostGitHub<'_> {
    fn get(&mut self, endpoint: &str) -> Result<Value, Error> {
        self.api("GET", endpoint, None, &|| Ok(()))
    }

    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value, Error> {
        self.api("POST", endpoint, Some(body), &|| Ok(()))
    }

    fn post_mutation(
        &mut self,
        endpoint: &str,
        body: &Value,
        authorize_send: &dyn Fn() -> Result<(), Error>,
    ) -> Result<Value, Error> {
        self.api("POST", endpoint, Some(body), authorize_send)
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

    fn issue_actors(&mut self, repository: &str, issue: i64) -> Result<BTreeSet<String>, Error> {
        let (owner, name) = repository
            .split_once('/')
            .ok_or(Error::Invalid("GitHub issue admission"))?;
        let number = i32::try_from(issue).map_err(|_| Error::Invalid("GitHub issue admission"))?;
        let response = self.post(
            "graphql",
            &json!({
                "query": "query AfIssueActors($owner:String!, $name:String!, $number:Int!) {
                repository(owner:$owner, name:$name) {
                    nameWithOwner
                    issue(number:$number) {
                        number author { login } lastEditedAt
                        userContentEdits(first:100) {
                            totalCount pageInfo { hasNextPage }
                            nodes { editor { login } deletedAt }
                        }
                    }
                }
            }",
                "variables": {"owner": owner, "name": name, "number": number},
            }),
        )?;
        issue_actors(&response, repository, issue)
    }

    fn push_create(
        &mut self,
        subject: &Subject,
        full_ref: &str,
        authorize_send: &dyn Fn() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let repo = self
            .push_repo
            .ok_or(Error::Invalid("GitHub push admission"))?;
        if subject.head_sha.len() != 40 {
            return Err(Error::Invalid("GitHub commit identity"));
        }
        // Resolve only the object directory in the source checkout. Networked Git
        // must never read the checkout's config, remotes, hooks or credential helpers.
        let repo = fs::canonicalize(repo).map_err(|_| Error::Git)?;
        let git = self
            .scope
            .as_ref()
            .map_or(Path::new("git"), |scope| scope.git);
        let objects = git_output(git_command(git).arg("-C").arg(repo).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]))?;
        let objects = objects.strip_suffix('\n').ok_or(Error::Git)?;
        if !Path::new(objects).is_absolute() || objects.contains(['\n', '\r']) {
            return Err(Error::Git);
        }
        let scratch = tempfile::tempdir().map_err(|_| Error::Git)?;
        git_output(
            git_command(git)
                .args(["init", "--bare", "--template="])
                .arg(scratch.path()),
        )?;
        fs::write(
            scratch.path().join("objects/info/alternates"),
            format!("{objects}\n"),
        )
        .map_err(|_| Error::Git)?;
        let url = format!("https://github.com/{}.git", subject.repository);
        let mut command = git_command(git);
        self.credentials(&mut command)?;
        command
            .current_dir(scratch.path())
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .args([
                "-c",
                "credential.helper=!gh auth git-credential",
                "-c",
                "http.followRedirects=false",
                "-c",
                "push.followTags=false",
                "push",
                "--porcelain",
                "--no-verify",
                &format!("--force-with-lease={full_ref}:"),
                &url,
                &format!("{}:{full_ref}", subject.head_sha),
            ]);
        authorize_send()?;
        let output = git_output_with_timeout(
            &mut command,
            self.push_timeout()?,
            self.scope.as_ref().map(|scope| scope.cancellation),
        )
        .map_err(|_| Error::AmbiguousEffect)?;
        // Git can report success when the existing ref already has this OID.
        // Only the porcelain status for an actual new ref authorizes a POST.
        let expected = format!("*\t{}:{full_ref}\t[new branch]", subject.head_sha);
        if !output.lines().any(|line| line == expected) {
            return Err(Error::AmbiguousEffect);
        }
        Ok(())
    }
}

fn issue_actors(response: &Value, repository: &str, issue: i64) -> Result<BTreeSet<String>, Error> {
    let repo = &response["data"]["repository"];
    let observed = &repo["issue"];
    if response.get("errors").is_some()
        || repo["nameWithOwner"] != repository
        || observed["number"].as_i64() != Some(issue)
    {
        return Err(Error::Invalid("GitHub issue evidence"));
    }
    let edits = &observed["userContentEdits"];
    let nodes = edits["nodes"]
        .as_array()
        .ok_or(Error::Invalid("missing GitHub issue edit history"))?;
    if edits.pointer("/pageInfo/hasNextPage") != Some(&Value::Bool(false))
        || edits["totalCount"].as_u64() != Some(nodes.len() as u64)
        || !matches!(
            observed.get("lastEditedAt"),
            Some(Value::Null | Value::String(_))
        )
        || (nodes.is_empty() && !observed["lastEditedAt"].is_null())
    {
        return Err(Error::Invalid("incomplete GitHub issue edit history"));
    }
    let login = |actor: &Value| {
        actor["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .map(str::to_owned)
            .ok_or(Error::Invalid("unresolved GitHub issue actor"))
    };
    let mut actors = BTreeSet::from([login(&observed["author"])?]);
    for edit in nodes {
        if edit.get("deletedAt") != Some(&Value::Null) {
            return Err(Error::Invalid("deleted GitHub issue edit"));
        }
        actors.insert(login(&edit["editor"])?);
    }
    Ok(actors)
}

fn git_command(git: &Path) -> Command {
    let mut command = Command::new(git);
    command
        .current_dir("/")
        .env_clear()
        .env("PATH", sanitized_path())
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "");
    command
}

fn git_output(command: &mut Command) -> Result<String, Error> {
    git_output_with_timeout(command, Duration::from_secs(30), None)
}

fn git_output_with_timeout(
    command: &mut Command,
    timeout: Duration,
    cancellation: Option<&AtomicBool>,
) -> Result<String, Error> {
    let output = run_supervised_captured_bounded(
        command,
        None,
        timeout,
        ExitPolicy::KillProcessGroup,
        cancellation,
        4 * 1024 * 1024,
    );
    if output.stderr_held
        || output.truncation.is_truncated()
        || !output.status.is_ok_and(|status| status.success())
    {
        return Err(Error::Git);
    }
    String::from_utf8(output.stdout).map_err(|_| Error::Git)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_command_pins_origin_and_passes_body_on_stdin() {
        let command = api_command(Path::new("gh"), "POST", "graphql", true);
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

    #[test]
    fn host_push_timeout_matches_open_dispatch_bound_and_respects_deadline_and_cancel() {
        let unscoped = HostGitHub {
            login: "owner",
            push_repo: None,
            scope: None,
        };
        assert_eq!(unscoped.timeout().unwrap(), Duration::from_secs(30));
        assert_eq!(unscoped.push_timeout().unwrap(), Duration::from_secs(90));

        let cancel = AtomicBool::new(false);
        let long_scope = HostGitHub {
            login: "owner",
            push_repo: None,
            scope: Some(CredentialScope {
                directory: Path::new("/tmp"),
                gh: Path::new("/usr/bin/gh"),
                git: Path::new("/usr/bin/git"),
                deadline: Instant::now() + Duration::from_secs(180),
                cancellation: &cancel,
            }),
        };
        assert_eq!(long_scope.timeout().unwrap(), Duration::from_secs(30));
        assert_eq!(long_scope.push_timeout().unwrap(), Duration::from_secs(90));

        let short_scope = HostGitHub {
            login: "owner",
            push_repo: None,
            scope: Some(CredentialScope {
                directory: Path::new("/tmp"),
                gh: Path::new("/usr/bin/gh"),
                git: Path::new("/usr/bin/git"),
                deadline: Instant::now() + Duration::from_secs(20),
                cancellation: &cancel,
            }),
        };
        let short_push = short_scope.push_timeout().unwrap();
        assert!(short_push > Duration::ZERO && short_push <= Duration::from_secs(20));

        cancel.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(
            long_scope.push_timeout(),
            Err(Error::AmbiguousEffect)
        ));

        let cancel_off = AtomicBool::new(false);
        let expired_scope = HostGitHub {
            login: "owner",
            push_repo: None,
            scope: Some(CredentialScope {
                directory: Path::new("/tmp"),
                gh: Path::new("/usr/bin/gh"),
                git: Path::new("/usr/bin/git"),
                deadline: Instant::now(),
                cancellation: &cancel_off,
            }),
        };
        assert!(matches!(
            expired_scope.push_timeout(),
            Err(Error::AmbiguousEffect)
        ));
    }
}
