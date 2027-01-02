//! Host-side authority and recovery for the bundled AFL Git publication operations.

mod git;
mod github;
mod replay;
mod report;

pub(crate) use git::oid;
pub use git::{GitEvidence, LOCAL_TREE_MEDIA_TYPE, Subject, inspect_diff, publication_oid};
pub use github::{GitHub, GitHubIo};
pub use replay::PublicationLookup;
pub(crate) use replay::{
    completed_replay, dispatch_frame, lookup_dispatch, merge_claim_frame, valid_merge_claim,
    validate_dispatch_checkpoint,
};
pub use report::{Pin, Publisher, RunReport, UnsignedReport, Verification, VerifiedReport};

use crate::{
    approval::{
        self, Admission, Bindable, Consumer, DecisionSpec, GitSubject, PreparedDecision,
        SignedDecision,
        encoding::{canonical, hash},
    },
    storage::{
        DecisionKey, DecisionStatus, EffectKey, EffectRequest, EffectState, FrameKey, Reservation,
        Store,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{Duration, Instant},
};

pub const OPEN: &str = "@af/git@1.open_pr@1";
pub const MERGE: &str = "@af/git@1.merge@1";

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Approval(#[from] approval::Error),
    #[error(transparent)]
    Store(#[from] crate::storage::Error),
    #[error(transparent)]
    Host(Box<crate::reducer::Error>),
    #[error("invalid publication {0}")]
    Invalid(&'static str),
    #[error("cannot read complete local Git evidence")]
    Git,
    #[error("publication deadline, cancellation or clock check failed")]
    Deadline,
    #[error("BaseMoved")]
    BaseMoved,
    #[error("HeadMoved")]
    HeadMoved,
    #[error("RequiredChecksUnmet")]
    RequiredChecksUnmet,
    #[error("UnsupportedAtomicBaseCas")]
    UnsupportedAtomicBaseCas,
    #[error("AmbiguousEffect")]
    AmbiguousEffect,
    #[error("pull request does not match the approved reference")]
    WrongPullRequest,
    #[error("missing or invalid signed run report")]
    Report,
}

fn recorded_shape() -> Error {
    Error::Host(Box::new(crate::reducer::Error::Invalid(
        crate::reducer::RECORDED_SHAPE,
    )))
}

/// Fresh host evidence after preflight. The bound governs authorization and
/// the observed time is used for portable timestamps.
pub struct LiveAdmission<'a> {
    pub trust: &'a approval::VerifiedTrust,
    pub revoked: BTreeSet<String>,
    pub now_ms: i64,
    pub observed_utc_ms: i64,
}

impl LiveAdmission<'_> {
    pub fn admission(&self) -> Admission<'_> {
        Admission {
            trust: self.trust,
            revoked: &self.revoked,
            now_ms: self.now_ms,
        }
    }
}

pub(super) fn digest(bytes: &[u8]) -> String {
    hash(bytes)
}

/// Individual check receipts and accepted review/evaluation evidence are
/// supplied by the host at its completed gate checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateEvidence {
    pub schema: String,
    pub commit_sha: String,
    pub diff_digest: String,
    pub checks: BTreeMap<String, Check>,
    pub review_digest: String,
    pub evaluation_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub passed: bool,
    pub receipt_digest: String,
}

impl GateEvidence {
    /// Address the publication evidence produced at a selected AFL verification frame.
    pub fn review_frame(frame: &FrameKey) -> Result<FrameKey> {
        Ok(FrameKey::new(format!(
            "fk1:review-publication/{}",
            digest(frame.as_str().as_bytes())
        ))?)
    }

    pub fn record(&self, store: &mut Store, run_id: &str, frame: &FrameKey) -> Result<()> {
        Ok(store.record_checkpoint(run_id, frame, &canonical(self)?)?)
    }

    pub(crate) fn validate_checkpoint(bytes: &[u8]) -> Result<Self> {
        let gate: Self = serde_json::from_slice(bytes).map_err(|_| recorded_shape())?;
        gate.verify_contents(|| {
            if canonical(&gate)? != bytes
                || !oid(&gate.commit_sha)
                || !af_contracts::is_digest(&gate.diff_digest)
            {
                return Err(Error::Invalid("gate checkpoint"));
            }
            Ok(())
        })?;
        Ok(gate)
    }

    fn verify(&self, subject: &Subject, git: &GitEvidence) -> Result<()> {
        self.verify_contents(|| {
            if self.commit_sha != subject.head_sha || self.diff_digest != git.diff_digest {
                return Err(Error::Invalid("gate evidence"));
            }
            Ok(())
        })
    }

    fn verify_contents(&self, check: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.schema != "afl/publication-gate@1" {
            return Err(recorded_shape());
        }
        check()?;
        if !af_contracts::is_digest(&self.review_digest)
            || !af_contracts::is_digest(&self.evaluation_digest)
        {
            return Err(Error::Invalid("gate evidence"));
        }
        if self.checks.is_empty()
            || self.checks.iter().any(|(name, check)| {
                name.is_empty() || !check.passed || !af_contracts::is_digest(&check.receipt_digest)
            })
        {
            return Err(Error::RequiredChecksUnmet);
        }
        Ok(())
    }

    pub fn evidence_digest(&self) -> Result<String> {
        Ok(digest(&canonical(self)?))
    }

    pub fn body(&self, issue: i64) -> Result<String> {
        Ok(format!(
            "Implements issue #{issue}.\n\nCommit: `{}`\n\nDiff: `{}`\n\nChecks: `{}`\n\nEvidence: `{}`\n",
            self.commit_sha,
            self.diff_digest,
            digest(&canonical(&self.checks)?),
            self.evidence_digest()?,
        ))
    }
}

/// Observations come from the host's operation- and repository-scoped adapter.
/// An adapter that cannot perform a branch-protected CAS must refuse it.
pub trait Remote {
    fn base(&mut self, subject: &Subject) -> Result<String>;
    fn issue_actors(&mut self, repository: &str, issue: i64) -> Result<BTreeSet<String>>;
    fn pull_request(&mut self, repository: &str, number: i64) -> Result<PullRequest>;
    fn find_open(&mut self, target: &OpenMutation) -> Result<Option<PullRequest>>;
    /// Invoke the authority check before each remote write after transport preflight.
    fn open(
        &mut self,
        target: &OpenMutation,
        authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<()>;

    /// Query capability and required checks from the service, under this
    /// operation's admission. The service must enforce them again at update.
    fn check_merge(&mut self, _pr: &PullRequest) -> Result<()> {
        Err(Error::UnsupportedAtomicBaseCas)
    }

    /// Stable identity of the dedicated host actor, when the service
    /// attributes recovery evidence to that actor.
    fn merge_identity(&mut self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Atomically compare base and PR head, enforce branch requirements and
    /// advance the base to the approved head. REST merge alone cannot do this.
    fn merge_cas(
        &mut self,
        _mutation: &MergeMutation,
        _authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        Err(Error::UnsupportedAtomicBaseCas)
    }

    /// Return a positive operation-specific receipt. Observing the head at
    /// the base ref alone is insufficient to attribute the update.
    fn find_merge(&mut self, _mutation: &MergeMutation) -> Result<Option<MergeMutation>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequest {
    pub number: i64,
    pub subject: Subject,
    pub author_login: String,
    pub contributor_logins: BTreeSet<String>,
    pub head_ref: String,
    pub body: String,
    pub open: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenMutation {
    pub publisher_login: String,
    pub subject: Subject,
    pub head_ref: String,
    pub body: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeMutation {
    pub pr: PullRequest,
    pub idempotency_key: String,
}

pub enum Target<'a> {
    Open {
        issue: i64,
        gate_frame: &'a FrameKey,
        /// Exact source reference whose descriptor the host verified by reconstructing `repo`.
        local_tree_ref: Option<&'a str>,
    },
    Merge {
        number: i64,
        report: &'a report::VerifiedReport,
    },
}

/// Inputs supplied by the host for the exact consumer selected by the verified IR.
pub struct Publication<'a> {
    pub repo: &'a Path,
    pub subject: &'a Subject,
    pub frame: &'a FrameKey,
    pub target: Target<'a>,
}

struct Current {
    consumer: Consumer,
    git: GitEvidence,
    sponsors: BTreeSet<String>,
    issue_logins: BTreeSet<String>,
    body: String,
    gate: Option<GateEvidence>,
    pr: Option<PullRequest>,
}

struct Binding<'a> {
    run: &'a approval::RunContext,
    subject: &'a Subject,
    git: &'a GitEvidence,
    frame: &'a FrameKey,
    admission: &'a Admission<'a>,
}

impl Binding<'_> {
    fn open(
        &self,
        gate: &GateEvidence,
        issue: i64,
        sponsors: &BTreeSet<String>,
        artifacts: git::GitArtifacts,
    ) -> Result<Consumer> {
        let git = self.git;
        self.consumer(
            OPEN,
            sponsors,
            BTreeMap::from([
                ("issue_number".into(), Bindable::Int(issue)),
                ("summary".into(), Bindable::Text(gate.body(issue)?)),
                (
                    "evidence_digest".into(),
                    Bindable::Digest(gate.evidence_digest()?),
                ),
                ("tree_ref".into(), Bindable::ArtifactRef(artifacts.tree)),
                ("diff_ref".into(), Bindable::ArtifactRef(artifacts.patch)),
                (
                    "changed_paths".into(),
                    Bindable::List(
                        git.changed_paths
                            .iter()
                            .cloned()
                            .map(Bindable::Text)
                            .collect(),
                    ),
                ),
            ]),
        )
    }

    fn consumer(
        &self,
        op: &str,
        sponsors: &BTreeSet<String>,
        mut args: BTreeMap<String, Bindable>,
    ) -> Result<Consumer> {
        let subject = self.subject;
        let git = self.git;
        let protected =
            self.admission
                .trust
                .protected_paths(&self.run.workflow, op, &git.changed_paths)?;
        args.extend([
            ("repo".into(), Bindable::Text(subject.repository.clone())),
            (
                "base_branch".into(),
                Bindable::Text(subject.base_branch.clone()),
            ),
            ("base_sha".into(), Bindable::Text(subject.base_sha.clone())),
            ("head_sha".into(), Bindable::Text(subject.head_sha.clone())),
            (
                "diff_digest".into(),
                Bindable::Digest(git.diff_digest.clone()),
            ),
            (
                "protected_paths".into(),
                Bindable::List(protected.into_iter().map(Bindable::Text).collect()),
            ),
            (
                "sponsors".into(),
                Bindable::List(sponsors.iter().cloned().map(Bindable::Principal).collect()),
            ),
        ]);
        Ok(Consumer {
            frame: self.frame.clone(),
            op_id: op.into(),
            args,
            git: Some(GitSubject {
                repository: subject.repository.clone(),
                base: subject.base_sha.clone(),
                head: subject.head_sha.clone(),
                cumulative_diff_digest: git.diff_digest.clone(),
                changed_paths: git.changed_paths.clone(),
            }),
            memory_snapshots: Vec::new(),
        })
    }
}

impl Publication<'_> {
    fn current(
        &self,
        store: &Store,
        run: &approval::RunContext,
        admission: &Admission<'_>,
        remote: &mut impl Remote,
    ) -> Result<Current> {
        let subject = self.subject;
        if run.repository != subject.repository {
            return Err(Error::Invalid("Pin repository"));
        }
        let (git, patch) = inspect_diff(self.repo, subject)?;
        let binding = Binding {
            run,
            subject,
            git: &git,
            frame: self.frame,
            admission,
        };
        match self.target {
            Target::Open {
                issue,
                gate_frame,
                local_tree_ref,
            } => {
                if issue <= 0 {
                    return Err(Error::Invalid("issue number"));
                }
                let bytes = store
                    .checkpoint(&run.run_id, gate_frame)?
                    .ok_or(Error::Invalid("missing gate checkpoint"))?;
                let gate: GateEvidence =
                    serde_json::from_slice(&bytes).map_err(|_| recorded_shape())?;
                gate.verify(subject, &git)?;
                if bytes != canonical(&gate)? {
                    return Err(Error::Invalid("gate checkpoint encoding"));
                }
                let issue_logins = remote.issue_actors(&subject.repository, issue)?;
                if issue_logins.is_empty() {
                    return Err(Error::Invalid("missing issue actor"));
                }
                let sponsors = resolve(admission, issue_logins.clone())?;
                let consumer = binding.open(
                    &gate,
                    issue,
                    &sponsors,
                    git::GitArtifacts::read(self.repo, &git, &patch, local_tree_ref)?,
                )?;
                Ok(Current {
                    consumer,
                    git,
                    sponsors,
                    issue_logins,
                    body: gate.body(issue)?,
                    gate: Some(gate),
                    pr: None,
                })
            }
            Target::Merge { number, report } => {
                if number <= 0 {
                    return Err(Error::WrongPullRequest);
                }
                let pr = remote.pull_request(&subject.repository, number)?;
                if pr.number != number
                    || pr.subject.repository != subject.repository
                    || pr.subject.base_branch != subject.base_branch
                    || !pr.open
                {
                    return Err(Error::WrongPullRequest);
                }
                if pr.subject.head_sha != subject.head_sha {
                    return Err(Error::HeadMoved);
                }
                if pr.subject.base_sha != subject.base_sha {
                    return Err(Error::BaseMoved);
                }
                report.check_pr(&pr, &git)?;
                report.check_sponsor_link(store, &pr)?;
                let mut actors = pr.contributor_logins.clone();
                actors.insert(pr.author_login.clone());
                let mut sponsors = resolve(admission, actors)?;
                sponsors.extend(report.sponsors().iter().cloned());
                let consumer = binding.consumer(
                    MERGE,
                    &sponsors,
                    BTreeMap::from([
                        ("pr_number".into(), Bindable::Int(number)),
                        (
                            "pr_body_digest".into(),
                            Bindable::Digest(digest(pr.body.as_bytes())),
                        ),
                    ]),
                )?;
                Ok(Current {
                    consumer,
                    git,
                    sponsors,
                    issue_logins: BTreeSet::new(),
                    body: pr.body.clone(),
                    gate: None,
                    pr: Some(pr),
                })
            }
        }
    }

    pub fn prepare(
        &self,
        store: &mut Store,
        spec: DecisionSpec,
        admission: &Admission<'_>,
        remote: &mut impl Remote,
    ) -> Result<PreparedDecision> {
        let recorded = decision_recorded(store, &spec)?;
        let binding = self.bind_decision(store, spec.clone(), admission, remote, &|| Ok(()));
        let (spec, pr) = recheck_binding(binding, recorded, || decision_recorded(store, &spec))?;
        let recorded = recorded || decision_recorded(store, &spec)?;
        let check_expiry = |store: &Store, prepared: &PreparedDecision| -> Result<bool> {
            // Another process may have settled the decision that was recorded above.
            if let Some((_, status)) = store.decision(&prepared.key()?)? {
                prepared.check_pending_expiry(&status, admission.now_ms)?;
                return Ok(status == DecisionStatus::Denied);
            }
            Ok(false)
        };
        let denied = if recorded {
            let prepared = approval::validate(store, &spec, admission)?;
            check_expiry(store, &prepared)?
        } else {
            false
        };
        if let Some(pr) = pr.filter(|_| !denied) {
            recheck_binding(remote.check_merge(&pr), recorded, || {
                decision_recorded(store, &spec)
            })?;
        }
        let prepared = approval::prepare(store, &spec, admission)?;
        check_expiry(store, &prepared)?;
        Ok(prepared)
    }

    /// Prepare a lifecycle decision, preserving its original expiry on resume.
    pub fn prepare_relative(
        &self,
        store: &mut Store,
        spec: DecisionSpec,
        remote: &mut impl Remote,
        ttl_ms: i64,
        record: bool,
        timing: &PublicationTiming<'_>,
    ) -> Result<PreparedDecision> {
        let initial = timing.sample()?;
        let recorded = decision_recorded(store, &spec)?;
        let binding =
            self.bind_decision(store, spec.clone(), &initial.admission(), remote, &|| {
                timing.sample().map(drop)
            });
        let (spec, pr) = recheck_binding(binding, recorded, || decision_recorded(store, &spec))?;
        let recorded = recorded || decision_recorded(store, &spec)?;
        if let Some(pr) = &pr {
            let denied = if recorded {
                // Read the recorded binding and expiry before checking merge readiness.
                let sample = timing.sample()?;
                if let Target::Merge { report, .. } = self.target {
                    report.check_opening_authority(&sample)?;
                }
                let prepared = approval::prepare_relative(
                    store,
                    spec.clone(),
                    &sample.admission(),
                    sample.observed_utc_ms,
                    ttl_ms,
                    false,
                )?;
                matches!(
                    store.decision(&prepared.key()?)?,
                    Some((_, DecisionStatus::Denied))
                )
            } else {
                false
            };
            if !denied {
                recheck_binding(remote.check_merge(pr), recorded, || {
                    decision_recorded(store, &spec)
                })?;
            }
            timing.sample()?;
        }
        let sample = timing.sample()?;
        if let Target::Merge { report, .. } = self.target {
            report.check_opening_authority(&sample)?;
        }
        Ok(approval::prepare_relative(
            store,
            spec,
            &sample.admission(),
            sample.observed_utc_ms,
            ttl_ms,
            record,
        )?)
    }

    fn bind_decision(
        &self,
        store: &Store,
        mut spec: DecisionSpec,
        admission: &Admission<'_>,
        remote: &mut impl Remote,
        check_clock: &dyn Fn() -> Result<()>,
    ) -> Result<(DecisionSpec, Option<PullRequest>)> {
        let run = approval::requester::read_root_run(store, &spec.run_id, admission.trust)?;
        let current = self.current(store, &run, admission, remote)?;
        check_clock()?;
        self.check_base(remote)?;
        check_clock()?;
        let choice = if current.pr.is_some() {
            "merge"
        } else {
            "open_pr"
        };
        if spec.authorized_choices != BTreeSet::from([choice.to_owned()]) {
            return Err(Error::Invalid("authorizing choice"));
        }
        let policy = admission.trust.workflow(&run.workflow, &run.repository)?;
        spec.exclude_principals.extend(
            current
                .sponsors
                .into_iter()
                .filter(|p| policy.sole_operator.as_ref() != Some(p)),
        );
        spec.consumer = current.consumer;
        Ok((spec, current.pr))
    }

    fn check_base(&self, remote: &mut impl Remote) -> Result<()> {
        if remote.base(self.subject)? != self.subject.base_sha {
            return Err(Error::BaseMoved);
        }
        Ok(())
    }

    /// Check the current consumer without reserving or dispatching a publication.
    pub fn check_pending_consumer(
        &self,
        store: &Store,
        prepared: &PreparedDecision,
        live: &LiveAdmission<'_>,
        remote: &mut impl Remote,
    ) -> Result<()> {
        let admission = live.admission();
        let run =
            approval::requester::read_root_run(store, &prepared.key()?.run_id, admission.trust)?;
        approval::check_run(&run, admission.trust, admission.revoked, admission.now_ms)?;
        let current = self
            .current(store, &run, &admission, remote)
            .map_err(binding_error)?;
        self.check_base(remote).map_err(binding_error)?;
        check_consumer(prepared, &current, &run, &admission)?;
        if let Target::Merge { report, .. } = self.target {
            report.check_opening_authority(live)?;
        }
        Ok(())
    }
}

fn decision_recorded(store: &Store, spec: &DecisionSpec) -> Result<bool> {
    let recorded = store
        .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)?
        .is_some();
    if !recorded && store.checkpoint(&spec.run_id, &spec.frame)?.is_some() {
        return Err(Error::Approval(approval::Error::Store(
            crate::storage::Error::Conflict("decision checkpoint"),
        )));
    }
    Ok(recorded)
}

fn recheck_binding<T>(
    result: Result<T>,
    recorded: bool,
    recheck: impl FnOnce() -> Result<bool>,
) -> Result<T> {
    let Err(error) = result else {
        return result;
    };
    let recorded_now = recheck()?;
    Err(if recorded || recorded_now {
        binding_error(error)
    } else {
        error
    })
}

fn binding_error(error: Error) -> Error {
    match error {
        Error::BaseMoved
        | Error::HeadMoved
        | Error::WrongPullRequest
        | Error::Invalid("gate evidence") => approval::Error::Binding.into(),
        Error::RequiredChecksUnmet => Error::Host(Box::new(
            crate::reducer::Error::HostUnavailable(error.to_string()),
        )),
        error => error,
    }
}

fn check_consumer(
    prepared: &PreparedDecision,
    current: &Current,
    run: &approval::RunContext,
    admission: &Admission<'_>,
) -> Result<()> {
    prepared.check_consumer(&current.consumer, run, admission.trust)?;
    Ok(prepared.check_github_exclusions(run, &current.sponsors, admission.trust)?)
}

fn resolve(admission: &Admission<'_>, logins: BTreeSet<String>) -> Result<BTreeSet<String>> {
    logins
        .iter()
        .map(|login| Ok(admission.trust.resolve_github(login)?.to_owned()))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Receipt {
    Open { number: i64 },
    Merge { commit_sha: String },
}

impl Receipt {
    pub fn call_result(&self, repository: &str) -> Value {
        match self {
            Self::Open { number } => json!({
                "pr_url": format!("https://github.com/{repository}/pull/{number}")
            }),
            Self::Merge { commit_sha } => json!({"commit_sha": commit_sha}),
        }
    }
}

pub struct Approval<'a> {
    pub key: &'a DecisionKey,
    pub choice: &'a str,
    pub signed: &'a SignedDecision,
}

/// A publication whose approval has no answer yet, with everything its read-only check needs.
pub struct PendingConsumer<'a> {
    pub store: &'a Store,
    pub call: crate::reducer::execution::PublicationCall<'a>,
    pub prepared: &'a PreparedDecision,
    pub admission: LiveAdmission<'a>,
}

impl PendingConsumer<'_> {
    pub fn check(&self, publication: &Publication<'_>, remote: &mut impl Remote) -> Result<()> {
        publication.check_pending_consumer(self.store, self.prepared, &self.admission, remote)
    }
}

pub(crate) fn effect_key(pin: &str, run_id: &str, frame: &FrameKey) -> (EffectKey, String) {
    let effect_id = digest(frame.as_str().as_bytes());
    let idem = digest(format!("afl/git-effect@1\0{pin}\0{run_id}\0{effect_id}").as_bytes());
    (
        EffectKey {
            authority_instance_id: run_id.into(),
            effect_id,
        },
        idem,
    )
}

pub(crate) fn owns_effect(pin: &str, effect: &EffectRequest) -> bool {
    if !matches!(effect.consumer.op_id.as_str(), OPEN | MERGE) {
        return false;
    }
    let (key, idem) = effect_key(pin, &effect.run_id, &effect.frame);
    key == effect.key && idem == effect.idempotency_key
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Mutation {
    Open { target: OpenMutation },
    Merge { target: MergeMutation },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispatch {
    schema: String,
    decision_digest: String,
    mutation: Mutation,
}

// Bound the age of the dispatch observation through signing, reservation and
// transport preflight. Compare clock advances, independently of the calibrated
// offset between observed UTC and the policy bound.
// Opening a PR pushes Git objects over HTTPS before sending the PR-creation API
// mutation, which routinely exceeds 5 s on real remotes, so `Target::Open` uses
// a wider bound while `authorize_send` still re-verifies live trust, revocation
// and decision expiry immediately before the API mutation.
const MAX_DISPATCH_AGE: Duration = Duration::from_secs(5);
const MAX_OPEN_DISPATCH_AGE: Duration = Duration::from_secs(90);

pub struct PublicationTiming<'a> {
    read: &'a dyn Fn() -> Result<LiveAdmission<'a>>,
    deadline: Option<Instant>,
    last: Cell<Option<(i64, i64)>>,
}

impl<'a> PublicationTiming<'a> {
    pub fn new(read: &'a dyn Fn() -> Result<LiveAdmission<'a>>, deadline: Option<Instant>) -> Self {
        Self {
            read,
            deadline,
            last: Cell::new(None),
        }
    }

    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    pub(crate) fn last_now_ms(&self) -> Option<i64> {
        self.last.get().map(|(_, now_ms)| now_ms)
    }

    pub(crate) fn child<'b>(
        &self,
        read: &'b dyn Fn() -> Result<LiveAdmission<'b>>,
    ) -> PublicationTiming<'b> {
        PublicationTiming {
            read,
            deadline: self.deadline,
            last: Cell::new(self.last.get()),
        }
    }

    pub(crate) fn sync_from(&self, other: &PublicationTiming<'_>) {
        self.last.set(other.last.get());
    }

    pub fn sample(&self) -> Result<LiveAdmission<'a>> {
        let sample = (self.read)()?;
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
            || !(0..=sample.now_ms).contains(&sample.observed_utc_ms)
            || self.last.get().is_some_and(|(observed, bound)| {
                sample.observed_utc_ms < observed || sample.now_ms < bound
            })
        {
            return Err(Error::Deadline);
        }
        self.last.set(Some((sample.observed_utc_ms, sample.now_ms)));
        Ok(sample)
    }
}

impl Publication<'_> {
    /// Executes or reconciles one selected consumer. After reservation,
    /// recovery uses the original request and performs only remote reads.
    pub fn publish(
        &self,
        store: &mut Store,
        approval: Approval<'_>,
        admission: &Admission<'_>,
        publisher: Option<&Publisher<'_>>,
        remote: &mut impl Remote,
        timing: &PublicationTiming<'_>,
    ) -> Result<Receipt> {
        let run = approval::requester::read_root_run(store, &approval.key.run_id, admission.trust)?;
        let (prepared, status) = approval::inspect(store, approval.key)?;
        let (key, idem) = effect_key(&run.pin_digest, &run.run_id, self.frame);
        let checkpoint = dispatch_frame(&key)?;
        let choice = match self.target {
            Target::Open { .. } => "open_pr",
            Target::Merge { .. } => "merge",
        };
        if approval.choice != choice || run.repository != self.subject.repository {
            return Err(Error::Invalid("publication approval choice or repository"));
        }
        let decision_digest = digest(&canonical(approval.signed)?);
        let load_dispatch = |store: &Store| -> Result<Option<Dispatch>> {
            let Some(bytes) = store.checkpoint(&run.run_id, &checkpoint)? else {
                return Ok(None);
            };
            let dispatch: Dispatch =
                serde_json::from_slice(&bytes).map_err(|_| recorded_shape())?;
            if dispatch.schema != "afl/git-dispatch@1" {
                return Err(recorded_shape());
            }
            if dispatch.decision_digest != decision_digest
                || canonical(&dispatch)? != bytes
                || !self.matches_dispatch(&dispatch.mutation, &idem)?
            {
                return Err(Error::Invalid("dispatch checkpoint"));
            }
            Ok(Some(dispatch))
        };
        if let Some((request, state)) = store.effect(&key)? {
            if !matches!(status, DecisionStatus::Consumed { effect, .. } if effect == key)
                || !matches_recorded_vote(store, &approval)?
            {
                return Err(Error::Invalid("publication receipt"));
            }
            let dispatch = load_dispatch(store)?.ok_or_else(recorded_shape)?;
            if let Mutation::Open { target } = &dispatch.mutation {
                RunReport::from_body(&target.body)?
                    .check_publisher(publisher.ok_or(Error::Report)?, admission.trust)?;
            }
            if let EffectState::Completed(bytes) = state {
                return serde_json::from_slice(&bytes).map_err(|_| recorded_shape());
            }
            if let Target::Merge { report, .. } = self.target {
                report.check_merge_claim(store, &idem, remote.merge_identity()?.as_deref())?;
            }
            return settle(store, &request, dispatch.mutation.lookup(remote)?);
        }

        timing.sample()?;
        let current = self
            .current(store, &run, admission, remote)
            .map_err(binding_error)?;
        timing.sample()?;
        self.check_base(remote).map_err(binding_error)?;
        let preflight = timing.sample()?;

        let check_pending_expiry = |store: &Store, sample: &LiveAdmission<'_>| -> Result<()> {
            let (_, status) = store
                .decision(approval.key)?
                .ok_or(approval::Error::Binding)?;
            approval::check_run(&run, sample.trust, &sample.revoked, sample.now_ms)?;
            Ok(prepared.check_live_expiry(&status, sample)?)
        };
        let merge_actor = if let Some(pr) = &current.pr {
            check_consumer(&prepared, &current, &run, &preflight.admission())?;
            if let Target::Merge { report, .. } = self.target {
                report.check_opening_authority(&preflight)?;
            }
            check_pending_expiry(store, &preflight)?;
            remote.check_merge(pr).map_err(binding_error)?;
            timing.sample()?;
            remote.merge_identity()?
        } else {
            None
        };
        let check = |store: &Store, sample: &LiveAdmission<'_>| -> Result<()> {
            let admission = sample.admission();
            check_consumer(&prepared, &current, &run, &admission)?;
            if let Target::Merge { report, .. } = self.target {
                report.check_opening_authority(sample)?;
            }
            check_pending_expiry(store, sample)?;
            if !prepared.verify(choice, approval.signed, &run, &admission)? {
                return Err(Error::Invalid("publication approval"));
            }
            prepared.check_observed_issuance(sample.observed_utc_ms)?;
            Ok(())
        };
        let observation_started = Instant::now();
        let sampled = timing.sample()?;
        check(store, &sampled)?;
        let mutation = if let Some(pr) = current.pr.clone() {
            Mutation::Merge {
                target: MergeMutation {
                    pr,
                    idempotency_key: idem.clone(),
                },
            }
        } else {
            let target = report::prepare_report(
                report::Draft {
                    run: &run,
                    prepared: &prepared,
                    signed: approval.signed,
                    subject: self.subject,
                    current: &current,
                    idempotency_key: &idem,
                },
                &sampled.admission(),
                publisher.ok_or(Error::Report)?,
                sampled.observed_utc_ms,
            )?;
            Mutation::Open { target }
        };
        let dispatch = Dispatch {
            schema: "afl/git-dispatch@1".into(),
            decision_digest: decision_digest.clone(),
            mutation,
        };
        let bytes = canonical(&dispatch)?;
        let max_dispatch_age = match self.target {
            Target::Open { .. } => MAX_OPEN_DISPATCH_AGE,
            Target::Merge { .. } => MAX_DISPATCH_AGE,
        };
        let authorize_send = |store: &Store| {
            let live = timing.sample()?;
            check(store, &live)?;
            let final_sample = timing.sample()?;
            check_pending_expiry(store, &final_sample)?;
            prepared.remaining_ms(final_sample.now_ms)?;
            approval::check_run(
                &run,
                final_sample.trust,
                &final_sample.revoked,
                final_sample.now_ms,
            )?;
            if live.revoked != final_sample.revoked
                || live.trust.digest() != final_sample.trust.digest()
                || observation_started.elapsed() >= max_dispatch_age
                || Duration::from_millis(final_sample.now_ms.abs_diff(sampled.now_ms))
                    >= max_dispatch_age
                || Duration::from_millis(
                    final_sample
                        .observed_utc_ms
                        .abs_diff(sampled.observed_utc_ms),
                ) >= max_dispatch_age
            {
                return Err(Error::Deadline);
            }
            if let Target::Merge { report, .. } = self.target {
                report.check_opening_run(&final_sample)?;
            }
            Ok(final_sample)
        };
        // Signing can take time. Persist the newly signed bytes and consume the
        // vote together, so a crash before this point leaves no dispatch to reuse.
        let reserving = authorize_send(store)?;
        let outcome = approval::consume_with_checkpoint(
            store,
            approval::Consumption {
                key: approval.key,
                choice,
                receipt: approval.signed,
                current: &current.consumer,
                effect: key.clone(),
                idempotency_key: idem,
            },
            &reserving.admission(),
            (&checkpoint, &bytes),
        )?;
        let approval::Outcome::Approved(reservation) = outcome else {
            return Err(Error::Invalid("publication approval"));
        };
        let request = store.effect(&key)?.ok_or_else(recorded_shape)?.0;
        if let Target::Merge { report, .. } = self.target {
            if reservation == Reservation::Send {
                report.claim_merge(store, &request.idempotency_key, merge_actor.as_deref())?;
            } else {
                report.check_merge_claim(
                    store,
                    &request.idempotency_key,
                    merge_actor.as_deref(),
                )?;
            }
        }
        if reservation == Reservation::Send {
            dispatch
                .mutation
                .send(remote, &|| {
                    if store.run_fence_status(&run.run_id)?
                        != crate::storage::RunFenceStatus::Unfenced
                    {
                        return Err(crate::storage::Error::RunFenced.into());
                    }
                    authorize_send(store).map(drop)
                })
                .or_else(uncertain)?;
        }
        settle(store, &request, dispatch.mutation.lookup(remote)?)
    }

    fn matches_dispatch(&self, mutation: &Mutation, idem: &str) -> Result<bool> {
        match (&self.target, mutation) {
            (Target::Open { issue, .. }, Mutation::Open { target, .. }) => Ok(&target.subject
                == self.subject
                && target.idempotency_key == idem
                && RunReport::from_body(&target.body)?.issue() == *issue),
            (Target::Merge { number, report }, Mutation::Merge { target }) => {
                Ok(&target.pr.subject == self.subject
                    && target.pr.number == *number
                    && target.pr.body == report.body()?
                    && target.idempotency_key == idem)
            }
            _ => Ok(false),
        }
    }
}

impl Mutation {
    fn send(
        &self,
        remote: &mut impl Remote,
        authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Open { target, .. } => remote.open(target, authorize_send),
            Self::Merge { target } => remote.merge_cas(target, authorize_send),
        }
    }

    fn lookup(&self, remote: &mut impl Remote) -> Result<Option<Receipt>> {
        match self {
            Self::Open { target } => Ok(remote.find_open(target)?.and_then(|pr| {
                (pr.number > 0
                    && pr.subject == target.subject
                    && pr.head_ref == target.head_ref
                    && pr.body == target.body
                    && pr.author_login == target.publisher_login)
                    .then_some(Receipt::Open { number: pr.number })
            })),
            Self::Merge { target } => Ok(remote
                .find_merge(target)?
                .filter(|observed| observed == target)
                .map(|_| Receipt::Merge {
                    commit_sha: target.pr.subject.head_sha.clone(),
                })),
        }
    }
}

fn matches_recorded_vote(store: &Store, approval: &Approval<'_>) -> Result<bool> {
    let saved = approval::inspect_receipt(store, approval.key)?.ok_or_else(recorded_shape)?;
    Ok(canonical(&saved)? == canonical(approval.signed)?)
}

fn uncertain(error: Error) -> Result<()> {
    match error {
        Error::AmbiguousEffect => Ok(()),
        other => Err(other),
    }
}

fn settle(store: &mut Store, request: &EffectRequest, result: Option<Receipt>) -> Result<Receipt> {
    if let Some(result) = result {
        store.record_reconciliation(request, &EffectState::Completed(canonical(&result)?))?;
        Ok(result)
    } else {
        store.record_reconciliation(request, &EffectState::Ambiguous)?;
        Err(Error::AmbiguousEffect)
    }
}
