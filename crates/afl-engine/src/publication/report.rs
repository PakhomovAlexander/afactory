use super::*;
use crate::approval::{RunContext, VerifiedTrust, trust::verify_signature};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

const SCHEMA: &str = "afl/run-report@1";
const BEGIN: &str = "<!-- afl-run-report@1 ";
const END: &str = " -->\n";

/// The host attaches the compiler's exact source and IR identities to the Pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub source_digest: String,
    pub ir_digest: String,
    pub env_digest: String,
    pub lock_digest: String,
    pub trust_digest: String,
    pub trust_serial: i64,
}

impl Pin {
    pub fn digest(&self) -> Result<String> {
        if self.trust_serial <= 0
            || [
                &self.source_digest,
                &self.ir_digest,
                &self.env_digest,
                &self.lock_digest,
                &self.trust_digest,
            ]
            .into_iter()
            .any(|value| !af_contracts::is_digest(value))
        {
            return Err(Error::Report);
        }
        Ok(digest(&canonical(self)?))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsignedReport {
    schema: String,
    pin: Pin,
    run: RunContext,
    #[serde(with = "approval::publication_decision")]
    decision: PreparedDecision,
    approval: SignedDecision,
    decision_digest: String,
    subject: Subject,
    git: GitEvidence,
    gate: GateEvidence,
    checks_digest: String,
    evidence_digest: String,
    body: String,
    body_digest: String,
    issue: i64,
    consumer_frame: String,
    effect_id: String,
    idempotency_key: String,
    sponsor_logins: BTreeSet<String>,
    sponsors: BTreeSet<String>,
    publisher_login: String,
    dispatched_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunReport {
    payload: UnsignedReport,
    digest: String,
    signature: String,
}

impl UnsignedReport {
    /// The detached publisher signature covers these exact canonical bytes.
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        if self.schema != SCHEMA {
            return Err(Error::Report);
        }
        Ok(canonical(self)?)
    }

    pub fn attach(self, signature: String) -> Result<RunReport> {
        Ok(RunReport {
            digest: digest(&self.signing_bytes()?),
            payload: self,
            signature,
        })
    }
}

pub struct Verification<'a> {
    pub git: &'a Path,
    pub source: &'a [u8],
    pub ir: &'a [u8],
    pub pin_digest: &'a str,
    pub subject: &'a Subject,
    pub trust: &'a VerifiedTrust,
    pub revoked: &'a BTreeSet<String>,
    /// Operator-controlled key and login for this repository's opening adapter.
    pub publisher_key: &'a str,
    pub publisher_login: &'a str,
    pub now_ms: i64,
}

/// Verified independently of the author's Store. The sink additionally checks
/// the live PR against this report and requires its local sponsor linkage.
pub struct VerifiedReport {
    report: RunReport,
    opening_trust: VerifiedTrust,
}

impl RunReport {
    pub fn pin_digest(&self) -> &str {
        &self.payload.run.pin_digest
    }

    pub(super) fn issue(&self) -> i64 {
        self.payload.issue
    }

    pub(super) fn check_dispatch_replay(
        &self,
        target: &OpenMutation,
        effect: &EffectRequest,
        run: &approval::RunContext,
        decision: &PreparedDecision,
        decision_digest: &str,
        binding: &Value,
    ) -> Result<()> {
        let p = &self.payload;
        if self.signature.is_empty()
            || self.digest != digest(&p.signing_bytes()?)
            || p.pin.digest()? != run.pin_digest
            || p.run != *run
            || p.run.run_id != effect.run_id
            || p.pin.trust_digest != p.run.trust_digest
            || p.pin.trust_serial != p.run.trust_serial
            || binding["workflow"] != p.run.workflow
            || p.run.repository != p.subject.repository
            || p.decision != *decision
            || p.decision_digest != decision_digest
            || digest(&canonical(&p.approval)?) != decision_digest
            || p.consumer_frame != effect.frame.as_str()
            || p.effect_id != effect.key.effect_id
            || p.idempotency_key != effect.idempotency_key
            || p.subject != target.subject
            || p.publisher_login != target.publisher_login
            || target.head_ref != head_ref(&effect.idempotency_key)
            || binding["git"]["cumulative_diff_digest"]["$digest"] != p.git.diff_digest
            || binding["git"]["changed_paths"] != json!(p.git.changed_paths)
            || binding["business_args"]["evidence_digest"]["$digest"] != p.evidence_digest
            || binding["business_args"]["summary"] != p.body
            || p.body_digest != digest(p.body.as_bytes())
            || p.checks_digest != digest(&canonical(&p.gate.checks)?)
            || p.gate.evidence_digest()? != p.evidence_digest
            || binding["business_args"]["issue_number"]["$i64"]
                .as_str()
                .and_then(|number| number.parse().ok())
                != Some(p.issue)
            || p.issue <= 0
            || p.gate.body(p.issue)? != p.body
        {
            return Err(Error::Report);
        }
        p.gate.verify(&p.subject, &p.git)
    }

    fn verify_head_ref(&self, actual: &str) -> Result<()> {
        if actual != head_ref(&self.payload.idempotency_key) {
            return Err(Error::WrongPullRequest);
        }
        Ok(())
    }

    fn check_pr(&self, pr: &PullRequest, git: &GitEvidence) -> Result<()> {
        let p = &self.payload;
        self.verify_head_ref(&pr.head_ref)?;
        if pr.subject != p.subject
            || pr.author_login != p.publisher_login
            || pr.body != self.body()?
            || git != &p.git
        {
            return Err(Error::WrongPullRequest);
        }
        Ok(())
    }

    fn check_sponsor_link(&self, store: &Store, pr: &PullRequest) -> Result<()> {
        let p = &self.payload;
        let key = EffectKey {
            authority_instance_id: p.run.run_id.clone(),
            effect_id: p.effect_id.clone(),
        };
        let (saved, state) = store.effect(&key)?.ok_or(Error::AmbiguousEffect)?;
        if saved.idempotency_key != p.idempotency_key
            || state != EffectState::Completed(canonical(&Receipt::Open { number: pr.number })?)
        {
            return Err(Error::AmbiguousEffect);
        }
        let frame = dispatch_frame(&key)?;
        let bytes = store
            .checkpoint(&p.run.run_id, &frame)?
            .ok_or(Error::AmbiguousEffect)?;
        let dispatch: Dispatch =
            serde_json::from_slice(&bytes).map_err(|_| Error::AmbiguousEffect)?;
        if dispatch.schema != "afl/git-dispatch@1"
            || dispatch.decision_digest != p.decision_digest
            || !matches!(dispatch.mutation, Mutation::Open { target } if target.body == pr.body)
        {
            return Err(Error::AmbiguousEffect);
        }
        Ok(())
    }

    fn merge_claim(&self, effect: &str, actor: Option<&str>) -> Result<(FrameKey, String)> {
        let frame = super::replay::merge_claim_frame(&self.payload.effect_id)?;
        let binding = digest(&canonical(&(effect, actor))?);
        Ok((frame, binding))
    }

    pub(super) fn load_merge_claim(&self, store: &Store) -> Result<Option<Vec<u8>>> {
        let frame = super::replay::merge_claim_frame(&self.payload.effect_id)?;
        Ok(store.checkpoint(&self.payload.run.run_id, &frame)?)
    }

    pub(super) fn check_merge_claim_bytes(
        &self,
        recorded: Option<&[u8]>,
        effect: &str,
        actor: Option<&str>,
    ) -> Result<()> {
        let (_, binding) = self.merge_claim(effect, actor)?;
        if recorded != Some(binding.as_bytes()) {
            return Err(Error::AmbiguousEffect);
        }
        Ok(())
    }

    pub(super) fn check_merge_claim(
        &self,
        store: &Store,
        effect: &str,
        actor: Option<&str>,
    ) -> Result<()> {
        let recorded = self.load_merge_claim(store)?;
        self.check_merge_claim_bytes(recorded.as_deref(), effect, actor)
    }

    pub(super) fn check_merge_dispatch(&self, store: &Store, pr: &PullRequest) -> Result<()> {
        self.check_pr(pr, &self.payload.git)?;
        self.check_sponsor_link(store, pr)
    }

    pub(super) fn check_merge_replay(&self, store: &Store, pr: &PullRequest) -> Result<()> {
        self.check_merge_dispatch(store, pr)?;
        let frame = super::replay::merge_claim_frame(&self.payload.effect_id)?;
        let claim = store.checkpoint(&self.payload.run.run_id, &frame)?;
        if !super::replay::valid_merge_claim(claim.as_deref().unwrap_or_default()) {
            return Err(Error::AmbiguousEffect);
        }
        Ok(())
    }

    pub(super) fn check_publisher(
        &self,
        publisher: &Publisher<'_>,
        trust: &VerifiedTrust,
    ) -> Result<()> {
        let bytes = self.payload.signing_bytes()?;
        if self.digest != digest(&bytes)
            || self.payload.publisher_login != publisher.login
            || &self.payload.pin != publisher.pin
        {
            return Err(Error::Report);
        }
        verify_signature(publisher.public_key, &self.signature, &bytes)?;
        self.payload
            .check_distinct_publisher(publisher.public_key, trust)
    }

    pub fn from_body(body: &str) -> Result<Self> {
        let (plain, marker) = body.rsplit_once(BEGIN).ok_or(Error::Report)?;
        let encoded = marker.strip_suffix(END).ok_or(Error::Report)?;
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| Error::Report)?;
        let report: Self = serde_json::from_slice(&bytes).map_err(|_| Error::Report)?;
        if canonical(&report)? != bytes || report.payload.body != plain {
            return Err(Error::Report);
        }
        Ok(report)
    }

    pub fn verify(&self, verification: &Verification<'_>) -> Result<VerifiedReport> {
        let p = &self.payload;
        let bytes = p.signing_bytes()?;
        if self.digest != digest(&bytes)
            || p.run.pin_digest != verification.pin_digest
            || p.pin.digest()? != p.run.pin_digest
            || p.pin.source_digest != digest(verification.source)
            || p.pin.ir_digest != digest(verification.ir)
            || p.pin.trust_digest != p.run.trust_digest
            || p.pin.trust_serial != p.run.trust_serial
            || &p.subject != verification.subject
            || p.publisher_login != verification.publisher_login
            || p.dispatched_at_ms > verification.now_ms
        {
            return Err(Error::Report);
        }
        verify_signature(verification.publisher_key, &self.signature, &bytes)?;
        p.check_distinct_publisher(verification.publisher_key, verification.trust)?;
        let (actual, patch) = inspect_diff(verification.git, &p.subject)?;
        if actual != p.git {
            return Err(Error::Report);
        }
        let admitted = Admission {
            trust: verification.trust,
            revoked: verification.revoked,
            now_ms: p.dispatched_at_ms,
        };
        let frame = FrameKey::new(&p.consumer_frame)?;
        let sponsors = resolve(&admitted, p.sponsor_logins.clone())?;
        let binding = Binding {
            run: &p.run,
            subject: &p.subject,
            git: &actual,
            frame: &frame,
            admission: &admitted,
        };
        // The publisher verified the local descriptor when it reconstructed the candidate.
        // The portable verifier checks the Git evidence above against the actual repository
        // and carries the exact approved descriptor reference into the consumer comparison.
        let args = p.decision.consumer_arguments()?;
        let local_tree_ref = args["business_args"]["tree_ref"]["$artifact_ref"]
            .as_str()
            .filter(|reference| git::local_tree_reference(reference));
        let artifacts = git::GitArtifacts::read(verification.git, &actual, &patch, local_tree_ref)?;
        let consumer = binding.open(&p.gate, p.issue, &sponsors, artifacts)?;
        p.verify(&admitted, &consumer)?;
        Ok(VerifiedReport {
            report: self.clone(),
            opening_trust: verification.trust.clone(),
        })
    }

    pub fn body(&self) -> Result<String> {
        Ok(format!(
            "{}{BEGIN}{}{END}",
            self.payload.body,
            URL_SAFE_NO_PAD.encode(canonical(self)?)
        ))
    }
}

impl UnsignedReport {
    fn check_distinct_publisher(&self, public_key: &str, trust: &VerifiedTrust) -> Result<()> {
        for proof in &self.approval.signatures {
            if trust.principal_key_matches(&proof.signer, public_key)? {
                return Err(Error::Invalid("publisher key also signed the approval"));
            }
        }
        Ok(())
    }

    fn verify(&self, admission: &Admission<'_>, consumer: &Consumer) -> Result<()> {
        let frame = FrameKey::new(&self.consumer_frame)?;
        let expected = effect_key(&self.run.pin_digest, &self.run.run_id, &frame);
        self.gate.verify(&self.subject, &self.git)?;
        let sponsors = resolve(admission, self.sponsor_logins.clone())?;
        let mut all_sponsors = sponsors.clone();
        all_sponsors.extend(
            self.approval
                .signatures
                .iter()
                .map(|proof| proof.signer.clone()),
        );
        if self.issue <= 0
            || self.body != self.gate.body(self.issue)?
            || self.body_digest != digest(self.body.as_bytes())
            || self.checks_digest != digest(&canonical(&self.gate.checks)?)
            || self.evidence_digest != digest(&canonical(&self.gate)?)
            || self.decision_digest != digest(&canonical(&self.approval)?)
            || self.effect_id != expected.0.effect_id
            || self.idempotency_key != expected.1
            || self.sponsors != all_sponsors
            || self.subject.repository != self.run.repository
            || !self
                .decision
                .verify("open_pr", &self.approval, &self.run, admission)?
        {
            return Err(Error::Report);
        }
        self.decision
            .check_consumer(consumer, &self.run, admission.trust)?;
        self.decision
            .check_github_exclusions(&self.run, &sponsors, admission.trust)?;
        Ok(())
    }
}

impl VerifiedReport {
    pub(super) fn check_opening_run(&self, live: &LiveAdmission<'_>) -> Result<()> {
        let p = &self.report.payload;
        if p.dispatched_at_ms > live.observed_utc_ms {
            return Err(Error::Report);
        }
        approval::check_run(&p.run, &self.opening_trust, &live.revoked, live.now_ms)?;
        Ok(())
    }

    pub(super) fn check_opening_authority(&self, live: &LiveAdmission<'_>) -> Result<()> {
        self.check_opening_run(live)?;
        let p = &self.report.payload;
        // Keep the opening decision's expiry historical while applying live
        // revocations under the exact opening Pin's trust.
        let admission = Admission {
            trust: &self.opening_trust,
            revoked: &live.revoked,
            now_ms: p.dispatched_at_ms,
        };
        if !p
            .decision
            .verify("open_pr", &p.approval, &p.run, &admission)?
        {
            return Err(Error::Report);
        }
        Ok(())
    }

    /// Check the branch allocated to the signed publication effect.
    pub fn verify_head_ref(&self, actual: &str) -> Result<()> {
        self.report.verify_head_ref(actual)
    }

    pub(super) fn check_pr(&self, pr: &PullRequest, git: &GitEvidence) -> Result<()> {
        self.report.check_pr(pr, git)
    }

    pub(super) fn check_sponsor_link(&self, store: &Store, pr: &PullRequest) -> Result<()> {
        self.report.check_sponsor_link(store, pr)
    }

    /// Only one merge effect can own the branch transition for this opening
    /// receipt. The dedicated actor is part of that private, immutable claim.
    pub(super) fn claim_merge(
        &self,
        store: &mut Store,
        effect: &str,
        actor: Option<&str>,
    ) -> Result<()> {
        let (frame, binding) = self.report.merge_claim(effect, actor)?;
        Ok(store.record_checkpoint(&self.report.payload.run.run_id, &frame, binding.as_bytes())?)
    }

    pub(super) fn check_merge_claim(
        &self,
        store: &Store,
        effect: &str,
        actor: Option<&str>,
    ) -> Result<()> {
        self.report.check_merge_claim(store, effect, actor)
    }

    pub(super) fn body(&self) -> Result<String> {
        self.report.body()
    }

    pub(super) fn sponsors(&self) -> &BTreeSet<String> {
        &self.report.payload.sponsors
    }
}

/// The host hands canonical bytes to an operator-controlled signer. The
/// engine receives only the detached signature and verifies it before use.
pub struct Publisher<'a> {
    pub pin: &'a Pin,
    pub login: &'a str,
    pub public_key: &'a str,
    pub sign: &'a dyn Fn(&[u8]) -> Result<String>,
}

pub(super) struct Draft<'a> {
    pub run: &'a RunContext,
    pub prepared: &'a PreparedDecision,
    pub signed: &'a SignedDecision,
    pub subject: &'a Subject,
    pub current: &'a Current,
    pub idempotency_key: &'a str,
}

pub(super) fn prepare_report(
    draft: Draft<'_>,
    admission: &Admission<'_>,
    publisher: &Publisher<'_>,
    dispatched_at_ms: i64,
) -> Result<OpenMutation> {
    let current = draft.current;
    let gate = current.gate.clone().ok_or(Error::Report)?;
    let git = current.git.clone();
    let issue = match current.consumer.args.get("issue_number") {
        Some(Bindable::Int(issue)) => *issue,
        _ => return Err(Error::Report),
    };
    if publisher.pin.digest()? != draft.run.pin_digest
        || publisher.pin.trust_digest != draft.run.trust_digest
        || publisher.pin.trust_serial != draft.run.trust_serial
        || publisher.login.is_empty()
        || !(0..=admission.now_ms).contains(&dispatched_at_ms)
    {
        return Err(Error::Report);
    }
    let mut sponsors = current.sponsors.clone();
    sponsors.extend(
        draft
            .signed
            .signatures
            .iter()
            .map(|proof| proof.signer.clone()),
    );
    let payload = UnsignedReport {
        schema: SCHEMA.into(),
        pin: publisher.pin.clone(),
        run: draft.run.clone(),
        decision: draft.prepared.clone(),
        approval: draft.signed.clone(),
        decision_digest: digest(&canonical(draft.signed)?),
        subject: draft.subject.clone(),
        git,
        checks_digest: digest(&canonical(&gate.checks)?),
        evidence_digest: digest(&canonical(&gate)?),
        gate,
        body: current.body.clone(),
        body_digest: digest(current.body.as_bytes()),
        issue,
        consumer_frame: current.consumer.frame.as_str().to_owned(),
        effect_id: effect_key(
            &draft.run.pin_digest,
            &draft.run.run_id,
            &current.consumer.frame,
        )
        .0
        .effect_id,
        idempotency_key: draft.idempotency_key.into(),
        sponsor_logins: current.issue_logins.clone(),
        sponsors,
        publisher_login: publisher.login.into(),
        dispatched_at_ms,
    };
    // Verify the report in the same time domain as an independent verifier.
    // Publication has already checked authorization against the admission bound.
    let observed = Admission {
        now_ms: payload.dispatched_at_ms,
        ..*admission
    };
    payload.verify(&observed, &current.consumer)?;
    payload.check_distinct_publisher(publisher.public_key, admission.trust)?;
    let bytes = payload.signing_bytes()?;
    let signature = (publisher.sign)(&bytes).map_err(|error| match error {
        error @ Error::Host(_) => error,
        _ => Error::Report,
    })?;
    verify_signature(publisher.public_key, &signature, &bytes)?;
    let report = payload.attach(signature)?;
    Ok(OpenMutation {
        publisher_login: publisher.login.into(),
        subject: draft.subject.clone(),
        head_ref: head_ref(draft.idempotency_key),
        body: report.body()?,
        idempotency_key: draft.idempotency_key.into(),
    })
}

fn head_ref(idem: &str) -> String {
    format!(
        "refs/heads/af-publication/{}",
        idem.strip_prefix("sha256:").unwrap_or(idem)
    )
}
