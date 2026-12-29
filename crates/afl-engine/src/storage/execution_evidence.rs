//! Evidence for a local, single-root execution. Only read a service-owned Store.
//! Its journal can establish consistency, not authenticate the writer or adapter.

use super::{Error, FrameKey, Result, Store};
use crate::approval::{
    self, RunContext,
    encoding::{canonical, hash},
};
use crate::execution_receipt::Effect;
use crate::reducer;
use serde_json::Value;

impl Store {
    /// Bind each native launch to its completed consumer and call checkpoint in
    /// one SQLite snapshot. The caller must independently verify the admission,
    /// executable and adapters, expected calls, and terminal outcome before signing.
    pub fn execution_evidence(&self, run_id: &str) -> Result<Vec<Effect>> {
        let tx = self.connection().unchecked_transaction()?;
        let run = self.execution_root(run_id)?;
        // Never let an inner join silently discard an unsupported or partial
        // attempt. Each side has a unique (authority_id, effect_id) primary key.
        let (effects, attempts): (i64, i64) = tx.query_row(
            "SELECT (SELECT count(*) FROM effects WHERE run_id = ?1),
                    (SELECT count(*) FROM operation_attempts WHERE run_id = ?1)",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut evidence = Vec::<Effect>::new();
        {
            let mut query = tx.prepare(
                "SELECT e.frame_key, e.op_id, e.effect_id, e.args_jcs, e.result, c.checkpoint,
                        a.usage_reported
                 FROM effects e
                 JOIN operation_attempts a USING (run_id, authority_id, effect_id)
                 JOIN checkpoints c USING (run_id, frame_key)
                 WHERE e.run_id = ?1 AND e.state = 'completed' AND e.result IS NOT NULL
                   AND e.idem = e.effect_id AND a.launched = 1
                   AND a.remote_target IS NULL AND a.provider_failure_usage IS NULL
                   AND a.watch_dispatched IS NULL
                 ORDER BY e.frame_key",
            )?;
            let mut rows = query.query([run_id])?;
            while let Some(row) = rows.next()? {
                let frame = FrameKey::new(row.get::<_, String>(0)?)?;
                let operation: String = row.get(1)?;
                let id = reducer::operation_effect_id(&run.pin_digest, run_id, &frame, &operation)
                    .map_err(|_| Error::BindingMismatch)?;
                if id != row.get::<_, String>(2)?
                    || evidence.last().is_some_and(|e| e.frame == frame.as_str())
                {
                    return Err(Error::BindingMismatch);
                }
                if frame.as_str().contains("#attempt@")
                    || operation == crate::subrun::SUBRUN_OP_ID
                    || reducer::execution::builtin_review(&operation).is_some()
                    || reducer::execution::builtin_bench(&operation).is_some()
                    || afl_ir::is_remote_mutation(&operation)
                {
                    return Err(Error::Invalid("unsupported execution effect"));
                }
                // The token count starts at the reservation and can settle to zero.
                if operation == "@std/agent@1.run@1" && !row.get::<_, bool>(6)? {
                    return Err(Error::Missing("provider usage"));
                }
                let args: Vec<u8> = row.get(3)?;
                let result: Vec<u8> = row.get(4)?;
                let checkpoint: Vec<u8> = row.get(5)?;
                let bound: Value =
                    serde_json::from_slice(&args).map_err(|_| Error::BindingMismatch)?;
                let value = reducer::read_call_checkpoint(&checkpoint)
                    .map_err(|_| Error::BindingMismatch)?;
                if bound["consumer_frame"] != frame.as_str()
                    || bound["repository"] != run.repository
                    || bound["workflow"] != run.workflow
                    || !bound["business_args"].is_object()
                    || canonical(&bound).map_err(|_| Error::BindingMismatch)? != args
                    || canonical(&value).map_err(|_| Error::BindingMismatch)? != result
                {
                    return Err(Error::BindingMismatch);
                }
                evidence.push(Effect {
                    frame: frame.as_str().to_owned(),
                    operation,
                    request_digest: hash(&args),
                    response_digest: hash(&result),
                });
            }
        }
        if usize::try_from(effects).ok() != Some(evidence.len()) || attempts != effects {
            return Err(Error::Invalid("incomplete native execution evidence"));
        }
        tx.commit()?;
        Ok(evidence)
    }

    fn execution_root(&self, run_id: &str) -> Result<RunContext> {
        let commitment = run_id
            .strip_prefix("run-exec-")
            .ok_or(Error::Invalid("native execution run"))?;
        if !af_contracts::is_digest(&format!("sha256:{commitment}")) {
            return Err(Error::Invalid("native execution commitment"));
        }
        let challenge = approval::recorded_run_challenge(self, run_id)
            .map_err(|_| Error::Invalid("execution challenge"))?;
        let run = challenge.run();
        let admitted = self
            .run_admitted_at_ms(run_id)?
            .ok_or(Error::Missing("execution admission"))?;
        let bytes = challenge
            .signing_bytes()
            .map_err(|_| Error::BindingMismatch)?;
        let proof = self
            .requester_proof(challenge.nonce(), &bytes)?
            .ok_or(Error::Missing("consumed requester challenge"))?;
        if !approval::requester::is_local_proof(&proof) {
            let signed: approval::Proof =
                serde_json::from_slice(&proof).map_err(|_| Error::BindingMismatch)?;
            if signed.signer.is_empty()
                || signed.signature.is_empty()
                || canonical(&signed).map_err(|_| Error::BindingMismatch)? != proof
            {
                return Err(Error::BindingMismatch);
            }
        } else if run.started_by != run.on_behalf_of {
            return Err(Error::BindingMismatch);
        }
        if !(challenge.issued_at_ms()..challenge.expires_at_ms()).contains(&admitted)
            || challenge.issued_at_ms() < 0
            || !af_contracts::is_digest(&run.pin_digest)
            || !af_contracts::is_digest(&run.inputs_digest)
            || !af_contracts::is_digest(&run.trust_digest)
        {
            return Err(Error::BindingMismatch);
        }
        let unsupported: bool = self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM migrations WHERE source_run_id = ?1 OR target_run_id = ?1)
                 OR EXISTS (SELECT 1 FROM paid_key_cow_lineage WHERE run_id = ?1)
                 OR EXISTS (SELECT 1 FROM paid_key_cow_overlay WHERE run_id = ?1)
                 OR EXISTS (SELECT 1 FROM suspend_waits WHERE run_id = ?1)
                 OR EXISTS (SELECT 1 FROM monitor_epochs WHERE run_id = ?1)
                 OR EXISTS (SELECT 1 FROM obligations WHERE run_id = ?1 AND settled = 0)",
            [run_id],
            |row| row.get(0),
        )?;
        if unsupported {
            return Err(Error::Invalid("unsupported execution history"));
        }
        Ok(run.clone())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::approval_fixture::digest;
    use crate::storage::{self, Allowance, AttemptBudget, EffectKey, EffectRequest, RunHeader};
    use serde_json::json;
    use tempfile::TempDir;

    const AGENT: &str = "@std/agent@1.run@1";
    const USAGE: Allowance = Allowance {
        cost_microusd: 0,
        tokens: 42,
    };

    fn admitted(dir: &TempDir) -> (Store, RunContext) {
        let mut store = storage::create_fixture(dir, "evidence.sqlite").unwrap();
        let run = RunContext {
            run_id: format!("run-exec-{}", "a".repeat(64)),
            workflow: "review".into(),
            repository: "local/project".into(),
            pin_digest: digest('1'),
            inputs_digest: digest('2'),
            trust_digest: digest('3'),
            trust_serial: 1,
            on_behalf_of: "principal:owner".into(),
            started_by: "principal:owner".into(),
        };
        let header = RunHeader {
            pin_digest: run.pin_digest.clone(),
            bytes: canonical(&json!({
                "schema": "afl/auth-challenge-preimage@1", "nonce":"test",
                "issued_at_ms": {"$i64":"1"}, "expires_at_ms": {"$i64":"300001"},
                "run": run
            }))
            .unwrap(),
        };
        store.record_challenge("test", &header.bytes).unwrap();
        store
            .start_with_challenge(
                "test",
                &header.bytes,
                &run.run_id,
                &header,
                br#"{"schema":"afl/local-actor-proof@1"}"#,
                2,
            )
            .unwrap();
        (store, run)
    }

    fn reserve(store: &mut Store, run: &RunContext, operation: &str, path: &str) -> EffectRequest {
        let frame = FrameKey::new(format!("fk1:{path}")).unwrap();
        let id =
            reducer::operation_effect_id(&run.pin_digest, &run.run_id, &frame, operation).unwrap();
        let consumer = approval::Consumer {
            op_id: operation.into(),
            frame: frame.clone(),
            args: [(
                "provider".into(),
                approval::Bindable::Identifier("provider".into()),
            )]
            .into(),
            git: None,
            memory_snapshots: vec![],
        };
        let request = EffectRequest {
            key: EffectKey {
                authority_instance_id: "test-provider".into(),
                effect_id: id.clone(),
            },
            frame,
            run_id: run.run_id.clone(),
            idempotency_key: id,
            consumer: (&consumer.binding(run).unwrap()).into(),
        };
        let _ = store
            .reserve_operation(
                &request,
                AttemptBudget {
                    attempt: USAGE,
                    run: Allowance {
                        tokens: 1000,
                        ..USAGE
                    },
                },
            )
            .unwrap();
        request
    }

    fn settle(store: &mut Store, request: &EffectRequest, usage: Option<Allowance>) {
        store
            .complete_operation(request, b"true".to_vec(), usage)
            .unwrap();
        let op: afl_ir::Opcode = serde_json::from_value(json!({
            "path": "review", "op": "call",
            "operands": {"operation": request.consumer.op_id,
                         "result_type": {"kind": "scalar", "value": "Bool"}}
        }))
        .unwrap();
        let checkpoint = reducer::call_checkpoint(&op, json!(true)).unwrap();
        store
            .record_checkpoint(&request.run_id, &request.frame, &checkpoint)
            .unwrap();
    }

    #[test]
    fn snapshot_requires_a_complete_ledger_and_binds_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, run) = admitted(&dir);
        assert!(store.execution_evidence("run-structural").is_err());
        assert!(store.execution_evidence(&run.run_id).unwrap().is_empty());
        let call = reserve(&mut store, &run, AGENT, "review");
        assert!(store.execution_evidence(&run.run_id).is_err());
        assert!(store.claim_operation_launch(&call.key, None).unwrap());
        assert!(store.execution_evidence(&run.run_id).is_err());
        settle(&mut store, &call, Some(USAGE));
        assert_eq!(
            store.execution_evidence(&run.run_id).unwrap(),
            vec![Effect {
                frame: "fk1:review".into(),
                operation: AGENT.into(),
                request_digest: hash(&call.consumer.args_jcs),
                response_digest: hash(b"true"),
            }]
        );
        let partial = reserve(&mut store, &run, AGENT, "second");
        assert!(store.claim_operation_launch(&partial.key, None).unwrap());
        store
            .record_reconciliation(&partial, &storage::EffectState::Ambiguous)
            .unwrap();
        assert!(store.execution_evidence(&run.run_id).is_err());
    }

    #[test]
    fn provider_evidence_distinguishes_reported_zero_from_missing_usage() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, run) = admitted(&dir);
        let zero = reserve(&mut store, &run, AGENT, "zero");
        assert!(store.claim_operation_launch(&zero.key, None).unwrap());
        settle(&mut store, &zero, Some(Allowance { tokens: 0, ..USAGE }));
        let evidence = store.execution_evidence(&run.run_id).unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].frame, "fk1:zero");

        let missing = reserve(&mut store, &run, AGENT, "missing");
        assert!(store.claim_operation_launch(&missing.key, None).unwrap());
        settle(&mut store, &missing, None);
        assert!(matches!(
            store.execution_evidence(&run.run_id),
            Err(Error::Missing("provider usage"))
        ));
    }

    #[test]
    fn rejects_omitted_launch_proof_and_mismatched_records() {
        for mutation in [
            "DELETE FROM operation_attempts",
            "UPDATE operation_attempts SET usage_reported=0, launched=0",
            "UPDATE operation_attempts SET usage_reported=0",
            "UPDATE operation_attempts SET remote_target=x'01'",
            "UPDATE operation_attempts SET provider_failure_usage='{}'",
            "UPDATE operation_attempts SET run_id='other'",
            "UPDATE effects SET result=cast('false' as blob)",
            "UPDATE effects SET args_jcs=cast('{}' as blob)",
            "UPDATE effects SET op_id='another-operation'",
            "UPDATE effects SET idem='another-id'",
            "DELETE FROM checkpoints",
            "DELETE FROM requester_challenges",
            "UPDATE requester_challenges SET proof=cast('{}' as blob)",
            "UPDATE runs SET admitted_at_ms=300001",
            "INSERT INTO migrations VALUES ('move','other',
             (SELECT run_id FROM runs WHERE run_id <> 'other'),
             'old','new','step','owner',1,'committed',NULL,1,1,1)",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut store, run) = admitted(&dir);
            let call = reserve(&mut store, &run, AGENT, "review");
            assert!(store.claim_operation_launch(&call.key, None).unwrap());
            settle(&mut store, &call, Some(USAGE));
            let header = store.run(&run.run_id).unwrap().unwrap();
            store.record_run("other", &header).unwrap();
            store.connection().execute(mutation, []).unwrap();
            assert!(store.execution_evidence(&run.run_id).is_err(), "{mutation}");
        }
    }

    #[test]
    fn does_not_attest_derived_calls_subruns_or_retries() {
        for (op, path) in [
            ("@af/review@1.evaluate_gate@1", "gate"),
            (crate::subrun::SUBRUN_OP_ID, "child"),
            (AGENT, "review#attempt@1"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut store, run) = admitted(&dir);
            let call = reserve(&mut store, &run, op, path);
            assert!(store.claim_operation_launch(&call.key, None).unwrap());
            settle(&mut store, &call, Some(USAGE));
            assert!(store.execution_evidence(&run.run_id).is_err(), "{path}");
        }
    }
}
