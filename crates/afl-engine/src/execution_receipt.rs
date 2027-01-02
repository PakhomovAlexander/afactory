//! Portable evidence of a successful, admitted AFL execution.
//!
//! The managed runner owns the execution journal. The isolated issuer owns
//! the signing key. Consumers supply the expected job, trusted issuer key and
//! current time. A receipt grants no permission to start or repeat a run.

use crate::approval::encoding::{canonical, hash};
use af_contracts::{hex, is_digest};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_RESULT_BYTES: usize = 16 * 1024 * 1024;
const MAX_EFFECTS: usize = 4096;
const PAYLOAD_TYPE: &str = "application/vnd.in-toto+json";
const STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";
const PREDICATE_TYPE: &str = "urn:afactory:afl:execution:v1";
const RECEIPT_SCHEMA: &str = "afl/execution-receipt@1";

/// Immutable, externally provisioned admission. Each challenge identifies a
/// single authorized invocation. The host atomically claims it before starting.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub schema: String,
    pub job_id: String,
    pub entrypoint: String,
    pub challenge: String,
    pub runner: String,
    pub repository: String,
    pub pin_digest: String,
    pub source_digest: String,
    pub closure_digest: String,
    pub ir_digest: String,
    pub inputs_digest: String,
    pub policy_digest: String,
    pub expires_at_ms: i64,
    /// A mandatory, exact set. An empty set requires zero effects.
    pub required_effects: Vec<Requirement>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub frame: String,
    pub operation: String,
    pub request_digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Effect {
    pub frame: String,
    pub operation: String,
    pub request_digest: String,
    pub response_digest: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidJob,
    ExpiredJob,
    InvalidReceipt,
    InvalidSignature,
    NotLive,
    SubjectMismatch,
    InvalidTime,
    SizeLimit,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for Error {}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidJob => "E_INVALID_ADMISSION",
            Self::ExpiredJob => "E_ADMISSION_EXPIRED",
            Self::InvalidReceipt | Self::InvalidSignature => "E_INVALID_EXECUTION_PROOF",
            Self::NotLive => "E_NOT_LIVE",
            Self::SubjectMismatch => "E_SUBJECT_MISMATCH",
            Self::InvalidTime => "E_INVALID_TIME",
            Self::SizeLimit => "E_SIZE_LIMIT",
        }
    }
}

fn identifier(s: &str, punctuation: &[u8]) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
}

fn printable(s: &str, max: usize) -> bool {
    s.len() <= max && !s.trim().is_empty() && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

// Frame identity is unique, including across parallel lanes and iterations.
// Ignore scheduling order but never collapse a second call to the same frame.
fn index<'a>(
    entries: impl ExactSizeIterator<Item = (&'a str, &'a str, &'a str)>,
) -> Option<BTreeMap<&'a str, (&'a str, &'a str)>> {
    if entries.len() > MAX_EFFECTS {
        return None;
    }
    let mut frames = BTreeMap::new();
    for (frame, operation, request) in entries {
        if !frame
            .strip_prefix("fk1:")
            .is_some_and(|s| printable(s, 1020))
            || !printable(operation, 256)
            || !is_digest(request)
            || frames.insert(frame, (operation, request)).is_some()
        {
            return None;
        }
    }
    Some(frames)
}

impl Job {
    pub fn validate(&self, now_ms: i64) -> Result<(), Error> {
        if self.schema != "afl/execution-job@1"
            || !identifier(&self.job_id, b"_-")
            || !identifier(&self.entrypoint, b"_-")
            || !identifier(&self.runner, b"_.-")
            || !printable(&self.repository, 512)
            || ![
                &self.challenge,
                &self.pin_digest,
                &self.source_digest,
                &self.closure_digest,
                &self.ir_digest,
                &self.inputs_digest,
                &self.policy_digest,
            ]
            .into_iter()
            .all(|d| is_digest(d))
            || !(1..=9_007_199_254_740_991).contains(&self.expires_at_ms)
            || self.requirements().is_none()
        {
            return Err(Error::InvalidJob);
        }
        if now_ms <= 0 {
            return Err(Error::InvalidTime);
        }
        if now_ms >= self.expires_at_ms {
            return Err(Error::ExpiredJob);
        }
        Ok(())
    }

    fn requirements(&self) -> Option<BTreeMap<&str, (&str, &str)>> {
        index(self.required_effects.iter().map(|r| {
            (
                r.frame.as_str(),
                r.operation.as_str(),
                r.request_digest.as_str(),
            )
        }))
    }
}

/// Closed in-toto Statement v1 profile. Exactly one subject carries the
/// result digest, with the algorithm in the map key and raw hex in its value.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Statement {
    #[serde(rename = "_type")]
    statement_type: String,
    subject: [Subject; 1],
    #[serde(rename = "predicateType")]
    predicate_type: String,
    predicate: Receipt,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Subject {
    name: String,
    digest: ResultDigest,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ResultDigest {
    sha256: String,
}

fn result_subject(result: &[u8]) -> Subject {
    Subject {
        name: "result".into(),
        digest: ResultDigest {
            sha256: hex::encode(&Sha256::digest(result)),
        },
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: String,
    mode: String,
    status: String,
    job: Job,
    run_id: String,
    effects: Vec<Effect>,
    issued_at_ms: i64,
}

impl Receipt {
    fn check_effects(&self) -> Result<bool, Error> {
        let observed = index(self.effects.iter().map(|e| {
            (
                e.frame.as_str(),
                e.operation.as_str(),
                e.request_digest.as_str(),
            )
        }))
        .ok_or(Error::InvalidReceipt)?;
        if !self
            .run_id
            .strip_prefix("run-")
            .is_some_and(|s| identifier(s, b"_.-"))
            || self.effects.iter().any(|e| !is_digest(&e.response_digest))
        {
            return Err(Error::InvalidReceipt);
        }
        Ok(Some(observed) == self.job.requirements())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(rename = "payloadType")]
    payload_type: String,
    payload: String,
    signatures: [Detached; 1],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Detached {
    keyid: String,
    sig: String,
}

// DSSE v1 pre-authentication encoding uses byte lengths and unencoded payload.
fn pae(payload: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "DSSEv1 {} {PAYLOAD_TYPE} {} ",
        PAYLOAD_TYPE.len(),
        payload.len()
    )
    .into_bytes();
    bytes.extend_from_slice(payload);
    bytes
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    canonical(value).map_err(|_| Error::InvalidReceipt)
}

fn envelope(
    payload: &[u8],
    key: &VerifyingKey,
    signature: &[u8; ed25519_dalek::SIGNATURE_LENGTH],
) -> Result<Vec<u8>, Error> {
    let bundle = encode(&Envelope {
        payload_type: PAYLOAD_TYPE.into(),
        payload: STANDARD.encode(payload),
        signatures: [Detached {
            keyid: hash(key.as_bytes()),
            sig: STANDARD.encode(signature),
        }],
    })?;
    if bundle.len() > MAX_BUNDLE_BYTES {
        return Err(Error::SizeLimit);
    }
    Ok(bundle)
}

fn sign(statement: &Statement, key: &SigningKey) -> Result<Vec<u8>, Error> {
    let payload = encode(statement)?;
    let signature = key.sign(&pae(&payload));
    envelope(&payload, &key.verifying_key(), &signature.to_bytes())
}

fn statement(
    job: &Job,
    run_id: &str,
    effects: Vec<Effect>,
    result: &[u8],
    now_ms: i64,
) -> Result<Statement, Error> {
    job.validate(now_ms)?;
    if result.len() > MAX_RESULT_BYTES {
        return Err(Error::SizeLimit);
    }
    let receipt = Receipt {
        schema: RECEIPT_SCHEMA.into(),
        mode: "live".into(),
        status: "succeeded".into(),
        job: job.clone(),
        run_id: run_id.into(),
        effects,
        issued_at_ms: now_ms,
    };
    receipt.check_effects()?;
    Ok(Statement {
        statement_type: STATEMENT_TYPE.into(),
        subject: [result_subject(result)],
        predicate_type: PREDICATE_TYPE.into(),
        predicate: receipt,
    })
}

// The key ID and Ed25519 signature have fixed encoded lengths and base64
// needs no JSON escaping. Only the issuer ever signs the real statement.
fn bundle_size(payload_len: usize, key: &VerifyingKey) -> Result<usize, Error> {
    let overhead = envelope(&[], key, &[0; ed25519_dalek::SIGNATURE_LENGTH])?.len();
    base64::encoded_len(payload_len, true)
        .and_then(|size| size.checked_add(overhead))
        .ok_or(Error::SizeLimit)
}

/// Check the committed observation before publishing a manifest. Allow room
/// for any issue time during the remaining grant.
pub fn check_issuable(
    job: &Job,
    run_id: &str,
    effects: Vec<Effect>,
    result: &[u8],
    key: &VerifyingKey,
) -> Result<(), Error> {
    let latest = job.expires_at_ms.checked_sub(1).ok_or(Error::InvalidJob)?;
    let payload = encode(&statement(job, run_id, effects, result, latest)?)?;
    if bundle_size(payload.len(), key)? > MAX_BUNDLE_BYTES {
        return Err(Error::SizeLimit);
    }
    Ok(())
}

/// Called only by the isolated issuer after a committed live success. Effects
/// are observations from that run's journal, never supplied by the client.
/// Sign what ran even if the observations fail the consumer's requirements.
pub fn issue(
    job: &Job,
    run_id: &str,
    effects: Vec<Effect>,
    result: &[u8],
    now_ms: i64,
    key: &SigningKey,
) -> Result<Vec<u8>, Error> {
    sign(&statement(job, run_id, effects, result, now_ms)?, key)
}

/// A valid signature and exact subject establish execution provenance.
/// Acceptance additionally requires checking the observed operation set.
#[derive(Debug)]
#[must_use]
pub struct VerifiedExecution {
    run_id: String,
    issued_at_ms: i64,
    requirements_met: bool,
    effects: Vec<Effect>,
}

impl VerifiedExecution {
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn issued_at_ms(&self) -> i64 {
        self.issued_at_ms
    }

    pub fn requirements_met(&self) -> bool {
        self.requirements_met
    }

    /// The issuer's exact observation sequence, including response commitments.
    pub fn effects(&self) -> &[Effect] {
        &self.effects
    }
}

/// Verify an exact result without the runner's Store. The caller must pin the
/// key independently and check that the job is still authorized for this use.
pub fn verify(
    job: &Job,
    bundle: &[u8],
    result: &[u8],
    now_ms: i64,
    key: &VerifyingKey,
) -> Result<VerifiedExecution, Error> {
    job.validate(now_ms)?;
    if bundle.len() > MAX_BUNDLE_BYTES || result.len() > MAX_RESULT_BYTES {
        return Err(Error::SizeLimit);
    }
    let envelope: Envelope = serde_json::from_slice(bundle).map_err(|_| Error::InvalidReceipt)?;
    if envelope.payload_type != PAYLOAD_TYPE || encode(&envelope)? != bundle.trim_ascii_end() {
        return Err(Error::InvalidReceipt);
    }
    let [detached] = envelope.signatures;
    if detached.keyid != hash(key.as_bytes()) {
        return Err(Error::InvalidSignature);
    }
    let payload = STANDARD
        .decode(envelope.payload)
        .map_err(|_| Error::InvalidReceipt)?;
    let raw = STANDARD
        .decode(detached.sig)
        .map_err(|_| Error::InvalidSignature)?;
    let signature = Signature::from_slice(&raw).map_err(|_| Error::InvalidSignature)?;
    key.verify_strict(&pae(&payload), &signature)
        .map_err(|_| Error::InvalidSignature)?;
    let statement: Statement =
        serde_json::from_slice(&payload).map_err(|_| Error::InvalidReceipt)?;
    if statement.statement_type != STATEMENT_TYPE
        || statement.predicate_type != PREDICATE_TYPE
        || statement.predicate.schema != RECEIPT_SCHEMA
        || encode(&statement)? != payload
    {
        return Err(Error::InvalidReceipt);
    }
    let receipt = statement.predicate;
    if receipt.mode != "live" || receipt.status != "succeeded" {
        return Err(Error::NotLive);
    }
    if receipt.job != *job || statement.subject != [result_subject(result)] {
        return Err(Error::SubjectMismatch);
    }
    if !(1..=now_ms).contains(&receipt.issued_at_ms) {
        return Err(Error::InvalidTime);
    }
    let requirements_met = receipt.check_effects()?;
    Ok(VerifiedExecution {
        run_id: receipt.run_id,
        issued_at_ms: receipt.issued_at_ms,
        requirements_met,
        effects: receipt.effects,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval_fixture::{NOW, REPO};

    const RUN: &str = "run-exec-123";
    const RESULT: &[u8] = br#"{"decision":"hold"}"#;

    fn fixture() -> (Job, Vec<Effect>, SigningKey) {
        let required_effects: Vec<_> = ["fk1:left", "fk1:right"]
            .into_iter()
            .map(|frame| Requirement {
                frame: frame.into(),
                operation: "agent.run".into(),
                request_digest: hash(frame.as_bytes()),
            })
            .collect();
        let effects = required_effects
            .iter()
            .rev()
            .map(|r| Effect {
                frame: r.frame.clone(),
                operation: r.operation.clone(),
                request_digest: r.request_digest.clone(),
                response_digest: hash(b"private response"),
            })
            .collect();
        let job = Job {
            schema: "afl/execution-job@1".into(),
            job_id: "review-1".into(),
            entrypoint: "review".into(),
            challenge: hash(b"challenge"),
            runner: "runner.example".into(),
            repository: REPO.into(),
            pin_digest: hash(b"pin"),
            source_digest: hash(b"source"),
            closure_digest: hash(b"closure"),
            ir_digest: hash(b"ir"),
            inputs_digest: hash(b"inputs"),
            policy_digest: hash(b"policy"),
            expires_at_ms: NOW + 1000,
            required_effects,
        };
        // Fixed test vector shared with tests/approval/fixture.rs.
        (job, effects, SigningKey::from_bytes(&[1; 32]))
    }

    #[test]
    fn manifest_preflight_accounts_for_the_final_encoded_envelope() {
        let (job, mut effects, key) = fixture();
        let public = key.verifying_key();
        check_issuable(&job, RUN, effects.clone(), RESULT, &public).unwrap();
        let latest = job.expires_at_ms - 1;
        let observation = statement(&job, RUN, effects.clone(), RESULT, latest).unwrap();
        let actual = sign(&observation, &key).unwrap();
        assert_eq!(
            bundle_size(encode(&observation).unwrap().len(), &public),
            Ok(actual.len())
        );
        assert!(bundle_size(MAX_BUNDLE_BYTES * 3 / 4, &public).unwrap() > MAX_BUNDLE_BYTES);
        effects[0].frame = "bad".into();
        assert_eq!(
            check_issuable(&job, RUN, effects, RESULT, &public),
            Err(Error::InvalidReceipt)
        );
    }

    #[test]
    fn committed_effects_verify_independent_of_completion_order() {
        let (job, effects, key) = fixture();
        let bundle = issue(&job, RUN, effects.clone(), RESULT, NOW, &key).unwrap();
        let verified = verify(&job, &bundle, RESULT, NOW + 1, &key.verifying_key()).unwrap();
        assert!(verified.requirements_met());
        assert_eq!(verified.effects(), effects);
        assert_eq!(verified.run_id(), RUN);
        assert_eq!(verified.issued_at_ms(), NOW);
        let envelope: Envelope = serde_json::from_slice(&bundle).unwrap();
        let payload = String::from_utf8(STANDARD.decode(envelope.payload).unwrap()).unwrap();
        assert!(!payload.contains("private response") && !payload.contains("hold"));
        assert_eq!(pae(b"abc"), b"DSSEv1 28 application/vnd.in-toto+json 3 abc");
    }

    #[test]
    fn in_toto_v1_wire_binds_one_named_result_and_the_exact_execution_predicate() {
        use serde_json::{Value, json};
        let (job, effects, key) = fixture();
        let bundle = issue(&job, RUN, effects.clone(), RESULT, NOW, &key).unwrap();
        let envelope: Value = serde_json::from_slice(&bundle).unwrap();
        assert_eq!(envelope["payloadType"], "application/vnd.in-toto+json");
        let payload = STANDARD
            .decode(envelope["payload"].as_str().unwrap())
            .unwrap();
        let statement: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            statement,
            json!({
                "_type": "https://in-toto.io/Statement/v1",
                "subject": [{"name": "result", "digest": {"sha256": hash(RESULT).strip_prefix("sha256:").unwrap()}}],
                "predicateType": "urn:afactory:afl:execution:v1",
                "predicate": {
                    "schema": "afl/execution-receipt@1",
                    "mode": "live",
                    "status": "succeeded",
                    "job": job,
                    "run_id": RUN,
                    "effects": effects,
                    "issued_at_ms": NOW,
                }
            })
        );
        // Even a valid signature cannot widen this statement profile.
        let check = |value: &Value| {
            let data = encode(value).unwrap();
            let mut altered = envelope.clone();
            altered["payload"] = json!(STANDARD.encode(&data));
            altered["signatures"][0]["sig"] =
                json!(STANDARD.encode(key.sign(&pae(&data)).to_bytes()));
            verify(
                &job,
                &encode(&altered).unwrap(),
                RESULT,
                NOW,
                &key.verifying_key(),
            )
            .unwrap_err()
        };
        for field in ["_type", "predicateType"] {
            let mut changed = statement.clone();
            changed[field] = json!("urn:other");
            assert_eq!(check(&changed), Error::InvalidReceipt);
        }
        let mut changed = statement.clone();
        changed["subject"][0]["name"] = json!("unrelated");
        assert_eq!(check(&changed), Error::SubjectMismatch);
        for subjects in [
            json!([]),
            json!([statement["subject"][0], statement["subject"][0]]),
        ] {
            let mut changed = statement.clone();
            changed["subject"] = subjects;
            assert_eq!(check(&changed), Error::InvalidReceipt);
        }
        let mut changed = statement;
        changed["subject"][0]["digest"]["other"] = json!("extra");
        assert_eq!(check(&changed), Error::InvalidReceipt);
    }

    #[test]
    fn exact_effects_required_even_for_authenticated_success() {
        let (mut job, effects, key) = fixture();
        let met = |job: &Job, effects| {
            let bundle = issue(job, RUN, effects, RESULT, NOW, &key).unwrap();
            verify(job, &bundle, RESULT, NOW, &key.verifying_key())
                .unwrap()
                .requirements_met()
        };
        let mut changed = effects.clone();
        changed[0].request_digest = hash(b"different input");
        assert!(!met(&job, changed));
        let mut changed = effects.clone();
        changed[1].operation = "other".into();
        assert!(!met(&job, changed));
        assert!(!met(&job, vec![effects[0].clone()]));
        job.required_effects.clear();
        assert!(!met(&job, effects));
        assert!(met(&job, vec![]));
    }

    #[test]
    fn duplicate_frames_and_invalid_job_are_refused_before_signing() {
        let (mut job, mut effects, key) = fixture();
        effects.push(effects[0].clone());
        assert_eq!(
            issue(&job, RUN, effects, RESULT, NOW, &key),
            Err(Error::InvalidReceipt)
        );
        job.required_effects.push(job.required_effects[0].clone());
        assert_eq!(job.validate(NOW), Err(Error::InvalidJob));
        job.required_effects.clear();
        job.job_id = "../other".into();
        assert_eq!(job.validate(NOW), Err(Error::InvalidJob));
        job.job_id = "valid".into();
        job.challenge = "unsigned".into();
        assert_eq!(job.validate(NOW), Err(Error::InvalidJob));
    }

    #[test]
    fn trust_subject_exact_bytes_and_live_window_come_from_consumer() {
        let (mut job, effects, key) = fixture();
        let bundle = issue(&job, RUN, effects, RESULT, NOW, &key).unwrap();
        let public = key.verifying_key();
        let check = |job: &Job, result: &[u8], now, key: &VerifyingKey| {
            verify(job, &bundle, result, now, key).unwrap_err()
        };
        let other = SigningKey::from_bytes(&[2; 32]).verifying_key();
        assert_eq!(check(&job, RESULT, NOW, &other), Error::InvalidSignature);
        assert_eq!(check(&job, RESULT, NOW - 1, &public), Error::InvalidTime);
        assert_eq!(
            check(&job, RESULT, job.expires_at_ms, &public),
            Error::ExpiredJob
        );
        assert_eq!(
            check(&job, br#"{ "decision":"hold"}"#, NOW, &public),
            Error::SubjectMismatch
        );
        let mut changed = job.clone();
        changed.ir_digest = hash(b"another program");
        assert_eq!(
            check(&changed, RESULT, NOW, &public),
            Error::SubjectMismatch
        );
        job.challenge = hash(b"second run");
        assert_eq!(check(&job, RESULT, NOW, &public), Error::SubjectMismatch);
    }

    #[test]
    fn modified_signatures_other_domains_and_signed_simulations_never_qualify() {
        let (job, effects, key) = fixture();
        let bundle = issue(&job, RUN, effects, RESULT, NOW, &key).unwrap();
        let check =
            |bytes: &[u8]| verify(&job, bytes, RESULT, NOW, &key.verifying_key()).unwrap_err();
        let mut envelope: Envelope = serde_json::from_slice(&bundle).unwrap();
        let payload = STANDARD.decode(&envelope.payload).unwrap();
        assert_eq!(check(&payload), Error::InvalidReceipt);
        envelope.signatures[0].sig = STANDARD.encode(key.sign(&payload).to_bytes());
        assert_eq!(check(&encode(&envelope).unwrap()), Error::InvalidSignature);
        envelope.payload_type = "application/json".into();
        assert_eq!(check(&encode(&envelope).unwrap()), Error::InvalidReceipt);
        let mut statement: Statement = serde_json::from_slice(&payload).unwrap();
        for mode in ["simulation", "replay"] {
            statement.predicate.mode = mode.into();
            assert_eq!(check(&sign(&statement, &key).unwrap()), Error::NotLive);
        }
        statement.predicate.mode = "live".into();
        statement.predicate.status = "cancelled".into();
        assert_eq!(check(&sign(&statement, &key).unwrap()), Error::NotLive);
    }
}
