use super::encoding::{Int, canonical, digest, identifier, nonce, principal};
use super::{Error, Proof, Result, VerifiedTrust};
use crate::storage::{RunHeader, Store};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const CHALLENGE: &str = "afl/auth-challenge-preimage@1";
const LOCAL_PROOF: &[u8] = br#"{"schema":"afl/local-actor-proof@1"}"#;
const TTL_MS: i64 = 300_000;

/// Host-resolved context. `started_by` is the authenticated local actor,
/// while `on_behalf_of` is admitted by the challenge response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunContext {
    pub pin_digest: String,
    pub trust_digest: String,
    pub trust_serial: i64,
    pub workflow: String,
    pub run_id: String,
    pub repository: String,
    pub inputs_digest: String,
    pub on_behalf_of: String,
    pub started_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthChallenge {
    schema: String,
    nonce: String,
    issued_at_ms: Int,
    expires_at_ms: Int,
    run: RunContext,
}

impl AuthChallenge {
    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn run(&self) -> &RunContext {
        &self.run
    }

    pub fn issued_at_ms(&self) -> i64 {
        self.issued_at_ms.0
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.expires_at_ms.0
    }

    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        canonical(self)
    }

    /// Verify the offline response against the intended run and current admission data.
    /// Admission and single use still require the Store transaction.
    pub fn verify(
        &self,
        run: &RunContext,
        proof: &Proof,
        trust: &VerifiedTrust,
        revoked: &BTreeSet<String>,
        now_ms: i64,
    ) -> Result<()> {
        check_run(run, trust, revoked, now_ms)?;
        if self.schema != CHALLENGE
            || self.run != *run
            || self.issued_at_ms.0 < 0
            || self.issued_at_ms.0.checked_add(TTL_MS) != Some(self.expires_at_ms.0)
            || now_ms < self.issued_at_ms.0
            || now_ms >= self.expires_at_ms.0
        {
            return Err(Error::Challenge);
        }
        if revoked.contains(&proof.signer) || !trust.can_request(&run.on_behalf_of, &proof.signer) {
            return Err(Error::Challenge);
        }
        trust.verify_principal(proof, &self.signing_bytes()?)
    }
}

pub fn issue_auth_challenge(
    store: &mut Store,
    run: RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    now_ms: i64,
) -> Result<AuthChallenge> {
    check_run(&run, trust, revoked, now_ms)?;
    let expires = now_ms.checked_add(TTL_MS).ok_or(Error::Challenge)?;
    let challenge = AuthChallenge {
        schema: CHALLENGE.into(),
        nonce: nonce()?,
        issued_at_ms: Int(now_ms),
        expires_at_ms: Int(expires),
        run,
    };
    store.record_challenge(&challenge.nonce, &challenge.signing_bytes()?)?;
    Ok(challenge)
}

pub fn inspect_auth_challenge(store: &Store, nonce: &str) -> Result<AuthChallenge> {
    let bytes = store.challenge(nonce)?.ok_or(Error::Challenge)?;
    let challenge: AuthChallenge = serde_json::from_slice(&bytes)?;
    if challenge.schema != CHALLENGE
        || challenge.nonce != nonce
        || bytes != challenge.signing_bytes()?
    {
        return Err(Error::Challenge);
    }
    Ok(challenge)
}

pub fn admit_requester(
    store: &mut Store,
    run: &RunContext,
    nonce: &str,
    proof: &Proof,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    now_ms: i64,
) -> Result<()> {
    let challenge = inspect_auth_challenge(store, nonce)?;
    challenge.verify(run, proof, trust, revoked, now_ms)?;
    let header = RunHeader {
        pin_digest: run.pin_digest.clone(),
        bytes: challenge.signing_bytes()?,
    };
    store.start_with_challenge(
        nonce,
        &header.bytes,
        &run.run_id,
        &header,
        &canonical(proof)?,
        now_ms,
    )?;
    Ok(())
}

/// Admit the local actor already authenticated by the embedding host.
pub fn admit_local_actor(
    store: &mut Store,
    run: RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    now_ms: i64,
) -> Result<()> {
    if run.started_by != run.on_behalf_of {
        return Err(Error::Challenge);
    }
    let challenge = issue_auth_challenge(store, run, trust, revoked, now_ms)?;
    let header = RunHeader {
        pin_digest: challenge.run.pin_digest.clone(),
        bytes: challenge.signing_bytes()?,
    };
    store.start_with_challenge(
        challenge.nonce(),
        &header.bytes,
        &challenge.run.run_id,
        &header,
        LOCAL_PROOF,
        now_ms,
    )?;
    Ok(())
}

/// Admit an authenticated actor subject to a final host veto. The requester
/// proof and the run are tentative until the check inside the writer succeeds.
pub fn admit_local_actor_checked<G>(
    store: &mut Store,
    run: RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    now_ms: i64,
    check: impl FnOnce() -> Result<G>,
) -> Result<()> {
    if run.started_by != run.on_behalf_of {
        return Err(Error::Challenge);
    }
    let id = run.run_id.clone();
    let (header, nonce, proof) = prepare_migrated_local_actor(run, trust, revoked, now_ms)?;
    store.start_local_checked(&id, &header, &nonce, &proof, now_ms, check)
}

/// Prepare an admitted local-actor `RunHeader` and `(nonce, proof)` pair without writing
/// to the Store yet, so `commit_cutover` can persist them atomically with migration commit.
pub fn prepare_migrated_local_actor(
    run: RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(RunHeader, String, Vec<u8>)> {
    check_run(&run, trust, revoked, now_ms)?;
    let expires = now_ms.checked_add(TTL_MS).ok_or(Error::Challenge)?;
    let challenge = AuthChallenge {
        schema: CHALLENGE.into(),
        nonce: nonce()?,
        issued_at_ms: Int(now_ms),
        expires_at_ms: Int(expires),
        run,
    };
    let bytes = challenge.signing_bytes()?;
    let header = RunHeader {
        pin_digest: challenge.run.pin_digest.clone(),
        bytes,
    };
    Ok((header, challenge.nonce, LOCAL_PROOF.to_vec()))
}

fn admitted_header(store: &Store, run_id: &str) -> Result<(AuthChallenge, Vec<u8>)> {
    let header = store.run(run_id)?.ok_or(Error::Challenge)?;
    let challenge: AuthChallenge = serde_json::from_slice(&header.bytes)?;
    if challenge.schema != CHALLENGE
        || challenge.run.run_id != run_id
        || challenge.run.pin_digest != header.pin_digest
        || header.bytes != challenge.signing_bytes()?
    {
        return Err(Error::Challenge);
    }
    Ok((challenge, header.bytes))
}

/// Read the durable run binding for status display. Execution uses read_run.
pub fn recorded_run(store: &Store, run_id: &str) -> Result<RunContext> {
    let (root, chain) = subrun_chain(store, run_id, false)?;
    Ok(project_subrun(
        recorded_run_challenge(store, &root)?.run,
        &chain,
    ))
}

/// Read the recorded challenge for historical verification. Its signature
/// must still be checked by `read_run` before acting on the recorded context.
pub fn recorded_run_challenge(store: &Store, run_id: &str) -> Result<AuthChallenge> {
    Ok(admitted_header(store, run_id)?.0)
}

type SubrunChain = Vec<crate::subrun::SubrunRecord>;

fn subrun_chain(store: &Store, id: &str, require_admission: bool) -> Result<(String, SubrunChain)> {
    use crate::subrun::{MAX_SUBRUN_DEPTH, local::recorded_subrun};

    let mut chain: SubrunChain = Vec::new();
    let mut current = id.to_owned();
    while let Some((record, _)) =
        recorded_subrun(store, &current, require_admission).map_err(|_| Error::Challenge)?
    {
        if chain.len() >= usize::from(MAX_SUBRUN_DEPTH)
            || chain.last().is_some_and(|child| {
                child.child_depth != record.child_depth + 1
                    || child.propagated_deadline_ms > record.propagated_deadline_ms
                    || !child.authority_ops.is_subset(&record.authority_ops)
            })
        {
            return Err(Error::Challenge);
        }
        current.clone_from(&record.parent_run_id);
        chain.push(record);
    }
    if chain.last().is_some_and(|record| record.child_depth != 1) {
        return Err(Error::Challenge);
    }
    Ok((current, chain))
}

fn project_subrun(mut root: RunContext, chain: &SubrunChain) -> RunContext {
    if let Some(child) = chain.first() {
        root.run_id.clone_from(&child.child_run_id);
        root.inputs_digest.clone_from(&child.inputs_digest);
        root.pin_digest.clone_from(&child.pin_digest);
        root.workflow.clone_from(&child.workflow_id);
    }
    root
}

/// Resolve a child through its recorded parent handoffs to the requester root.
pub fn recorded_root_id(store: &Store, id: &str) -> Result<String> {
    let (root, _) = subrun_chain(store, id, false)?;
    Ok(root)
}

/// Resolve the root for commands that require a child admission before acting.
pub fn admitted_root_id(store: &Store, id: &str) -> Result<String> {
    let (root, _) = subrun_chain(store, id, true)?;
    Ok(root)
}

/// Read the status of a validated local handoff, if one exists.
pub fn recorded_subrun_status(
    store: &Store,
    id: &str,
) -> Result<Option<super::RecordedSubrunStatus>> {
    Ok(crate::subrun::local::recorded_subrun(store, id, false)
        .map_err(|_| Error::Challenge)?
        .map(|(_, status)| status))
}

pub fn read_run(store: &Store, run_id: &str, trust: &VerifiedTrust) -> Result<RunContext> {
    let (root, chain) = subrun_chain(store, run_id, true)?;
    let context = read_root_run(store, &root, trust)?;
    let mut workflow = &context.workflow;
    for child in chain.iter().rev() {
        trust.workflow(&child.workflow_id, &context.repository)?;
        for operation in &child.authority_ops {
            if !trust.allows_workflow_operation(workflow, &context.repository, operation)? {
                return Err(Error::Challenge);
            }
        }
        workflow = &child.workflow_id;
    }
    Ok(project_subrun(context, &chain))
}

/// Read a run that must have its own independently authenticated requester.
pub(crate) fn read_root_run(
    store: &Store,
    run_id: &str,
    trust: &VerifiedTrust,
) -> Result<RunContext> {
    let (challenge, bytes) = admitted_header(store, run_id)?;
    if challenge.run.trust_digest != trust.digest || challenge.run.trust_serial != trust.serial() {
        return Err(Error::Challenge);
    }
    let proof = store
        .requester_proof(&challenge.nonce, &bytes)?
        .ok_or(Error::Challenge)?;
    if proof == LOCAL_PROOF {
        if challenge.run.started_by != challenge.run.on_behalf_of
            && !store.is_committed_migration_target(&challenge.run.run_id)?
        {
            return Err(Error::Challenge);
        }
    } else {
        let parsed: Proof = serde_json::from_slice(&proof)?;
        if proof != canonical(&parsed)? {
            return Err(Error::Challenge);
        }
        challenge.verify(
            &challenge.run,
            &parsed,
            trust,
            &BTreeSet::new(),
            challenge.issued_at_ms.0,
        )?;
    }
    Ok(challenge.run)
}

pub fn check_run(
    run: &RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    now_ms: i64,
) -> Result<()> {
    trust.live(now_ms)?;
    digest(&run.pin_digest)?;
    if run.trust_digest != trust.digest || run.trust_serial != trust.serial() {
        return Err(Error::Trust("trust does not match the Pin"));
    }
    digest(&run.inputs_digest)?;
    identifier(&run.run_id)?;
    principal(&run.on_behalf_of)?;
    principal(&run.started_by)?;
    if [&run.on_behalf_of, &run.started_by]
        .into_iter()
        .any(|name| !trust.known(name) || revoked.contains(name))
    {
        return Err(Error::Trust("unresolved or revoked requester or starter"));
    }
    trust.workflow(&run.workflow, &run.repository)?;
    Ok(())
}

pub(crate) fn check_migrated_admission(
    store: &Store,
    header: &RunHeader,
    nonce: &str,
    proof: &[u8],
    authority: &super::Admission<'_>,
    now_ms: i64,
) -> Result<RunContext> {
    let challenge: AuthChallenge = serde_json::from_slice(&header.bytes)?;
    let run = &challenge.run;
    if challenge.schema != CHALLENGE
        || challenge.nonce != nonce
        || !nonce.strip_prefix("n_").is_some_and(|bytes| {
            URL_SAFE_NO_PAD
                .decode(bytes)
                .is_ok_and(|bytes| bytes.len() == 32)
        })
        || run.pin_digest != header.pin_digest
        || header.bytes != challenge.signing_bytes()?
        || challenge.issued_at_ms.0 < 0
        || challenge.issued_at_ms.0.checked_add(TTL_MS) != Some(challenge.expires_at_ms.0)
        || now_ms < challenge.issued_at_ms.0
        || now_ms >= challenge.expires_at_ms.0
    {
        return Err(Error::Challenge);
    }
    if proof == LOCAL_PROOF {
        if store.has_requester_challenge(nonce)? {
            return Err(Error::Challenge);
        }
        check_run(run, authority.trust, authority.revoked, now_ms)?;
    } else {
        if store.challenge(nonce)?.as_deref() != Some(&header.bytes) {
            return Err(Error::Challenge);
        }
        let parsed: Proof = serde_json::from_slice(proof)?;
        if proof != canonical(&parsed)? {
            return Err(Error::Challenge);
        }
        challenge.verify(run, &parsed, authority.trust, authority.revoked, now_ms)?;
    }
    Ok(run.clone())
}

pub(crate) fn is_local_proof(proof: &[u8]) -> bool {
    proof == LOCAL_PROOF
}
