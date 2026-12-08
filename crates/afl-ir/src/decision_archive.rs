//! Read-only verification of detached decision signatures under their original Pin.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{binding::canonical, digest, trust::VerifiedTrust};

#[derive(Deserialize)]
#[serde(tag = "schema", deny_unknown_fields)]
enum OriginalPin {
    #[serde(rename = "afl/offline-decision-pin@1")]
    Offline {
        decision_schema: DecisionSchema,
        source_digest: String,
        ir_digest: String,
        compiler: String,
        optimizer: String,
        closure_digest: String,
        policy_digest: String,
        trust_digest: String,
        trust_serial: i64,
        env_digest: String,
    },
    #[serde(rename = "afl/pin@1")]
    Public {
        source: String,
        env: String,
        trust: String,
        policy: String,
        source_digest: String,
        ir_digest: String,
        closure_digest: String,
        environment_digest: String,
        trust_digest: String,
        trust_document_digest: String,
        policy_digest: String,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
enum DecisionSchema {
    #[serde(rename = "afl/signed-decision@2")]
    V2,
    #[serde(rename = "afl/signed-decision@3")]
    V3,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Decision<A> {
    schema: DecisionSchema,
    pin_digest: String,
    run_id: String,
    frame_key: String,
    decide_step_id: String,
    nonce: String,
    expires_at_ms: WireInt,
    authority: A,
    authorized_choices: Vec<String>,
    choice: String,
    prompt_digest: String,
    consumer_binding: ConsumerBinding,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireInt {
    #[serde(rename = "$i64", deserialize_with = "decimal_i64")]
    decimal: String,
}

fn decimal_i64<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    if value
        .parse::<i64>()
        .is_ok_and(|number| number.to_string() == value)
    {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            "expected canonical signed decimal integer",
        ))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConsumerBinding {
    op_id: String,
    args_jcs: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuthorityV2 {
    group: String,
    role: String,
    quorum_k: WireInt,
    exclude_principals_digest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuthorityV3 {
    quorum: Quorum,
    require_groups: Vec<String>,
    all_of_groups: Vec<String>,
    exclude_principals_digest: String,
    allow_self_approval: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Quorum {
    group: String,
    k: WireInt,
}

/// Verify one detached signature on the original canonical decision bytes.
/// The caller supplies the original Pin digest from independent archive custody
/// and the authenticated trust snapshot for that Pin. This verifies an archived
/// signature for inspection and does not issue a consumable approval receipt.
pub fn verify_signature(
    trust: &VerifiedTrust,
    expected_pin_digest: &str,
    original_pin: &[u8],
    original_decision: &[u8],
    signer: &str,
    signature: &str,
) -> Result<(), String> {
    if digest(original_pin) != expected_pin_digest {
        return Err("original decision Pin digest mismatch".into());
    }
    let pin: OriginalPin = serde_json::from_slice(original_pin)
        .map_err(|error| format!("invalid original decision Pin: {error}"))?;
    let decision_schema = match pin {
        OriginalPin::Offline {
            decision_schema,
            source_digest,
            ir_digest,
            compiler,
            optimizer,
            closure_digest,
            policy_digest,
            trust_digest,
            trust_serial,
            env_digest,
        } => {
            check_pin_identities(
                &[&compiler, &optimizer],
                &[
                    &source_digest,
                    &ir_digest,
                    &closure_digest,
                    &policy_digest,
                    &trust_digest,
                    &env_digest,
                ],
            )?;
            trust.check_archive_identity(&trust_digest, trust_serial)?;
            decision_schema
        }
        OriginalPin::Public {
            source,
            env,
            trust: trust_path,
            policy,
            source_digest,
            ir_digest,
            closure_digest,
            environment_digest,
            trust_digest,
            trust_document_digest,
            policy_digest,
        } => {
            check_pin_identities(
                &[&source, &env, &trust_path, &policy],
                &[
                    &source_digest,
                    &ir_digest,
                    &closure_digest,
                    &environment_digest,
                    &trust_digest,
                    &trust_document_digest,
                    &policy_digest,
                ],
            )?;
            trust.check_public_archive_identity(&trust_digest, &trust_document_digest)?;
            // The public lifecycle signs v3. Its Pin does not carry a separate
            // decision version, and untrusted decision bytes cannot select one.
            DecisionSchema::V3
        }
    };
    match decision_schema {
        DecisionSchema::V2 => {
            check_wire::<AuthorityV2>(original_decision, decision_schema, expected_pin_digest)
        }
        DecisionSchema::V3 => {
            check_wire::<AuthorityV3>(original_decision, decision_schema, expected_pin_digest)
        }
    }?;
    trust.verify_decision_signature(signer, signature, original_decision)
}

fn check_pin_identities(names: &[&str], digests: &[&str]) -> Result<(), String> {
    if names.iter().any(|name| name.is_empty())
        || !digests.iter().all(|digest| {
            digest.strip_prefix("sha256:").is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        })
    {
        return Err("invalid original decision Pin identities".into());
    }
    Ok(())
}

fn check_wire<A: DeserializeOwned + Serialize>(
    bytes: &[u8],
    decision_schema: DecisionSchema,
    digest: &str,
) -> Result<(), String> {
    let wire: Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid archived decision: {error}"))?;
    let schema = serde_json::from_value::<DecisionSchema>(wire["schema"].clone())
        .map_err(|_| "invalid archived decision schema")?;
    if schema != decision_schema {
        return Err("archived decision version differs from original Pin".into());
    }
    let wire: Decision<A> = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid archived decision: {error}"))?;
    if wire.pin_digest != digest {
        return Err("archived decision refers to a different Pin".into());
    }
    let args: Value = serde_json::from_str(&wire.consumer_binding.args_jcs)
        .map_err(|_| "invalid archived decision arguments")?;
    if !args.is_object() || canonical(&args)? != wire.consumer_binding.args_jcs {
        return Err("archived decision arguments are not canonical".into());
    }
    if canonical(&serde_json::to_value(wire).map_err(|error| error.to_string())?)?.as_bytes()
        != bytes
    {
        return Err("archived decision bytes are not canonical".into());
    }
    Ok(())
}
