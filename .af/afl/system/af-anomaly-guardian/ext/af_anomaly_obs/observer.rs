//! Deterministic classification of a bounded projection from a read-only mirror.
use af_extension::protocol::{
    AgentMessage, HostMessage, WatchOutcome, WatchReply, WatchUsage, read_frame, write_frame,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fmt::Write as _,
    fs::File,
    io::{self, Read},
};

const SCAN: &str = "@ext/af_anomaly_obs@1.scan@1";
const MIRROR: &str = "/mnt/af-anomaly-telemetry";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    schema: String,
    subject: String,
    evidence_digest: String,
    evidence_bytes: u32,
    merged_fix: bool,
    cooldown_slot: u32,
    detection: Detection,
}

#[derive(Deserialize)]
#[serde(tag = "code", content = "facts", deny_unknown_fields)]
enum Detection {
    A1 {
        evidence_required: bool,
        producer_blocked_by_gate: bool,
        evidence_present: bool,
    },
    A2 {
        same_snapshot: bool,
        open_blocking_finding: bool,
        gate_passed: bool,
    },
    A3 {
        same_contract_version: bool,
        writer_reader_disagree: bool,
    },
    B1 {
        same_inputs: bool,
        same_deterministic_failure: bool,
        failed_retries: u32,
    },
    B2 {
        check_started: bool,
        wall_budget_truncated: bool,
        terminal_check_receipt: bool,
    },
    B3 {
        same_profile: bool,
        prior_preflight_passed: bool,
        environment_failure: bool,
    },
    C1 {
        worker_started: bool,
        resource_limit_receipt: bool,
    },
    C2 {
        run_terminal: bool,
        settlement_grace_elapsed: bool,
        reservation_held: bool,
        usage_known: bool,
    },
    C3 {
        consecutive_over_threshold: u32,
    },
    D1 {
        fix_merged: bool,
        same_finding_reopened: bool,
    },
}

impl Detection {
    fn classify(self) -> (&'static str, bool) {
        match self {
            Self::A1 {
                evidence_required,
                producer_blocked_by_gate,
                evidence_present,
            } => (
                "evaluator_evidence_gap",
                evidence_required && producer_blocked_by_gate && !evidence_present,
            ),
            Self::A2 {
                same_snapshot,
                open_blocking_finding,
                gate_passed,
            } => (
                "finding_gate_mismatch",
                same_snapshot && open_blocking_finding && gate_passed,
            ),
            Self::A3 {
                same_contract_version,
                writer_reader_disagree,
            } => (
                "contract_schema_drift",
                same_contract_version && writer_reader_disagree,
            ),
            Self::B1 {
                same_inputs,
                same_deterministic_failure,
                failed_retries,
            } => (
                "deterministic_double_retry",
                same_inputs && same_deterministic_failure && failed_retries >= 2,
            ),
            Self::B2 {
                check_started,
                wall_budget_truncated,
                terminal_check_receipt,
            } => (
                "check_wall_truncation",
                check_started && wall_budget_truncated && !terminal_check_receipt,
            ),
            Self::B3 {
                same_profile,
                prior_preflight_passed,
                environment_failure,
            } => (
                "preflight_env_regression",
                same_profile && prior_preflight_passed && environment_failure,
            ),
            Self::C1 {
                worker_started,
                resource_limit_receipt,
            } => (
                "worker_resource_exhaustion",
                worker_started && resource_limit_receipt,
            ),
            Self::C2 {
                run_terminal,
                settlement_grace_elapsed,
                reservation_held,
                usage_known,
            } => (
                "token_reservation_leak",
                run_terminal && settlement_grace_elapsed && reservation_held && usage_known,
            ),
            Self::C3 {
                consecutive_over_threshold,
            } => ("queue_poll_degradation", consecutive_over_threshold >= 3),
            Self::D1 {
                fix_merged,
                same_finding_reopened,
            } => (
                "fix_ineffective_reopen",
                fix_merged && same_finding_reopened,
            ),
        }
    }
}

fn classify(observation: Observation) -> Result<Value, &'static str> {
    let digest_valid = observation
        .evidence_digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    if observation.schema != "af-anomaly-observation/1"
        || !digest_valid
        || !(1..=MAX_BYTES).contains(&u64::from(observation.evidence_bytes))
        || !(1..=200).contains(&observation.subject.len())
        || !observation
            .subject
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:/-".contains(&byte))
    {
        return Err("invalid observation identity");
    }
    let (detector, active) = observation.detection.classify();
    let mut fingerprint = String::from("sha256:");
    for byte in Sha256::digest(
        format!(
            "af-anomaly-fingerprint/1\n{detector}\n{}",
            observation.subject
        )
        .as_bytes(),
    ) {
        write!(fingerprint, "{byte:02x}").expect("writing into a String");
    }
    let state = match (active, observation.merged_fix) {
        (true, false) => "active",
        (true, true) => "regressed",
        (false, false) => "quiet",
        (false, true) => "resolved",
    };
    let evidence = format!(
        "artifact:{}@application/json:{}",
        observation.evidence_digest, observation.evidence_bytes
    );
    Ok(json!({
        "fingerprint": fingerprint,
        "detector": detector,
        "evidence": evidence,
        "state": state,
        "cooldown_slot": if state == "quiet" { 0 } else { observation.cooldown_slot },
    }))
}

fn scan(mut source: impl Read) -> Result<Value, Box<dyn Error>> {
    let mut bytes = Vec::new();
    source
        .by_ref()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("observation exceeds size limit".into());
    }
    Ok(classify(serde_json::from_slice(&bytes)?)?)
}

fn exchange(input: &mut dyn Read, output: &mut dyn io::Write) -> Result<(), Box<dyn Error>> {
    let HostMessage::Hello(hello) = read_frame(input)? else {
        return Err("expected observer hello".into());
    };
    hello.protocol.negotiate(&hello.protocol)?;
    write_frame(output, &AgentMessage::Hello(hello))?;
    let HostMessage::Call(call) = read_frame(input)? else {
        return Err("expected observer call".into());
    };
    if call.operation != SCAN
        || call.arguments != json!({})
        || !call.mounts.is_empty()
        || !call.permits.is_empty()
    {
        return Err("unsupported observer call".into());
    }
    let outcome = match File::open(MIRROR).map_err(Into::into).and_then(scan) {
        Ok(value) => WatchOutcome::Completed { value },
        Err(_) => WatchOutcome::ReadFailed {},
    };
    write_frame(
        output,
        &AgentMessage::WatchResult(WatchReply {
            outcome,
            usage: Some(WatchUsage {
                cost_microusd: 0,
                tokens: 0,
            }),
        }),
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    if !std::env::args().skip(1).eq(["--rpc-fd", "0"]) {
        return Err("observer requires a confined RPC worker launch".into());
    }
    exchange(&mut io::stdin().lock(), &mut io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(code: &str, facts: Value) -> Value {
        json!({
            "schema": "af-anomaly-observation/1",
            "subject": "project/check-profile",
            "evidence_digest": format!("sha256:{}", "a".repeat(64)),
            "evidence_bytes": 256,
            "merged_fix": false,
            "cooldown_slot": 42,
            "detection": { "code": code, "facts": facts },
        })
    }

    fn detected(sample: &Value) -> Value {
        scan(sample.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn tier_one_requires_the_receipt_predicates() {
        for (code, name, facts, missing) in [
            (
                "A1",
                "evaluator_evidence_gap",
                json!({"evidence_required":true,"producer_blocked_by_gate":true,"evidence_present":false}),
                "producer_blocked_by_gate",
            ),
            (
                "A2",
                "finding_gate_mismatch",
                json!({"same_snapshot":true,"open_blocking_finding":true,"gate_passed":true}),
                "same_snapshot",
            ),
            (
                "A3",
                "contract_schema_drift",
                json!({"same_contract_version":true,"writer_reader_disagree":true}),
                "same_contract_version",
            ),
            (
                "B1",
                "deterministic_double_retry",
                json!({"same_inputs":true,"same_deterministic_failure":true,"failed_retries":2}),
                "failed_retries",
            ),
            (
                "B2",
                "check_wall_truncation",
                json!({"check_started":true,"wall_budget_truncated":true,"terminal_check_receipt":false}),
                "wall_budget_truncated",
            ),
            (
                "B3",
                "preflight_env_regression",
                json!({"same_profile":true,"prior_preflight_passed":true,"environment_failure":true}),
                "same_profile",
            ),
            (
                "C1",
                "worker_resource_exhaustion",
                json!({"worker_started":true,"resource_limit_receipt":true}),
                "resource_limit_receipt",
            ),
            (
                "C2",
                "token_reservation_leak",
                json!({"run_terminal":true,"settlement_grace_elapsed":true,"reservation_held":true,"usage_known":true}),
                "usage_known",
            ),
            (
                "C3",
                "queue_poll_degradation",
                json!({"consecutive_over_threshold":3}),
                "consecutive_over_threshold",
            ),
            (
                "D1",
                "fix_ineffective_reopen",
                json!({"fix_merged":true,"same_finding_reopened":true}),
                "same_finding_reopened",
            ),
        ] {
            let mut sample = sample(code, facts);
            let hit = detected(&sample);
            assert_eq!(hit["detector"], name);
            assert_eq!(hit["state"], "active");
            let fact = &mut sample["detection"]["facts"][missing];
            *fact = match fact.as_u64() {
                Some(count) => json!(count - 1),
                None => json!(false),
            };
            assert_eq!(detected(&sample)["state"], "quiet", "{code}");
            sample["detection"]["facts"]
                .as_object_mut()
                .unwrap()
                .remove(missing);
            assert!(scan(sample.to_string().as_bytes()).is_err(), "{code}");
        }
    }

    #[test]
    fn observation_identity_survives_new_evidence_and_post_merge_transitions() {
        let mut sample = sample(
            "D1",
            json!({"fix_merged":true,"same_finding_reopened":true}),
        );
        let first = detected(&sample);
        sample["evidence_digest"] = json!(format!("sha256:{}", "b".repeat(64)));
        sample["cooldown_slot"] = json!(43);
        sample["merged_fix"] = json!(true);
        assert_eq!(detected(&sample)["state"], "regressed");
        sample["detection"]["facts"]["same_finding_reopened"] = json!(false);
        let resolved = detected(&sample);
        assert_eq!(resolved["state"], "resolved");
        assert_eq!(resolved["fingerprint"], first["fingerprint"]);
        assert_ne!(resolved["evidence"], first["evidence"]);
        sample["subject"] = json!("another/profile");
        assert_ne!(detected(&sample)["fingerprint"], first["fingerprint"]);
    }

    #[test]
    fn oversized_and_unknown_evidence_fail_closed() {
        assert!(scan(io::repeat(b' ')).is_err());
        let unknown = sample("unknown", json!({}));
        assert!(scan(unknown.to_string().as_bytes()).is_err());
        let mut sample = sample("C3", json!({"consecutive_over_threshold":3,"extra":true}));
        assert!(scan(sample.to_string().as_bytes()).is_err());
        sample["detection"]["facts"]
            .as_object_mut()
            .unwrap()
            .remove("extra");
        sample["evidence_digest"] = json!("unbound");
        assert!(scan(sample.to_string().as_bytes()).is_err());
    }
}
