//! Native single-active controller node for AFactory pool orchestration.
//!
//! `af-controller` implements the Revision 33 single-active controller architecture:
//! - Deterministic SQLite WAL control-plane state (Etcd HA explicitly deferred).
//! - Direct isolation from `af-telemetry`, LLM provider runners, `af-sandbox`, `af-connector`,
//!   and async runtime frameworks (`tokio`, `axum`, `hyper`, `tonic`).
//! - Workflow scheduling (`af ant`) is deliberately outside controller scope; the controller
//!   executes submitted jobs and mechanical review-repair continuations only.

pub mod clock;
pub mod elector;
pub mod error;

pub use clock::{ClockSource, SystemClock, TestClock};
pub use elector::{CONTROLLER_LOCK_FILENAME, LeaderElector, LeadershipLease, SingleNodeElector};
pub use error::{ControllerError, Result};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use af_contracts::controller::{
        AttemptMetadataV1, ContinuityBaseline, WORKER_ACK_RESPONSE_V1, WORKER_ATTEMPT_RECEIPT_V1,
        WORKER_ATTEMPT_RPC_RESPONSE_V1, WORKER_FENCE_CONFLICT_V1, WORKER_FENCE_RESPONSE_V1,
        WORKER_HEARTBEAT_V1, WORKER_LEASE_RESPONSE_V1, WorkerAckResponseV1, WorkerAckTarget,
        WorkerAttemptReceiptV1, WorkerAttemptRpcOp, WorkerAttemptRpcResponseV1, WorkerConflictKind,
        WorkerDisposition, WorkerFenceConflictV1, WorkerFenceRequestV1, WorkerFenceResponseV1,
        WorkerFloor, WorkerHeartbeatV1, WorkerIncarnation, WorkerLeaseResponseV1,
        WorkerReclaimAbortRequestV1, WorkerSettleKind, WorkerSettleRequestV1,
        WorkerTerminalOutcome, canonical_dispatch_binding_digest, canonical_spec_digest,
    };
    use ed25519_dalek::{Signature, Signer, SigningKey, Verifier};

    fn hex_encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn hex_decode_64(hex: &str) -> std::result::Result<[u8; 64], &'static str> {
        let raw = hex.strip_prefix("ed25519:").ok_or("missing prefix")?;
        if raw.len() != 128 {
            return Err("bad length");
        }
        let mut out = [0u8; 64];
        for (idx, chunk) in raw.as_bytes().chunks_exact(2).enumerate() {
            let hi = (chunk[0] as char).to_digit(16).ok_or("bad hex")?;
            let lo = (chunk[1] as char).to_digit(16).ok_or("bad hex")?;
            out[idx] = ((hi << 4) | lo) as u8;
        }
        Ok(out)
    }

    fn sign_payload(key: &SigningKey, payload: &[u8]) -> String {
        let sig: Signature = key.sign(payload);
        format!("ed25519:{}", hex_encode(&sig.to_bytes()))
    }

    fn verifier_for(
        vk: ed25519_dalek::VerifyingKey,
    ) -> impl Fn(&[u8], &str) -> std::result::Result<(), &'static str> {
        move |bytes: &[u8], sig_str: &str| {
            let raw = hex_decode_64(sig_str)?;
            let parsed = Signature::from_bytes(&raw);
            vk.verify(bytes, &parsed).map_err(|_| "signature mismatch")
        }
    }

    fn sample_incarnation(journal_seq: u64) -> WorkerIncarnation {
        WorkerIncarnation {
            journal_id: "j-1".into(),
            boot_id: "boot-1".into(),
            boot_seq: 1,
            daemon_seq: 1,
            worker_floor: WorkerFloor {
                cutover_generation: 1,
                controller_epoch: 1,
                state_incarnation: "inc-1".into(),
                fence_seq: 1,
            },
            journal_seq,
        }
    }

    #[test]
    fn worker_heartbeat_ed25519_signature_binds_payload_and_rejects_tampering() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        let wrong_vk = SigningKey::from_bytes(&[8u8; 32]).verifying_key();
        let mut hb = WorkerHeartbeatV1 {
            schema: WORKER_HEARTBEAT_V1.into(),
            incarnation: sample_incarnation(1),
            telemetry_seq: 1,
            oom_kill_count: 0,
            mem_available_bytes: 16 * 1024 * 1024 * 1024,
            free_disk_bytes: 80 * 1024 * 1024 * 1024,
            cpu_count: 8,
            active_attempts: vec![("job-1".into(), "intent-1".into())],
            active_reclaim_lock_id: None,
            signature: format!("ed25519:{}", "00".repeat(64)),
        };
        hb.signature = sign_payload(&sk, &hb.canonical_signing_payload().unwrap());

        hb.verify_signature_with(verifier_for(vk)).expect("valid");
        assert!(hb.verify_signature_with(verifier_for(wrong_vk)).is_err());

        let mut tampered = hb;
        tampered.free_disk_bytes += 1;
        assert!(tampered.verify_signature_with(verifier_for(vk)).is_err());
    }

    #[test]
    fn worker_ack_ed25519_signature_binds_settle_and_reclaim_abort() {
        let sk = SigningKey::from_bytes(&[11u8; 32]);
        let vk = sk.verifying_key();
        let wrong_vk = SigningKey::from_bytes(&[22u8; 32]).verifying_key();
        let prior = sample_incarnation(5);
        let baseline = ContinuityBaseline::from_incarnation(&prior);
        let outcome_digest = format!("sha256:{}", "a".repeat(64));

        let settle_req = WorkerSettleRequestV1 {
            timestamp_utc_ms: 1_700_000_000_000,
            request_nonce: "settle-n1".into(),
            acting_authority: prior.worker_floor.clone(),
            continuity_baseline: baseline.clone(),
            kind: WorkerSettleKind::Attempt,
            claim_generation: 1,
            id: "intent-1".into(),
            outcome_digest: outcome_digest.clone(),
        };
        let mut settle_ack = WorkerAckResponseV1 {
            schema: WORKER_ACK_RESPONSE_V1.into(),
            ok: true,
            already_pruned: false,
            request_digest: settle_req.canonical_request_digest().unwrap(),
            target: WorkerAckTarget::Settle {
                kind: WorkerSettleKind::Attempt,
                claim_generation: 1,
                id: "intent-1".into(),
                outcome_digest,
            },
            mutation_journal_seq: 6,
            incarnation: sample_incarnation(6),
            signature: format!("ed25519:{}", "00".repeat(64)),
        };
        settle_ack.signature = sign_payload(&sk, &settle_ack.canonical_signing_payload().unwrap());
        settle_ack
            .verify_signature_with(verifier_for(vk))
            .expect("valid settle ack");
        assert!(
            settle_ack
                .verify_signature_with(verifier_for(wrong_vk))
                .is_err()
        );
        settle_ack.already_pruned = true;
        assert!(settle_ack.verify_signature_with(verifier_for(vk)).is_err());

        let abort_req = WorkerReclaimAbortRequestV1 {
            timestamp_utc_ms: 1_700_000_001_000,
            request_nonce: "abort-n1".into(),
            acting_authority: prior.worker_floor.clone(),
            continuity_baseline: baseline,
            claim_generation: 1,
            reclaim_id: "rec-1".into(),
        };
        let mut abort_ack = WorkerAckResponseV1 {
            schema: WORKER_ACK_RESPONSE_V1.into(),
            ok: true,
            already_pruned: false,
            request_digest: abort_req.canonical_request_digest().unwrap(),
            target: WorkerAckTarget::ReclaimAbort {
                claim_generation: 1,
                reclaim_id: "rec-1".into(),
            },
            mutation_journal_seq: 7,
            incarnation: sample_incarnation(7),
            signature: format!("ed25519:{}", "00".repeat(64)),
        };
        abort_ack.signature = sign_payload(&sk, &abort_ack.canonical_signing_payload().unwrap());
        abort_ack
            .verify_signature_with(verifier_for(vk))
            .expect("valid reclaim-abort ack");
    }

    #[test]
    fn worker_fence_conflict_lease_and_receipt_ed25519_verification_rejects_tampering() {
        let sk = SigningKey::from_bytes(&[33u8; 32]);
        let vk = sk.verifying_key();
        let placeholder = format!("ed25519:{}", "00".repeat(64));
        let prior = sample_incarnation(5);
        let spec_digest = canonical_spec_digest(&serde_json::json!({"kind": "task"}));
        let binding_digest = canonical_dispatch_binding_digest(&spec_digest, &BTreeMap::new());
        let attempt = AttemptMetadataV1 {
            job_id: "job-1".into(),
            submitter_owner: "owner-1".into(),
            idempotency_key: "key-1".into(),
            attempt_no: 1,
            intent_id: "intent-1".into(),
            spec_digest,
            grant_id: Some("grant-1".into()),
            reserved_tokens: 1_000,
            exclusive: false,
            claim_generation: 1,
            binding_digest,
        };

        let mut receipt = WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt,
            incarnation: sample_incarnation(6),
            lease_id: Some("lease-1".into()),
            lease_boot_seq: Some(1),
            receipt_digest: format!("sha256:{}", "0".repeat(64)),
            observed_tokens: Some(250),
            review_receipt: None,
            signature: placeholder.clone(),
        };
        receipt.receipt_digest = receipt.canonical_content_digest();
        receipt.signature = sign_payload(&sk, &receipt.canonical_signing_payload().unwrap());
        receipt
            .verify_signature_with(verifier_for(vk))
            .expect("valid receipt");

        let mut rpc_resp = WorkerAttemptRpcResponseV1 {
            schema: WORKER_ATTEMPT_RPC_RESPONSE_V1.into(),
            operation: WorkerAttemptRpcOp::Dispatch,
            request_digest: format!("sha256:{}", "b".repeat(64)),
            incarnation: sample_incarnation(6),
            receipt: receipt.clone(),
            signature: placeholder.clone(),
        };
        rpc_resp.signature = sign_payload(&sk, &rpc_resp.canonical_signing_payload().unwrap());
        rpc_resp
            .verify_signature_with(verifier_for(vk))
            .expect("valid rpc response");

        let fence_req = WorkerFenceRequestV1 {
            timestamp_utc_ms: 1_700_000_002_000,
            request_nonce: "fence-n1".into(),
            acting_authority: prior.worker_floor.clone(),
            continuity_baseline: Some(ContinuityBaseline::from_incarnation(&prior)),
        };
        let mut fence_resp = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: fence_req.canonical_request_digest().unwrap(),
            prev_worker_floor: Some(prior.worker_floor.clone()),
            incarnation: sample_incarnation(7),
            active_claims: vec![],
            tombstones: vec![],
            terminal_receipts: vec![receipt],
            reclaims: vec![],
            signature: placeholder.clone(),
        };
        fence_resp.signature = sign_payload(&sk, &fence_resp.canonical_signing_payload().unwrap());
        fence_resp
            .verify_signature_with(verifier_for(vk))
            .expect("valid fence response");
        fence_resp.terminal_receipts[0].observed_tokens = Some(999);
        assert!(fence_resp.verify_signature_with(verifier_for(vk)).is_err());

        let mut conflict = WorkerFenceConflictV1 {
            schema: WORKER_FENCE_CONFLICT_V1.into(),
            request_digest: fence_req.canonical_request_digest().unwrap(),
            conflict_kind: WorkerConflictKind::BootFenceRequired,
            incarnation: sample_incarnation(7),
            signature: placeholder.clone(),
        };
        conflict.signature = sign_payload(&sk, &conflict.canonical_signing_payload().unwrap());
        conflict
            .verify_signature_with(verifier_for(vk))
            .expect("valid conflict");

        let mut lease_resp = WorkerLeaseResponseV1 {
            schema: WORKER_LEASE_RESPONSE_V1.into(),
            request_digest: format!("sha256:{}", "c".repeat(64)),
            job_id: "job-1".into(),
            attempt_no: 1,
            intent_id: "intent-1".into(),
            claim_generation: 1,
            lease_id: "lease-1".into(),
            lease_expires_at_ms: 1_700_000_090_000,
            lease_journal_seq: 6,
            incarnation: sample_incarnation(6),
            signature: placeholder,
        };
        lease_resp.signature = sign_payload(&sk, &lease_resp.canonical_signing_payload().unwrap());
        lease_resp
            .verify_signature_with(verifier_for(vk))
            .expect("valid lease response");
    }
}
