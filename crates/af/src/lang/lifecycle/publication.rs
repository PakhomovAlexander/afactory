//! Repository-scoped host registrations for the signed Git publication sink.

use std::{
    borrow::Borrow,
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use afl_engine::{
    approval::{self, Admission, DecisionSpec, PreparedDecision},
    publication::{
        Approval, Error, GateEvidence, GitHub, GitHubIo, MERGE, OPEN, Pin, Publication, RunReport,
        Subject, Target, Verification, inspect_diff, publication_oid,
    },
    reducer::{
        self,
        execution::{
            Allowance, Call, DispatchKind, OperationPin, PublicationAdapter, PublicationCall,
        },
    },
    storage::{DecisionStatus, Store},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    LoadedPin, Result, State, digest, failure, host, io_failure,
    local_git::{LocalGit, verify_program},
    open_regular, read_text, refused,
};
use crate::lang::{
    github::{CredentialScope, HostGitHub},
    run_report::{check_report_key, sign_report},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    branches: BTreeSet<String>,
    gh: PathBuf,
    git: PathBuf,
    publisher_login: String,
    publisher_key: String,
    open: Option<Open>,
    merge: Option<Merge>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Open {
    gh_config_dir: PathBuf,
    signing_key: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Merge {
    gh_config_dir: PathBuf,
    login: String,
    git_repository: PathBuf,
}

impl Configuration {
    pub(super) fn gh(&self) -> &Path {
        &self.gh
    }

    pub(super) fn readonly_gh_config_dir(&self) -> Option<&Path> {
        self.open
            .as_ref()
            .map(|open| open.gh_config_dir.as_path())
            .or_else(|| {
                self.merge
                    .as_ref()
                    .map(|merge| merge.gh_config_dir.as_path())
            })
    }

    pub(super) fn handles(&self, operation: &str) -> bool {
        match operation {
            OPEN => self.open.is_some(),
            MERGE => self.merge.is_some(),
            _ => false,
        }
    }

    pub(super) fn declaration(&self, repository: &str, operation: &str) -> Result<OperationPin> {
        if !self.handles(operation) || self.branches.is_empty() || self.publisher_login.is_empty() {
            return Err(refused("incomplete AFL GitHub publication registration"));
        }
        let bytes = serde_json::to_vec(&json!([
            "afl/github-publication-adapter@1",
            repository,
            operation,
            self
        ]))
        .map_err(refused)?;
        Ok(OperationPin {
            adapter_digest: digest(&bytes),
            authority_instance_id: format!("github-publication:{repository}"),
            kind: DispatchKind::RemoteMutation,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        })
    }

    fn account(&self, operation: &str) -> reducer::Result<(&str, &Path)> {
        match operation {
            OPEN => self
                .open
                .as_ref()
                .map(|open| (self.publisher_login.as_str(), open.gh_config_dir.as_path())),
            MERGE => self
                .merge
                .as_ref()
                .map(|merge| (merge.login.as_str(), merge.gh_config_dir.as_path())),
            _ => None,
        }
        .filter(|(login, _)| !login.is_empty())
        .ok_or_else(|| reducer::Error::AdapterUnavailable(operation.into()))
    }
}

pub(super) struct GitHubPublication<'a> {
    pub(super) config: &'a Configuration,
    pub(super) repository: &'a str,
    pub(super) local_git: Option<LocalGit<'a>>,
    pub(super) state: &'a State,
    pub(super) host: &'a host::Host,
}

impl GitHubPublication<'_> {
    pub(super) fn authorize(&self, call: &Call<'_>) -> reducer::Result<()> {
        self.config.account(call.operation)?;
        if call.pin.kind != DispatchKind::RemoteMutation
            || call.provider.is_some()
            || call.arguments["repo"] != self.repository
            || !self.config.branches.contains(field(call, "base_branch")?)
        {
            return Err(reducer::Error::Invalid("GitHub publication host scope"));
        }
        Ok(())
    }

    fn with_target<T, S: Borrow<Store>>(
        &self,
        call: &PublicationCall<'_>,
        store: S,
        deadline: Instant,
        record_patch: bool,
        action: impl FnOnce(S, &Publication<'_>, &mut GitHub<'_, HostGitHub<'_>>) -> reducer::Result<T>,
    ) -> reducer::Result<T> {
        let timing = call.timing;
        let invocation = call.call;
        self.authorize(invocation)?;
        let subject = Subject {
            repository: self.repository.into(),
            base_branch: field(invocation, "base_branch")?.into(),
            base_sha: publication_oid(field(invocation, "base_sha")?).into(),
            head_sha: publication_oid(field(invocation, "head_sha")?).into(),
        };
        let (login, directory) = self.config.account(invocation.operation)?;
        if deadline <= Instant::now() {
            return Err(reducer::Error::Deadline);
        }
        private_path(directory, true)?;
        for program in [&self.config.gh, &self.config.git] {
            verify_program(program).map_err(failure)?;
        }
        if self.config.gh.file_name().is_none_or(|name| name != "gh") {
            return Err(reducer::Error::Invalid("publication gh executable name"));
        }
        let scope = Some(CredentialScope {
            directory,
            gh: &self.config.gh,
            git: &self.config.git,
            deadline,
            cancellation: invocation.cancellation,
        });
        if invocation.operation == OPEN {
            let gate_frame = call
                .gate
                .ok_or(reducer::Error::Invalid("publication gate frame"))?;
            let issue = number(invocation, "issue_number")?;
            let bytes = store
                .borrow()
                .checkpoint(self.local_git()?.run, gate_frame)?
                .ok_or(reducer::Error::Invalid("publication gate checkpoint"))?;
            let evidence: GateEvidence = serde_json::from_slice(&bytes)?;
            if evidence.evidence_digest().map_err(publication_error)?
                != field(invocation, "evidence_digest")?
                || evidence.body(issue).map_err(publication_error)? != field(invocation, "summary")?
            {
                return Err(reducer::Error::Invalid("compiled publication evidence"));
            }
            let snapshot = self
                .local_git()?
                .publication_repository(invocation, deadline)?;
            let (git, patch) =
                inspect_diff(snapshot.path(), &subject).map_err(publication_error)?;
            if git.diff_digest != field(invocation, "diff_digest")?
                || invocation.arguments["changed_paths"] != json!(git.changed_paths)
            {
                return Err(reducer::Error::Invalid("compiled publication Git subject"));
            }
            if record_patch {
                self.state
                    .put("patch", &git.diff_digest, &patch)
                    .map_err(failure)?;
            }
            let mut io = HostGitHub {
                login,
                push_repo: Some(snapshot.path()),
                scope,
            };
            if io.publisher_login().map_err(publication_error)? != login {
                return Err(reducer::Error::Invalid("GitHub publication account"));
            }
            timing.sample().map_err(publication_error)?;
            let mut remote = GitHub::new(self.repository, &mut io);
            return action(
                store,
                &Publication {
                    repo: snapshot.path(),
                    subject: &subject,
                    frame: invocation.frame,
                    target: Target::Open {
                        issue,
                        gate_frame,
                        local_tree_ref: Some(field(invocation, "tree_ref")?),
                    },
                },
                &mut remote,
            );
        }

        let merge = self
            .config
            .merge
            .as_ref()
            .ok_or(reducer::Error::Invalid("merge registration"))?;
        let repo = merge_repository(&merge.git_repository)?;
        let pr_number = number(invocation, "pr_number")?;
        if !invocation.arguments["review_summary"].is_null() {
            return Err(reducer::Error::Invalid(
                "unsupported merge review summary binding",
            ));
        }
        let (git, _) = inspect_diff(repo, &subject).map_err(publication_error)?;
        if git.diff_digest != field(invocation, "diff_digest")? {
            return Err(reducer::Error::Invalid("compiled merge Git subject"));
        }
        let mut io = HostGitHub {
            login,
            push_repo: None,
            scope,
        };
        io.merge_actor().map_err(publication_error)?;
        timing.sample().map_err(publication_error)?;
        // Read the signed opening envelope before invoking the sink. Its exact live
        // PR identity and sponsor linkage are checked by Publication itself.
        let pr = io
            .get(&format!("repos/{}/pulls/{pr_number}", self.repository))
            .map_err(publication_error)?;
        timing.sample().map_err(publication_error)?;
        let body = pr["body"]
            .as_str()
            .ok_or(reducer::Error::Invalid("GitHub PR body"))?;
        let envelope = RunReport::from_body(body).map_err(publication_error)?;
        let opening_pin = LoadedPin::reopen(self.state, envelope.pin_digest(), self.host, false)
            .map_err(failure)?;
        let source = read_text(&opening_pin.pin.source).map_err(failure)?;
        let ir = opening_pin.publication_ir().map_err(failure)?;
        let live = timing.sample().map_err(publication_error)?;
        let report = envelope
            .verify(&Verification {
                git: repo,
                source: source.as_bytes(),
                ir: &ir,
                pin_digest: envelope.pin_digest(),
                subject: &subject,
                trust: &opening_pin.trust,
                // The sink applies current revocations for new authority.
                // Reconciliation uses the already consumed opening receipt.
                revoked: &BTreeSet::new(),
                publisher_key: &self.config.publisher_key,
                publisher_login: &self.config.publisher_login,
                now_ms: live.observed_utc_ms,
            })
            .map_err(publication_error)?;
        let mut remote = GitHub::new(self.repository, &mut io);
        action(
            store,
            &Publication {
                repo,
                subject: &subject,
                frame: invocation.frame,
                target: Target::Merge {
                    number: pr_number,
                    report: &report,
                },
            },
            &mut remote,
        )
    }

    fn local_git(&self) -> reducer::Result<LocalGit<'_>> {
        self.local_git
            .ok_or(reducer::Error::Invalid("publication local Git repository"))
    }
}

impl PublicationAdapter for GitHubPublication<'_> {
    fn prepare(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        mut spec: DecisionSpec,
        admission: &Admission<'_>,
        ttl_ms: i64,
        record: bool,
    ) -> reducer::Result<PreparedDecision> {
        let run_id = spec.run_id.clone();
        let frame = spec.frame.clone();
        let step_id = spec.step_id.clone();
        let decision_recorded = |store: &Store| -> reducer::Result<bool> {
            let recorded = store
                .current_decision_key(&run_id, &frame, &step_id)?
                .is_some();
            if !recorded && store.checkpoint(&run_id, &frame)?.is_some() {
                return Err(reducer::Error::Approval(approval::Error::Store(
                    afl_engine::storage::Error::Conflict("decision checkpoint"),
                )));
            }
            Ok(recorded)
        };
        let recorded = decision_recorded(store)?;
        let timing = call.timing;
        timing.sample().map_err(publication_error)?;
        let (login, _) = self.config.account(call.call.operation)?;
        spec.exclude_principals
            .insert(admission.trust.resolve_github(login)?.into());
        if let Some(open) = &self.config.open
            && call.call.operation == OPEN
        {
            let result = private_path(&open.signing_key, false).and_then(|()| {
                check_report_key(&open.signing_key, &self.config.publisher_key)
                    .map_err(publication_error)
            });
            recheck_pending_consumer(result, recorded, || decision_recorded(store))?;
        }
        let result = self.with_target(
            call,
            &mut *store,
            call.deadline,
            true,
            |store, target, remote| {
                target
                    .prepare_relative(store, spec, remote, ttl_ms, record, timing)
                    .map_err(publication_error)
            },
        );
        recheck_pending_consumer(result, recorded, || decision_recorded(store))
    }

    fn lookup(
        &self,
        call: &Call<'_>,
        lookup: &afl_engine::publication::PublicationLookup<'_>,
    ) -> reducer::Result<Option<afl_engine::publication::Receipt>> {
        self.authorize(call)?;
        let (login, directory) = self.config.account(call.operation)?;
        private_path(directory, true)?;
        for program in [&self.config.gh, &self.config.git] {
            verify_program(program).map_err(failure)?;
        }
        if self.config.gh.file_name().is_none_or(|name| name != "gh") {
            return Err(reducer::Error::Invalid("publication gh executable name"));
        }
        let deadline = Instant::now()
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        let mut io = HostGitHub {
            login,
            push_repo: None,
            scope: Some(CredentialScope {
                directory,
                gh: &self.config.gh,
                git: &self.config.git,
                deadline,
                cancellation: call.cancellation,
            }),
        };
        if io.publisher_login().map_err(publication_error)? != login {
            return Err(reducer::Error::Invalid("GitHub publication account"));
        }
        lookup
            .observe(&mut GitHub::new(self.repository, &mut io))
            .map_err(publication_error)
    }

    fn check_pending_consumer(
        &self,
        pending: &afl_engine::publication::PendingConsumer<'_>,
    ) -> reducer::Result<()> {
        self.with_target(
            &pending.call,
            pending.store,
            pending.call.deadline,
            false,
            |_, target, remote| pending.check(target, remote).map_err(publication_error),
        )
        .map_err(pending_consumer_error)
    }

    fn publish(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        approval: Approval<'_>,
        admission: &Admission<'_>,
    ) -> reducer::Result<Value> {
        use afl_engine::publication::Publisher;

        let timing = call.timing;
        let initial = timing.sample().map_err(publication_error)?;
        let (prepared, status) = approval::inspect(store, approval.key)?;
        let deadline = if status == DecisionStatus::Pending
            && let Ok(remaining) = prepared.remaining_ms(initial.now_ms)
        {
            call.deadline
                .min(Instant::now() + Duration::from_millis(remaining))
        } else {
            call.deadline
        };
        let open_pin = if call.call.operation == OPEN {
            let run = approval::read_run(store, &approval.key.run_id, admission.trust)?;
            Some(read_open_pin(self.state, &run.pin_digest, status)?)
        } else {
            None
        };
        let open = self.config.open.as_ref().zip(open_pin.as_ref());
        let sign = |bytes: &[u8]| {
            let (config, _) = open.ok_or(Error::Report)?;
            private_path(&config.signing_key, false).map_err(|error| match error {
                reducer::Error::HostUnavailable(_) => Error::Host(Box::new(error)),
                _ => Error::Report,
            })?;
            sign_report(&config.signing_key, bytes)
        };
        let publisher = open.map(|(_, pin)| Publisher {
            pin,
            login: &self.config.publisher_login,
            public_key: &self.config.publisher_key,
            sign: &sign,
        });
        let key = approval.key;
        let mut entered = false;
        let result = self.with_target(
            call,
            &mut *store,
            deadline,
            true,
            |store, target, remote| {
                entered = true;
                target
                    .publish(
                        store,
                        approval,
                        admission,
                        publisher.as_ref(),
                        remote,
                        timing,
                    )
                    .map_err(|error| match error {
                        Error::AmbiguousEffect => {
                            reducer::Error::UnknownOutcome(call.call.frame.as_str().to_owned())
                        }
                        error => publication_error(error),
                    })
            },
        );
        let receipt = recheck_pending_consumer(result, !entered, || {
            let (_, status) = approval::inspect(store, key)?;
            Ok(status == DecisionStatus::Pending)
        })?;
        #[cfg(test)]
        if fs::remove_file(self.state.0.join("stop-after-publication-result")).is_ok() {
            std::process::exit(99);
        }
        Ok(receipt.call_result(self.repository))
    }
}

fn read_open_pin(state: &State, pin_digest: &str, status: DecisionStatus) -> reducer::Result<Pin> {
    let result = state
        .get("pin", pin_digest)
        .map_err(failure)
        .and_then(|bytes| serde_json::from_str(&bytes).map_err(Into::into));
    if status == DecisionStatus::Pending {
        result.map_err(pending_consumer_error)
    } else {
        result
    }
}

fn private_path(path: &Path, directory: bool) -> reducer::Result<()> {
    let invalid = || reducer::Error::Invalid("private AFL publication credentials");
    let access_error = |error| failure(io_failure(error));
    if !path.is_absolute() || host::canonicalize(path).map_err(access_error)? != path {
        return Err(invalid());
    }
    #[cfg(not(test))]
    {
        let parent = path.parent().ok_or_else(invalid)?;
        // Signing keys and gh configuration may share one private directory.
        if let Ok(metadata) = fs::symlink_metadata(parent)
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0
        {
            host::check_root_directories(parent).map_err(failure)?;
        } else {
            host::check_root_directories(path).map_err(failure)?;
        }
    }
    let metadata = if directory {
        fs::symlink_metadata(path).map_err(access_error)?
    } else {
        open_regular(path)
            .map_err(failure)?
            .metadata()
            .map_err(access_error)?
    };
    if (directory && !metadata.is_dir())
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(invalid());
    }
    Ok(())
}

fn field<'a>(call: &Call<'a>, key: &str) -> reducer::Result<&'a str> {
    call.arguments[key]
        .as_str()
        .ok_or(reducer::Error::Invalid("GitHub publication argument"))
}

fn number(call: &Call<'_>, key: &str) -> reducer::Result<i64> {
    call.arguments[key]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or(reducer::Error::Invalid("GitHub publication number"))
}

fn merge_repository(path: &Path) -> reducer::Result<&Path> {
    if !path.is_absolute()
        || host::canonicalize(path).map_err(|error| failure(io_failure(error)))? != path
    {
        return Err(reducer::Error::Invalid("publication Git object repository"));
    }
    Ok(path)
}

fn publication_error(error: Error) -> reducer::Error {
    match error {
        Error::Approval(error) => reducer::Error::Approval(error),
        Error::Store(error) => reducer::Error::Store(error),
        Error::Host(error) => *error,
        error @ Error::Git => reducer::Error::HostUnavailable(error.to_string()),
        Error::Deadline => reducer::Error::Deadline,
        Error::AmbiguousEffect => reducer::Error::UnknownOutcome("GitHub publication".into()),
        error => reducer::Error::Reference(error.to_string()),
    }
}

fn recheck_pending_consumer<T>(
    result: reducer::Result<T>,
    preserve_on_error: bool,
    recheck: impl FnOnce() -> reducer::Result<bool>,
) -> reducer::Result<T> {
    let Err(error) = result else {
        return result;
    };
    Err(if preserve_on_error || recheck()? {
        pending_consumer_error(error)
    } else {
        error
    })
}

/// Keep the run resumable when live publication state cannot satisfy a pending decision.
fn pending_consumer_error(error: reducer::Error) -> reducer::Error {
    match error {
        reducer::Error::Invalid(_) => approval::Error::Binding.into(),
        reducer::Error::Reference(message) if message == Error::Report.to_string() => {
            approval::Error::Binding.into()
        }
        reducer::Error::Reference(message) => reducer::Error::HostUnavailable(message),
        reducer::Error::Connector(error) => reducer::Error::HostUnavailable(error.to_string()),
        error => error,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{DirBuilderExt, symlink};

    use super::*;

    #[test]
    fn a_decision_recorded_during_the_setup_keeps_the_run_resumable() {
        for (before, now, resumable) in [
            (false, false, false),
            (false, true, true),
            (true, true, true),
        ] {
            let failed = Err::<(), _>(reducer::Error::Invalid("GitHub PR body"));
            let error = recheck_pending_consumer(failed, before, || Ok(now)).unwrap_err();
            assert_eq!(error.stops_teardown(), resumable, "{error:?}");
        }
        recheck_pending_consumer(Ok(()), false, || panic!("nothing failed")).unwrap();
    }

    #[test]
    fn pending_consumer_errors_preserve_resumability() {
        for error in [
            reducer::Error::Invalid("GitHub PR body"),
            reducer::Error::Invalid("publication snapshot binding"),
            reducer::Error::Invalid("GitHub publication account"),
            publication_error(Error::Report),
        ] {
            let error = pending_consumer_error(error);
            assert!(matches!(
                error,
                reducer::Error::Approval(approval::Error::Binding)
            ));
            assert!(error.stops_teardown());
        }

        let message = "pin digest does not match";
        let error = pending_consumer_error(reducer::Error::Reference(message.into()));
        assert!(matches!(
            &error,
            reducer::Error::HostUnavailable(detail) if detail == message
        ));
        assert!(error.stops_teardown());

        let connector_error = af_connector::Error::InvalidResult;
        let message = connector_error.to_string();
        let error = pending_consumer_error(reducer::Error::Connector(connector_error));
        assert!(matches!(
            &error,
            reducer::Error::HostUnavailable(detail) if detail == &message
        ));
        assert!(error.stops_teardown());

        assert!(matches!(
            pending_consumer_error(approval::Error::Expired.into()),
            reducer::Error::Approval(approval::Error::Expired)
        ));
        assert!(matches!(
            pending_consumer_error(reducer::Error::Deadline),
            reducer::Error::Deadline
        ));
    }

    #[test]
    fn git_process_failure_is_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let subject = Subject {
            repository: "org/app".into(),
            base_branch: "main".into(),
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
        };
        let Err(error) = inspect_diff(&dir.path().join("missing"), &subject) else {
            panic!("Git inspection succeeded with an absent repository");
        };
        assert!(matches!(error, Error::Git));
        assert!(matches!(
            publication_error(error),
            reducer::Error::HostUnavailable(_)
        ));
    }

    #[test]
    fn merge_repository_distinguishes_a_missing_path_from_a_symlink_loop() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        assert!(matches!(
            merge_repository(&repo),
            Err(reducer::Error::HostUnavailable(_))
        ));
        let dangling = root.join("dangling");
        symlink(&repo, &dangling).unwrap();
        assert!(matches!(
            merge_repository(&dangling),
            Err(reducer::Error::Reference(_))
        ));

        symlink(&repo, &repo).unwrap();
        assert!(matches!(
            merge_repository(&repo),
            Err(reducer::Error::Reference(_))
        ));
    }

    #[test]
    fn unavailable_credentials_can_be_retried_but_a_noncanonical_path_is_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("credentials");
        assert!(matches!(
            private_path(&path, true),
            Err(reducer::Error::HostUnavailable(_))
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        private_path(&path, true).unwrap();

        let alias = root.join("alias");
        symlink(&path, &alias).unwrap();
        assert!(matches!(
            private_path(&alias, true),
            Err(reducer::Error::Invalid(_))
        ));

        let dangling = root.join("dangling");
        symlink(root.join("missing"), &dangling).unwrap();
        assert!(matches!(
            private_path(&dangling, true),
            Err(reducer::Error::Reference(_))
        ));

        let loop_path = root.join("loop");
        symlink(&loop_path, &loop_path).unwrap();
        assert!(matches!(
            private_path(&loop_path, true),
            Err(reducer::Error::Reference(_))
        ));
    }

    #[test]
    fn unreadable_objects_and_programs_can_be_retried_but_refused_ones_cannot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = State(root.clone());
        let id = digest(b"pin");
        let get = || state.get("pin", &id).map_err(failure);
        assert!(matches!(get(), Err(reducer::Error::HostUnavailable(_))));
        fs::write(state.object("pin", &id).unwrap(), "changed").unwrap();
        assert!(matches!(get(), Err(reducer::Error::Reference(_))));
        assert!(matches!(
            state.put("pin", &id, b"pin").map_err(failure),
            Err(reducer::Error::Reference(message)) if message == "pin digest does not match"
        ));
        fs::write(state.object("pin", &id).unwrap(), "pin").unwrap();
        assert_eq!(get().unwrap(), "pin");

        let program = root.join("gh");
        let verify = |path: &Path| verify_program(path).map_err(failure);
        assert!(matches!(
            verify(&program),
            Err(reducer::Error::HostUnavailable(_))
        ));
        fs::write(&program, "").unwrap();
        assert!(matches!(
            verify(&program),
            Err(reducer::Error::Reference(_))
        ));

        let link = root.join("link");
        symlink(&program, &link).unwrap();
        assert!(matches!(
            read_text(&link).map_err(failure),
            Err(reducer::Error::Reference(_))
        ));
        assert!(matches!(
            read_text(&root.join("missing")).map_err(failure),
            Err(reducer::Error::HostUnavailable(_))
        ));
    }
}
