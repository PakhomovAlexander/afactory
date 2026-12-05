use super::encoding::{Int, canonical, digest, identifier, nonce, principal};
use super::{Error, Proof, Result, VerifiedTrust};
use crate::storage::{RunHeader, Store};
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
    )?;
    Ok(())
}

<<<<<<< b4de0d3e8a65868ea2805e3c5c34796a010e007f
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
    )?;
    Ok(())
}

fn admitted_header(store: &Store, run_id: &str) -> Result<(AuthChallenge, Vec<u8>)> {
=======
pub(crate) fn read_run(store: &Store, run_id: &str, trust: &VerifiedTrust) -> Result<RunContext> {
>>>>>>> fc8831672de10bf4613e32bcae9bc51c768720dd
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
    Ok(admitted_header(store, run_id)?.0.run)
}

pub fn read_run(store: &Store, run_id: &str, trust: &VerifiedTrust) -> Result<RunContext> {
    let (challenge, bytes) = admitted_header(store, run_id)?;
    if challenge.run.trust_digest != trust.digest || challenge.run.trust_serial != trust.serial() {
        return Err(Error::Challenge);
    }
    let proof = store
        .requester_proof(&challenge.nonce, &bytes)?
        .ok_or(Error::Challenge)?;
    if proof == LOCAL_PROOF {
        if challenge.run.started_by != challenge.run.on_behalf_of {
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
