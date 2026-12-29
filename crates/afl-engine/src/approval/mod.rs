//! Single-host decision authority. The host supplies authenticated Pin context,
//! current revocations, UTC time and fresh business state at the consuming sink.

pub(crate) mod encoding;
pub(crate) mod requester;
pub(crate) mod trust;

pub use crate::subrun::local::RecordedSubrunStatus;
pub use encoding::{Bindable, ManifestRef};
pub use requester::{
    AuthChallenge, RunContext, admit_local_actor, admit_requester, admitted_root_id, check_run,
    inspect_auth_challenge, issue_auth_challenge, prepare_migrated_local_actor, read_run,
    recorded_root_id, recorded_run, recorded_run_challenge, recorded_subrun_status,
};
pub use trust::{KeyQuorum, Proof, TrustAnchor, VerifiedTrust, WorkflowPolicy};

use crate::storage::{
    ConsumerBinding, DecisionKey, DecisionReceipt, DecisionStatus, EffectKey, EffectRequest,
    FrameKey, PendingDecision, Reservation, Store,
};
use encoding::{Int, canonical, check_encoded, digest, encode_record, hash, identifier, nonce};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const PREPARED: &str = "afl/prepared-decision@1";
const SIGNED: &str = "afl/signed-decision@3";
const LEGACY_SIGNED: &str = "afl/signed-decision@2";
pub(crate) const GIT_OPS: [&str; 2] = ["@af/git@1.open_pr@1", "@af/git@1.merge@1"];

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("E0506 invalid {0}")]
    Invalid(&'static str),
    #[error("AFL trust refused: {0}")]
    Trust(&'static str),
    #[error("AFL decision escalated: decide_unsatisfiable_escalated")]
    Unsatisfiable,
    #[error("AFL decision quorum not met")]
    Quorum,
    #[error("AFL duplicate signing principal")]
    DuplicatePrincipal,
    #[error("AFL excluded or revoked signing principal")]
    Excluded,
    #[error("AFL signature verification failed")]
    Signature,
    #[error("AFL legacy @2 signature refused; prepare a new @3 decision")]
    Legacy,
    #[error("AFL requester challenge missing, expired, consumed or does not match this run")]
    Challenge,
    #[error("AFL decision expired")]
    Expired,
    #[error("AFL decision expired")]
    PendingExpired,
    #[error("AFL decision expired")]
    PendingExpiry(Box<DecisionKey>, i64),
    #[error("AFL decision binding differs from the prepared or current consumer")]
    Binding,
    #[error("AFL secure nonce generation failed")]
    Entropy,
    #[error(transparent)]
    Store(#[from] crate::storage::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Canonical(#[from] af_contracts::canonical_json::CanonicalError),
}

impl Error {
    pub(crate) fn at_decision(self, key: &DecisionKey, now_ms: i64) -> Self {
        match self {
            Self::PendingExpired => Self::PendingExpiry(Box::new(key.clone()), now_ms),
            error => error,
        }
    }
}

/// Current host authority for one API call. The revocation set is an additive
/// veto over principal IDs and is obtained independently of pinned trust.
pub struct Admission<'a> {
    pub trust: &'a VerifiedTrust,
    pub revoked: &'a BTreeSet<String>,
    pub now_ms: i64,
}

#[derive(Debug, Clone)]
pub struct Quorum {
    pub group: String,
    pub k: i64,
}

#[derive(Debug, Clone)]
pub struct DecisionSpec {
    pub run_id: String,
    pub frame: FrameKey,
    pub step_id: String,
    pub expires_at_ms: i64,
    pub choices: BTreeSet<String>,
    pub authorized_choices: BTreeSet<String>,
    pub quorum: Quorum,
    pub require_groups: BTreeSet<String>,
    pub all_of_groups: BTreeSet<String>,
    pub exclude_principals: BTreeSet<String>,
    pub prompt_digest: String,
    pub consumer: Consumer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSubject {
    pub repository: String,
    pub base: String,
    pub head: String,
    pub cumulative_diff_digest: String,
    /// Complete changed paths in strictly increasing order, from the cumulative diff.
    pub changed_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Consumer {
    pub frame: FrameKey,
    pub op_id: String,
    pub args: BTreeMap<String, Bindable>,
    /// Mandatory for Git publication. The sink supplies this again from live state.
    pub git: Option<GitSubject>,
    /// Captured read-only durable memory snapshots bound into the reserved effect.
    pub memory_snapshots: Vec<crate::reducer::execution::AgentMemorySnapshot>,
}

impl Consumer {
    pub(crate) fn binding(&self, run: &RunContext) -> Result<WireConsumer> {
        if GIT_OPS.contains(&self.op_id.as_str()) != self.git.is_some() || self.op_id.is_empty() {
            return Err(Error::Invalid("consumer operation or Git subject"));
        }
        let git = self
            .git
            .as_ref()
            .map(|subject| {
                let commit = |value: &str| {
                    matches!(value.len(), 40 | 64)
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                };
                if subject.repository != run.repository
                    || !commit(&subject.base)
                    || !commit(&subject.head)
                    || subject.changed_paths.is_empty()
                    || subject
                        .changed_paths
                        .windows(2)
                        .any(|pair| pair[0] >= pair[1])
                    || subject.changed_paths.iter().any(|path| {
                        path.contains(['\\', '\0'])
                            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
                    })
                {
                    return Err(Error::Invalid("cumulative Git subject"));
                }
                digest(&subject.cumulative_diff_digest)?;
                Ok(json!({
                    "repository": subject.repository,
                    "base": subject.base,
                    "head": subject.head,
                    "cumulative_diff_digest": {"$digest": subject.cumulative_diff_digest},
                    "changed_paths": subject.changed_paths,
                }))
            })
            .transpose()?;
        let mut payload = json!({
            "business_args": encode_record(&self.args)?,
            "consumer_frame": self.frame.as_str(),
            "git": git,
            "repository": run.repository,
            "workflow": run.workflow,
        });
        if !self.memory_snapshots.is_empty() {
            payload["memory_snapshots"] = serde_json::to_value(&self.memory_snapshots)
                .map_err(|_| Error::Invalid("memory snapshots"))?;
        }
        let bytes = canonical(&payload)?;
        Ok(WireConsumer {
            op_id: self.op_id.clone(),
            args_jcs: String::from_utf8(bytes).expect("canonical JSON is UTF-8"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireQuorum {
    group: String,
    k: Int,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAuthority {
    quorum: WireQuorum,
    require_groups: BTreeSet<String>,
    all_of_groups: BTreeSet<String>,
    exclude_principals_digest: String,
    allow_self_approval: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WireConsumer {
    op_id: String,
    args_jcs: String,
}

impl From<&WireConsumer> for ConsumerBinding {
    fn from(binding: &WireConsumer) -> Self {
        Self {
            op_id: binding.op_id.clone(),
            args_jcs: binding.args_jcs.as_bytes().to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preimage {
    schema: String,
    pin_digest: String,
    run_id: String,
    frame_key: String,
    decide_step_id: String,
    nonce: String,
    expires_at_ms: Int,
    authority: WireAuthority,
    authorized_choices: BTreeSet<String>,
    choice: String,
    prompt_digest: String,
    consumer_binding: WireConsumer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedDecision {
    schema: String,
    /// Default display choice. Each signature commits to its selected choice.
    preimage: Preimage,
    choices: BTreeSet<String>,
    exclude_principals: BTreeSet<String>,
    issued_at_ms: Int,
}

/// The publication envelope uses its own wire spelling for the preparation.
/// Preserve that spelling when reconstructing the publisher's signed bytes.
pub(crate) mod publication_decision {
    use super::{Deserialize, PREPARED, PreparedDecision, Serialize};
    use serde::{Deserializer, Serializer, de, ser};

    const REPORT_DECISION: &str = "afl/decision@3";

    pub(crate) fn serialize<S: Serializer>(
        decision: &PreparedDecision,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if decision.schema != PREPARED {
            return Err(ser::Error::custom("invalid prepared decision schema"));
        }
        let mut wire = decision.clone();
        wire.schema = REPORT_DECISION.into();
        wire.serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PreparedDecision, D::Error> {
        let mut wire = PreparedDecision::deserialize(deserializer)?;
        if wire.schema != REPORT_DECISION {
            return Err(de::Error::custom("invalid report decision schema"));
        }
        wire.schema = PREPARED.into();
        Ok(wire)
    }
}

impl PreparedDecision {
    pub fn remaining_ms(&self, now_ms: i64) -> Result<u64> {
        self.preimage
            .expires_at_ms
            .0
            .checked_sub(now_ms)
            .and_then(|remaining| u64::try_from(remaining).ok())
            .filter(|remaining| *remaining > 0)
            .ok_or(Error::Expired)
    }

    pub fn key(&self) -> Result<DecisionKey> {
        Ok(DecisionKey {
            run_id: self.preimage.run_id.clone(),
            frame: FrameKey::new(&self.preimage.frame_key)?,
            step_id: self.preimage.decide_step_id.clone(),
            nonce: self.preimage.nonce.clone(),
        })
    }

    pub fn choices(&self) -> &BTreeSet<String> {
        &self.choices
    }

    /// Check this decision's lifetime while `status` is still pending.
    pub fn check_pending_expiry(&self, status: &DecisionStatus, now_ms: i64) -> Result<()> {
        check_pending_expiry(status, self.issued_at_ms.0, self.expires_at_ms(), now_ms)
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.preimage.expires_at_ms.0
    }

    /// The byte identity of the cumulative patch in a prepared Git subject.
    pub fn diff_digest(&self) -> Result<Option<String>> {
        let binding: Value = serde_json::from_str(&self.preimage.consumer_binding.args_jcs)?;
        if binding["git"].is_null() {
            return Ok(None);
        }
        let value = binding["git"]["cumulative_diff_digest"]["$digest"]
            .as_str()
            .ok_or(Error::Binding)?;
        digest(value)?;
        Ok(Some(value.into()))
    }

    fn document(
        &self,
        status: &DecisionStatus,
        receipt: Option<&SignedDecision>,
        revoked: &BTreeSet<String>,
    ) -> Result<Value> {
        let preimage = &self.preimage;
        let authority = &preimage.authority;
        let binding: Value = serde_json::from_str(&preimage.consumer_binding.args_jcs)?;
        let choice_preimages = self
            .choices
            .iter()
            .map(|choice| {
                let bytes = self.signing_bytes(choice)?;
                Ok((
                    choice,
                    json!({
                        "canonical_jcs_object": serde_json::from_slice::<Value>(&bytes)?,
                        "sha256": hash(&bytes),
                    }),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let received: BTreeSet<_> = receipt
            .into_iter()
            .flat_map(|receipt| &receipt.signatures)
            .map(|proof| &proof.signer)
            .collect();
        let frame = preimage
            .frame_key
            .strip_prefix("fk1:")
            .ok_or(Error::Binding)?;
        let step_path = frame
            .split('/')
            .map(|part| part.split_once('@').map_or(part, |(step, _)| step))
            .collect::<Vec<_>>()
            .join("/");
        let mut document = json!({
            "schema": "afl/decision@3",
            "run_id": preimage.run_id,
            "step_path": step_path,
            "frame_key": preimage.frame_key,
            "pin_digest": preimage.pin_digest,
            "nonce": preimage.nonce,
            "authority": {
                "quorum": {"group": authority.quorum.group, "k": authority.quorum.k.0},
                "require_groups": authority.require_groups,
                "all_of_groups": authority.all_of_groups,
                "exclude_principals_digest": authority.exclude_principals_digest,
                "allow_self_approval": authority.allow_self_approval,
            },
            "prompt_digest": preimage.prompt_digest,
            "state": match status {
                DecisionStatus::Pending => "pending",
                DecisionStatus::Consumed { .. } => "approved",
                DecisionStatus::Denied | DecisionStatus::Revoked => "cancelled",
            },
            "consumer_op_id": preimage.consumer_binding.op_id,
            "consumer_args_jcs": preimage.consumer_binding.args_jcs,
            "authorized_choices": preimage.authorized_choices,
            "choice_preimages": choice_preimages,
            "received_principals": received,
            "excluded_principals": self.exclude_principals.union(revoked).collect::<BTreeSet<_>>(),
            "expires_at_ms": self.expires_at_ms(),
        });
        if let Some(receipt) = receipt {
            document["signed_preimage_sha256"] =
                json!(hash(receipt.canonical_preimage_jcs.as_bytes()));
        }
        if let Some(reference) = self.diff_digest()? {
            document["diff_ref"] = json!(reference);
            document["changed_paths"] = binding["git"]["changed_paths"].clone();
        }
        Ok(document)
    }

    /// Exact RFC 8785 bytes sent to the external signing tool.
    pub fn signing_bytes(&self, choice: &str) -> Result<Vec<u8>> {
        if self.schema != PREPARED
            || self.preimage.schema != SIGNED
            || !self.choices.contains(choice)
        {
            return Err(Error::Invalid("decision schema or choice"));
        }
        let args = &self.preimage.consumer_binding.args_jcs;
        let decoded: Value = serde_json::from_str(args)?;
        if canonical(&decoded)? != args.as_bytes() {
            return Err(Error::Binding);
        }
        check_encoded(&decoded)?;
        let mut preimage = self.preimage.clone();
        preimage.choice = choice.to_owned();
        canonical(&preimage)
    }

    /// Verify the exact bytes, choice and current principal quorum offline.
    /// An offline verification alone grants no permission to dispatch.
    pub fn verify(
        &self,
        choice: &str,
        receipt: &SignedDecision,
        run: &RunContext,
        admission: &Admission<'_>,
    ) -> Result<bool> {
        self.verify_inner(choice, receipt, run, admission, true)
    }

    /// A clock before the issue time is wrong, so it must not expire a pending decision.
    pub(crate) fn check_live_expiry(
        &self,
        status: &DecisionStatus,
        sample: &crate::publication::LiveAdmission<'_>,
    ) -> Result<()> {
        if *status == DecisionStatus::Pending {
            self.check_observed_issuance(sample.observed_utc_ms)?;
        }
        self.check_pending_expiry(status, sample.now_ms)
    }

    pub(crate) fn check_observed_issuance(&self, observed_utc_ms: i64) -> Result<()> {
        if observed_utc_ms < self.issued_at_ms.0 {
            return Err(Error::Expired);
        }
        Ok(())
    }

    pub(crate) fn verify_inner(
        &self,
        choice: &str,
        receipt: &SignedDecision,
        run: &RunContext,
        admission: &Admission<'_>,
        require_fresh: bool,
    ) -> Result<bool> {
        if receipt.schema == LEGACY_SIGNED {
            return Err(Error::Legacy);
        }
        let bytes = self.signing_bytes(choice)?;
        if receipt.schema != SIGNED
            || receipt.canonical_preimage_jcs.as_bytes() != bytes
            || self.preimage.pin_digest != run.pin_digest
            || self.preimage.run_id != run.run_id
            || self.preimage.authority.exclude_principals_digest
                != hash(&canonical(&self.exclude_principals)?)
        {
            return Err(Error::Binding);
        }
        let args = &self.preimage.consumer_binding.args_jcs;
        let decoded: Value = serde_json::from_str(args)?;
        if decoded["repository"].as_str() != Some(&run.repository)
            || decoded["workflow"].as_str() != Some(&run.workflow)
        {
            return Err(Error::Binding);
        }
        requester::check_run(run, admission.trust, admission.revoked, admission.now_ms)?;
        if admission.now_ms < self.issued_at_ms.0
            || require_fresh && admission.now_ms >= self.preimage.expires_at_ms.0
        {
            return Err(Error::Expired);
        }
        let eligible = self.eligible(run, admission)?;
        let mut signers = BTreeSet::new();
        for proof in &receipt.signatures {
            if self.exclude_principals.contains(&proof.signer)
                || admission.revoked.contains(&proof.signer)
            {
                return Err(Error::Excluded);
            }
            if !signers.insert(proof.signer.clone()) {
                return Err(Error::DuplicatePrincipal);
            }
            if !eligible.contains(&proof.signer) {
                return Err(Error::Quorum);
            }
            admission.trust.verify_principal(proof, &bytes)?;
        }
        self.check_quorum(admission.trust, &signers)
            .map_err(|err| match err {
                Error::Unsatisfiable => Error::Quorum,
                other => other,
            })?;
        Ok(self.preimage.authorized_choices.contains(choice))
    }

    pub(crate) fn check_live_quorum(
        &self,
        run: &RunContext,
        admission: &Admission<'_>,
    ) -> Result<()> {
        self.check_quorum(admission.trust, &self.eligible(run, admission)?)
    }

    fn eligible(&self, run: &RunContext, admission: &Admission<'_>) -> Result<BTreeSet<String>> {
        eligible(
            &self.preimage.authority,
            &self.preimage.consumer_binding.op_id,
            &self.exclude_principals,
            run,
            admission,
        )
    }

    fn check_quorum(&self, trust: &VerifiedTrust, eligible: &BTreeSet<String>) -> Result<()> {
        check_quorum(
            &self.preimage.authority,
            trust,
            eligible,
            &self.preimage.consumer_binding.op_id,
        )
    }

    /// Build the storage receipt after verifying the signed preimage and live authority.
    pub(crate) fn verified_receipt(
        &self,
        receipt: &SignedDecision,
        run: &RunContext,
    ) -> Result<DecisionReceipt> {
        Ok(DecisionReceipt {
            receipt_id: hash(receipt.canonical_preimage_jcs.as_bytes()),
            signed_bytes: canonical(receipt)?,
            decision: self.key()?,
            pin_digest: run.pin_digest.clone(),
            expires_at_ms: self.preimage.expires_at_ms.0,
            prepared_choice: self.preimage.choice.clone(),
            consumer: (&self.preimage.consumer_binding).into(),
        })
    }

    pub(crate) fn check_consumer(
        &self,
        consumer: &Consumer,
        run: &RunContext,
        trust: &VerifiedTrust,
    ) -> Result<()> {
        if consumer.binding(run)? != self.preimage.consumer_binding {
            return Err(Error::Binding);
        }
        if let Some(subject) = &consumer.git {
            let policy = trust.workflow(&run.workflow, &run.repository)?;
            if trust.protected(&run.workflow, &consumer.op_id, &subject.changed_paths)?
                && !policy
                    .protected_group
                    .as_ref()
                    .is_some_and(|group| self.preimage.authority.require_groups.contains(group))
            {
                return Err(Error::Trust(
                    "protected paths require the signed workflow group",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn consumer_arguments(&self) -> Result<Value> {
        Ok(serde_json::from_str(
            &self.preimage.consumer_binding.args_jcs,
        )?)
    }

    pub(crate) fn check_github_exclusions(
        &self,
        run: &RunContext,
        sponsors: &BTreeSet<String>,
        trust: &VerifiedTrust,
    ) -> Result<()> {
        let policy = trust.workflow(&run.workflow, &run.repository)?;
        if sponsors.iter().any(|principal| {
            !self.exclude_principals.contains(principal)
                && policy.sole_operator.as_ref() != Some(principal)
        }) {
            return Err(Error::Trust("missing GitHub contributor exclusions"));
        }
        Ok(())
    }
}

fn eligible(
    authority: &WireAuthority,
    op_id: &str,
    excludes: &BTreeSet<String>,
    run: &RunContext,
    admission: &Admission<'_>,
) -> Result<BTreeSet<String>> {
    let trust = admission.trust;
    let policy = trust.workflow(&run.workflow, &run.repository)?;
    if authority.allow_self_approval != policy.allow_self_approval
        || !policy.allowed_ops.contains(op_id)
        || authority.quorum.group != policy.quorum_group
        || authority.quorum.k.0 < policy.minimum_quorum
        || !policy.required_groups.is_subset(&authority.require_groups)
        || !policy.all_of_groups.is_subset(&authority.all_of_groups)
        || excludes.iter().any(|name| !trust.known(name))
    {
        return Err(Error::Trust(
            "decision does not satisfy signed workflow scope",
        ));
    }
    if !authority.allow_self_approval
        && ![&run.on_behalf_of, &run.started_by]
            .into_iter()
            .all(|name| excludes.contains(name))
    {
        return Err(Error::Trust("missing separation-of-duties exclusions"));
    }
    trust.check_operation(op_id)?;
    let mut eligible = BTreeSet::new();
    for group in std::iter::once(&authority.quorum.group)
        .chain(&authority.require_groups)
        .chain(&authority.all_of_groups)
    {
        eligible.extend(
            trust
                .group(group)?
                .iter()
                .filter(|name| {
                    !excludes.contains(*name)
                        && !admission.revoked.contains(*name)
                        && policy
                            .sole_operator
                            .as_ref()
                            .is_none_or(|operator| operator == *name)
                })
                .cloned(),
        );
    }
    Ok(eligible)
}

fn check_quorum(
    authority: &WireAuthority,
    trust: &VerifiedTrust,
    eligible: &BTreeSet<String>,
    op_id: &str,
) -> Result<()> {
    let quorum = trust.group(&authority.quorum.group)?;
    let k = usize::try_from(authority.quorum.k.0).map_err(|_| Error::Invalid("quorum size"))?;
    if k == 0 || k > quorum.len() {
        return Err(Error::Unsatisfiable);
    }
    // An unanimous grant decision already fills the quorum of that same group.
    let mut slots = if op_id == afl_ir::ISSUE_GRANT_OP
        && authority.all_of_groups.contains(&authority.quorum.group)
    {
        Vec::new()
    } else {
        vec![quorum.intersection(eligible).collect::<Vec<_>>(); k]
    };
    for group in &authority.require_groups {
        slots.push(trust.group(group)?.intersection(eligible).collect());
    }
    for group in &authority.all_of_groups {
        for name in trust.group(group)? {
            if !eligible.contains(name) {
                return Err(Error::Unsatisfiable);
            }
            slots.push(vec![name]);
        }
    }
    distinct_votes(&slots)
}

fn distinct_votes(slots: &[Vec<&String>]) -> Result<()> {
    // Augment one match at a time. Each principal has capacity one, even if
    // several groups contain that principal.
    fn augment<'a>(
        slot: usize,
        slots: &[Vec<&'a String>],
        owners: &mut BTreeMap<&'a String, usize>,
        seen: &mut BTreeSet<&'a String>,
    ) -> bool {
        for principal in &slots[slot] {
            if seen.insert(principal)
                && owners
                    .get(principal)
                    .copied()
                    .is_none_or(|old| augment(old, slots, owners, seen))
            {
                owners.insert(principal, slot);
                return true;
            }
        }
        false
    }

    let mut owners = BTreeMap::new();
    for slot in 0..slots.len() {
        if !augment(slot, slots, &mut owners, &mut BTreeSet::new()) {
            return Err(Error::Unsatisfiable);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedDecision {
    pub schema: String,
    pub canonical_preimage_jcs: String,
    pub signatures: Vec<Proof>,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Outcome {
    Denied,
    Approved(Reservation),
}

pub fn prepare(
    store: &mut Store,
    spec: &DecisionSpec,
    admission: &Admission<'_>,
) -> Result<PreparedDecision> {
    prepare_inner(store, spec, admission, admission.now_ms, None, true)
}

/// As [`prepare`], but it records nothing.
pub(crate) fn validate(
    store: &mut Store,
    spec: &DecisionSpec,
    admission: &Admission<'_>,
) -> Result<PreparedDecision> {
    prepare_inner(store, spec, admission, admission.now_ms, None, false)
}

pub(crate) fn prepare_relative(
    store: &mut Store,
    mut spec: DecisionSpec,
    admission: &Admission<'_>,
    issued_at_ms: i64,
    ttl_ms: i64,
    record: bool,
) -> Result<PreparedDecision> {
    if !(0..=admission.now_ms).contains(&issued_at_ms) {
        return Err(Error::Expired);
    }
    spec.expires_at_ms = issued_at_ms.checked_add(ttl_ms).ok_or(Error::Expired)?;
    prepare_inner(store, &spec, admission, issued_at_ms, Some(ttl_ms), record)
}

fn decision_authority(
    spec: &DecisionSpec,
    run: &RunContext,
    admission: &Admission<'_>,
) -> Result<(WireAuthority, BTreeSet<String>)> {
    let policy = admission.trust.workflow(&run.workflow, &run.repository)?;
    let mut excludes = spec.exclude_principals.clone();
    if !policy.allow_self_approval {
        excludes.extend([run.on_behalf_of.clone(), run.started_by.clone()]);
    } else if let Some(operator) = &policy.sole_operator {
        excludes.extend(
            [run.on_behalf_of.clone(), run.started_by.clone()]
                .into_iter()
                .filter(|actor| actor != operator),
        );
    }
    let authority = WireAuthority {
        quorum: WireQuorum {
            group: spec.quorum.group.clone(),
            k: Int(spec.quorum.k),
        },
        require_groups: spec.require_groups.clone(),
        all_of_groups: spec.all_of_groups.clone(),
        exclude_principals_digest: hash(&canonical(&excludes)?),
        allow_self_approval: policy.allow_self_approval,
    };
    Ok((authority, excludes))
}

pub(crate) fn check_spec_quorum(
    spec: &DecisionSpec,
    run: &RunContext,
    admission: &Admission<'_>,
) -> Result<()> {
    let (authority, excludes) = decision_authority(spec, run, admission)?;
    let eligible = eligible(&authority, &spec.consumer.op_id, &excludes, run, admission)?;
    check_quorum(&authority, admission.trust, &eligible, &spec.consumer.op_id)
}

fn prepare_inner(
    store: &mut Store,
    spec: &DecisionSpec,
    admission: &Admission<'_>,
    issued_at_ms: i64,
    ttl_ms: Option<i64>,
    record: bool,
) -> Result<PreparedDecision> {
    let run = requester::read_root_run(store, &spec.run_id, admission.trust)?;
    requester::check_run(&run, admission.trust, admission.revoked, admission.now_ms)?;
    identifier(&spec.step_id)?;
    digest(&spec.prompt_digest)?;
    let default_choice = spec
        .authorized_choices
        .first()
        .filter(|_| spec.authorized_choices.is_subset(&spec.choices))
        .ok_or(Error::Invalid("explicit authorized_choices"))?;
    for choice in &spec.choices {
        identifier(choice)?;
    }
    let (authority, excludes) = decision_authority(spec, &run, admission)?;
    let mut prepared = PreparedDecision {
        schema: PREPARED.into(),
        preimage: Preimage {
            schema: SIGNED.into(),
            pin_digest: run.pin_digest.clone(),
            run_id: run.run_id.clone(),
            frame_key: spec.frame.as_str().into(),
            decide_step_id: spec.step_id.clone(),
            nonce: String::new(),
            expires_at_ms: Int(spec.expires_at_ms),
            authority,
            authorized_choices: spec.authorized_choices.clone(),
            choice: default_choice.clone(),
            prompt_digest: spec.prompt_digest.clone(),
            consumer_binding: spec.consumer.binding(&run)?,
        },
        choices: spec.choices.clone(),
        exclude_principals: excludes,
        issued_at_ms: Int(issued_at_ms),
    };
    let recover =
        |store: &Store, mut proposed: PreparedDecision| -> Result<Option<PreparedDecision>> {
            let Some(key) = store.current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)?
            else {
                return Ok(None);
            };
            let (current, status) = inspect(store, &key)?;
            proposed.preimage.nonce = key.nonce.clone();
            proposed.issued_at_ms = current.issued_at_ms;
            if let Some(ttl_ms) = ttl_ms {
                proposed.preimage.expires_at_ms = Int(current
                    .issued_at_ms
                    .0
                    .checked_add(ttl_ms)
                    .ok_or(Error::Expired)?);
            }
            if current != proposed {
                return Err(Error::Binding);
            }
            if ttl_ms.is_some() {
                current.check_consumer(&spec.consumer, &run, admission.trust)?;
                if status == DecisionStatus::Pending {
                    current.check_observed_issuance(issued_at_ms)?;
                }
                current
                    .check_pending_expiry(&status, admission.now_ms)
                    .map_err(|error| error.at_decision(&key, admission.now_ms))?;
                // A structural denial is settled as cancelled, whatever the quorum is now.
                let structural = matches!(
                    current.preimage.consumer_binding.op_id.as_str(),
                    STRUCTURAL_DECISION_OP | afl_ir::ISSUE_GRANT_OP
                );
                if status != DecisionStatus::Denied || !structural {
                    current.check_live_quorum(&run, admission)?;
                }
            }
            Ok(Some(current))
        };
    if let Some(current) = recover(store, prepared.clone())? {
        return Ok(current);
    }
    if store.checkpoint(&spec.run_id, &spec.frame)?.is_some() {
        return Err(crate::storage::Error::Conflict("decision checkpoint").into());
    }
    if spec.expires_at_ms <= admission.now_ms {
        return Err(Error::Expired);
    }
    prepared.check_consumer(&spec.consumer, &run, admission.trust)?;
    prepared.check_live_quorum(&run, admission)?;
    if !record {
        return Ok(prepared);
    }
    prepared.preimage.nonce = nonce()?;
    let pending = PendingDecision {
        key: prepared.key()?,
        expires_at_ms: spec.expires_at_ms,
        consuming_choice: default_choice.clone(),
        consumer: (&prepared.preimage.consumer_binding).into(),
    };
    match store.record_pending_decision(&pending, &canonical(&prepared)?) {
        Ok(()) => Ok(prepared),
        Err(crate::storage::Error::Conflict("current decision")) => {
            if let Some(current) = recover(store, prepared)? {
                Ok(current)
            } else if store.checkpoint(&spec.run_id, &spec.frame)?.is_some() {
                Err(crate::storage::Error::Conflict("decision checkpoint").into())
            } else {
                Err(Error::Binding)
            }
        }
        Err(err) => Err(err.into()),
    }
}

pub const STRUCTURAL_DECISION_OP: &str = "@std/control@1.decide@1";

/// Check the pending decision's recorded lifetime during workflow advancement.
pub fn check_pending_expiry(
    status: &DecisionStatus,
    issued_at_ms: i64,
    expires_at_ms: i64,
    now_ms: i64,
) -> Result<()> {
    if *status == DecisionStatus::Pending {
        if now_ms < issued_at_ms {
            return Err(Error::Expired);
        }
        if now_ms >= expires_at_ms {
            return Err(Error::PendingExpired);
        }
    }
    Ok(())
}

pub fn waiting_decision(store: &Store, run: &str) -> Result<Option<DecisionKey>> {
    Ok(store.waiting_decision(run)?)
}

/// Apply the local decision transition. Its consumer is entirely captured by the
/// prepared record and cannot authorize connector dispatch.
pub fn apply_structural_decision(
    store: &mut Store,
    key: &DecisionKey,
    choice: &str,
    receipt: &SignedDecision,
    admission: &Admission<'_>,
) -> Result<Outcome> {
    let (prepared, _) = inspect(store, key)?;
    if prepared.preimage.consumer_binding.op_id != STRUCTURAL_DECISION_OP {
        return Err(Error::Binding);
    }
    let run = requester::read_root_run(store, &key.run_id, admission.trust)?;
    let effect_id = hash(prepared.preimage.nonce.as_bytes());
    record_verified(
        store,
        &prepared,
        &run,
        VerifiedConsumption {
            choice,
            receipt,
            frame: key.frame.clone(),
            effect: EffectKey {
                authority_instance_id: run.pin_digest.clone(),
                effect_id: effect_id.clone(),
            },
            idempotency_key: effect_id,
            checkpoint: None,
        },
        admission,
        None,
        true,
    )
}

pub(crate) fn structural_choice(
    store: &mut Store,
    key: &DecisionKey,
    admission: &Admission<'_>,
) -> Result<Option<String>> {
    let (prepared, status) = inspect(store, key)?;
    let DecisionStatus::Consumed { effect, .. } = status else {
        return Ok(None);
    };
    if prepared.preimage.consumer_binding.op_id != STRUCTURAL_DECISION_OP {
        return Err(Error::Binding);
    }
    let receipt = inspect_receipt(store, key)?.ok_or(Error::Binding)?;
    let preimage: Preimage = serde_json::from_str(&receipt.canonical_preimage_jcs)?;
    let run = requester::read_root_run(store, &key.run_id, admission.trust)?;
    // Consumption checked the receipt's deadline before committing. A later
    // structural replay still verifies its signature with the live revocations.
    if !prepared.verify_inner(&preimage.choice, &receipt, &run, admission, false)? {
        return Err(Error::Binding);
    }
    let (request, _) = store.effect(&effect)?.ok_or(Error::Binding)?;
    store.record_reconciliation(
        &request,
        &crate::storage::EffectState::Completed(canonical(&json!({"choice": preimage.choice}))?),
    )?;
    Ok(Some(preimage.choice))
}

pub fn inspect(store: &Store, key: &DecisionKey) -> Result<(PreparedDecision, DecisionStatus)> {
    let bytes = store.decision_preimage(key)?.ok_or(Error::Binding)?;
    let prepared: PreparedDecision = serde_json::from_slice(&bytes)?;
    let (pending, status) = store.decision(key)?.ok_or(Error::Binding)?;
    if prepared.schema != PREPARED
        || prepared.preimage.schema != SIGNED
        || bytes != canonical(&prepared)?
        || prepared.key()? != *key
        || pending.expires_at_ms != prepared.preimage.expires_at_ms.0
        || pending.consuming_choice != prepared.preimage.choice
        || pending.consumer != ConsumerBinding::from(&prepared.preimage.consumer_binding)
    {
        return Err(Error::Binding);
    }
    prepared.signing_bytes(&pending.consuming_choice)?;
    Ok((prepared, status))
}

/// Project the checked durable preparation and receipt into the public signing document.
pub fn inspect_decision(
    store: &Store,
    key: &DecisionKey,
    revoked: &BTreeSet<String>,
) -> Result<(Value, DecisionStatus)> {
    let (prepared, status) = inspect(store, key)?;
    let receipt = inspect_receipt(store, key)?;
    if receipt.is_some()
        != matches!(
            status,
            DecisionStatus::Consumed { .. } | DecisionStatus::Denied
        )
    {
        return Err(Error::Binding);
    }
    Ok((
        prepared.document(&status, receipt.as_ref(), revoked)?,
        status,
    ))
}

pub const DECLINED: &str = "approval declined";

/// Check a denial's persisted binding to the prepared choice and admitted run.
/// Signature admission happens before the denial is committed.
pub fn inspect_denial(store: &Store, key: &DecisionKey, pin_digest: &str) -> Result<()> {
    let (prepared, status) = inspect(store, key)?;
    let receipt = inspect_receipt(store, key)?.ok_or(Error::Binding)?;
    let preimage: Preimage = serde_json::from_str(&receipt.canonical_preimage_jcs)?;
    if status != DecisionStatus::Denied
        || prepared.preimage.pin_digest != pin_digest
        || prepared
            .preimage
            .authorized_choices
            .contains(&preimage.choice)
        || receipt.signatures.is_empty()
        || receipt.canonical_preimage_jcs.as_bytes() != prepared.signing_bytes(&preimage.choice)?
    {
        return Err(Error::Binding);
    }
    Ok(())
}

/// Read the first signature evidence associated with a completed decision.
pub fn inspect_receipt(store: &Store, key: &DecisionKey) -> Result<Option<SignedDecision>> {
    store
        .signed_decision(key)?
        .map(|bytes| {
            let receipt: SignedDecision = serde_json::from_slice(&bytes)?;
            if receipt.schema != SIGNED || bytes != canonical(&receipt)? {
                return Err(Error::Binding);
            }
            Ok(receipt)
        })
        .transpose()
}

/// The single-host consuming sink. Use a freshly derived consumer subject,
/// including the cumulative diff and current base/head, before every reservation.
pub struct Consumption<'a> {
    pub key: &'a DecisionKey,
    pub choice: &'a str,
    pub receipt: &'a SignedDecision,
    pub current: &'a Consumer,
    pub effect: EffectKey,
    pub idempotency_key: String,
}

pub fn consume(
    store: &mut Store,
    request: Consumption<'_>,
    admission: &Admission<'_>,
) -> Result<Outcome> {
    consume_with_budget(store, request, admission, None)
}

pub(crate) fn consume_with_budget(
    store: &mut Store,
    request: Consumption<'_>,
    admission: &Admission<'_>,
    budget: Option<crate::storage::AttemptBudget>,
) -> Result<Outcome> {
    consume_inner(store, request, admission, budget, None)
}

pub(crate) fn consume_with_checkpoint(
    store: &mut Store,
    request: Consumption<'_>,
    admission: &Admission<'_>,
    checkpoint: (&FrameKey, &[u8]),
) -> Result<Outcome> {
    consume_inner(store, request, admission, None, Some(checkpoint))
}

fn consume_inner(
    store: &mut Store,
    request: Consumption<'_>,
    admission: &Admission<'_>,
    budget: Option<crate::storage::AttemptBudget>,
    checkpoint: Option<(&FrameKey, &[u8])>,
) -> Result<Outcome> {
    let (prepared, status) = inspect(store, request.key)?;
    let run = requester::read_root_run(store, &request.key.run_id, admission.trust)?;
    prepared.check_consumer(request.current, &run, admission.trust)?;
    requester::check_run(&run, admission.trust, admission.revoked, admission.now_ms)?;
    prepared.check_pending_expiry(&status, admission.now_ms)?;
    record_verified(
        store,
        &prepared,
        &run,
        VerifiedConsumption {
            choice: request.choice,
            receipt: request.receipt,
            frame: request.current.frame.clone(),
            effect: request.effect,
            idempotency_key: request.idempotency_key,
            checkpoint,
        },
        admission,
        budget,
        budget.is_none() || !matches!(status, DecisionStatus::Consumed { .. }),
    )
}

struct VerifiedConsumption<'a> {
    checkpoint: Option<(&'a FrameKey, &'a [u8])>,
    choice: &'a str,
    receipt: &'a SignedDecision,
    frame: FrameKey,
    effect: EffectKey,
    idempotency_key: String,
}

fn record_verified(
    store: &mut Store,
    prepared: &PreparedDecision,
    run: &RunContext,
    request: VerifiedConsumption<'_>,
    admission: &Admission<'_>,
    budget: Option<crate::storage::AttemptBudget>,
    require_fresh: bool,
) -> Result<Outcome> {
    let key = prepared.key()?;
    let approved = prepared.verify_inner(
        request.choice,
        request.receipt,
        run,
        admission,
        require_fresh,
    )?;
    let signed_bytes = canonical(request.receipt)?;
    if !approved {
        store.deny_decision(&key, admission.now_ms, &signed_bytes)?;
        return Ok(Outcome::Denied);
    }
    let receipt = prepared.verified_receipt(request.receipt, run)?;
    let effect = EffectRequest {
        key: request.effect,
        run_id: run.run_id.clone(),
        frame: request.frame,
        idempotency_key: request.idempotency_key,
        consumer: receipt.consumer.clone(),
    };
    Ok(Outcome::Approved(store.consume_and_reserve(
        &receipt,
        &effect,
        admission.now_ms,
        budget,
        request.checkpoint,
    )?))
}
