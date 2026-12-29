//! Reducer execution of `memory` declarations and `@std/memory@1.*` operations.

use serde_json::{Value, json};

use super::{Control, Error, Journal, Reducer, Result, State, Step, string};
use crate::{
    approval::encoding::canonical,
    storage::{BarrierEventAppend, BarrierKvPut, CasPutRequest, EventLogAppend, MemoryScopeKey},
};

impl Reducer<'_> {
    pub(super) fn memory_decl(
        &self,
        args: &Value,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let Some(journal) = journal.as_mut() else {
            return Err(Error::Invalid("memory declaration requires a run journal"));
        };
        let name = string(&args["name"])?;
        let scope = &args["scope"];
        let scope_key = match string(&scope["kind"])? {
            "run" => MemoryScopeKey::for_run(journal.run_id)?,
            "entity" => {
                let key_val = self.eval(&scope["key"], state)?;
                let jcs = canonical(&key_val).map_err(|_| Error::Invalid("entity scope key"))?;
                let tenant_val = self.eval(&scope["tenant"], state)?;
                let tenant =
                    tenant_val
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or(Error::Invalid(
                            "entity-scoped memory requires non-empty policy.org_ns tenant identity",
                        ))?;
                MemoryScopeKey::for_entity(tenant, &jcs)?
            }
            _ => return Err(Error::Invalid("memory scope kind")),
        };
        let contract = json!({
            "kind": args["kind"],
            "key_type": args["key_type"],
            "value_type": args["value_type"],
            "min_trust": args["min_trust"],
        });
        let contract_jcs = canonical(&contract).map_err(|_| Error::Invalid("memory contract"))?;
        journal
            .store
            .with(|store| store.bind_memory_contract(&scope_key, name, &contract_jcs))?;
        Ok(Control::Bind(json!({
            "name": name,
            "scope_key": scope_key.as_str(),
        })))
    }

    pub(super) fn memory_op(
        &self,
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let Some(journal) = journal.as_mut() else {
            return Err(Error::Invalid("memory operation requires a run journal"));
        };
        let operation = string(&step.operands["operation"])?;
        let memory_path = string(&step.operands["memory"])?;
        let binding = state
            .values
            .get(memory_path)
            .ok_or_else(|| Error::Reference(memory_path.into()))?;
        let memory_name = string(&binding["name"])?.to_owned();
        let scope = MemoryScopeKey::parse(string(&binding["scope_key"])?)?;
        let args = &step.operands["args"];
        let deferred = step.operands["deferred"].as_bool().unwrap_or(false);

        match operation {
            "@std/memory@1.kv.get@1" => {
                if journal.has_deferred_kv_write(&scope, &memory_name) {
                    return Err(Error::Invalid(
                        "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                    ));
                }
                journal.record_barrier_kv_read(&scope, &memory_name);
                let key = self.eval(&args["key"]["expression"], state)?;
                let key_bytes = canonical(&key).map_err(|_| Error::Invalid("memory kv key"))?;
                let entry = journal
                    .store
                    .with(|store| store.memory_kv_get(&scope, &memory_name, &key_bytes))?;
                let result = match entry {
                    Some(entry) => {
                        let val: Value = serde_json::from_slice(&entry.value)
                            .map_err(|_| Error::Invalid("stored memory kv value"))?;
                        json!({
                            "found": true,
                            "value": {"some": val},
                            "version": entry.version,
                        })
                    }
                    None => json!({
                        "found": false,
                        "value": null,
                        "version": 0,
                    }),
                };
                Ok(Control::Bind(result))
            }
            "@std/memory@1.kv.put@1" => {
                let key = self.eval(&args["key"]["expression"], state)?;
                let value = self.eval(&args["value"]["expression"], state)?;
                let key_bytes = canonical(&key).map_err(|_| Error::Invalid("memory kv key"))?;
                let val_bytes = canonical(&value).map_err(|_| Error::Invalid("memory kv value"))?;
                let frame = state.frame(step.path)?;
                if deferred && journal.barriers.last().is_some() {
                    journal.record_live_kv_write(&scope, &memory_name);
                    let barrier = journal.barriers.last_mut().expect("verified barrier");
                    let local_seq = barrier.next_local_seq();
                    let idempotency_key = format!("put:{}:{local_seq}", frame.as_str());
                    barrier.outbox.kv_puts.push(BarrierKvPut {
                        run_id: journal.run_id.into(),
                        idempotency_key,
                        scope,
                        memory_name,
                        canonical_frame_key: frame,
                        local_seq,
                        key: key_bytes,
                        value: val_bytes,
                    });
                    return Ok(Control::Bind(json!({"deferred": true})));
                }
                let idempotency_key = format!("put:{}", frame.as_str());
                let run_id = journal.run_id;
                let version = journal.store.with(|store| {
                    store.memory_kv_put_idempotent(
                        run_id,
                        &scope,
                        &memory_name,
                        &idempotency_key,
                        &key_bytes,
                        &val_bytes,
                    )
                })?;
                Ok(Control::Bind(json!({"version": version})))
            }
            "@std/memory@1.kv.cas_put@1" => {
                let idem_val = self.eval(&args["idempotency_key"]["expression"], state)?;
                let idem = string(&idem_val)?;
                if idem.is_empty() {
                    return Err(Error::Invalid("memory idempotency key"));
                }
                let key = self.eval(&args["key"]["expression"], state)?;
                let expected = self.eval(&args["expected_version"]["expression"], state)?;
                let expected_version = expected
                    .as_u64()
                    .ok_or(Error::Invalid("memory cas_put expected_version"))?;
                let value = self.eval(&args["value"]["expression"], state)?;
                let key_bytes = canonical(&key).map_err(|_| Error::Invalid("memory kv key"))?;
                let val_bytes = canonical(&value).map_err(|_| Error::Invalid("memory kv value"))?;
                let run_id = journal.run_id;
                let result = journal.store.with(|store| {
                    store.memory_kv_cas_put(&CasPutRequest {
                        run_id,
                        scope: &scope,
                        memory_name: &memory_name,
                        idempotency_key: idem,
                        key: &key_bytes,
                        expected_version,
                        value: &val_bytes,
                    })
                })?;
                Ok(Control::Bind(json!({
                    "committed": result.committed,
                    "version": result.version,
                })))
            }
            "@std/memory@1.event_log.recent@1" => {
                if journal.has_deferred_event_write(&scope, &memory_name) {
                    return Err(Error::Invalid(
                        "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                    ));
                }
                journal.record_barrier_event_read(&scope, &memory_name);
                let limit_val = self.eval(&args["limit"]["expression"], state)?;
                let limit = limit_val
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or(Error::Invalid("memory event_log limit"))?;
                let rows = journal
                    .store
                    .with(|store| store.memory_event_log_recent(&scope, &memory_name, limit))?;
                let mut entries = Vec::with_capacity(rows.len());
                let mut parts = Vec::with_capacity(rows.len());
                for row in rows {
                    let value: Value = serde_json::from_slice(&row.payload)
                        .map_err(|_| Error::Invalid("stored memory event_log payload"))?;
                    parts.push(format!("#{}:{}", row.seq, value));
                    entries.push(value);
                }
                Ok(Control::Bind(json!({
                    "entries": entries,
                    "summary": parts.join("\n"),
                })))
            }
            "@std/memory@1.event_log.append_entry@1" => {
                let idem_val = self.eval(&args["idempotency_key"]["expression"], state)?;
                let idem = string(&idem_val)?;
                if idem.is_empty() {
                    return Err(Error::Invalid("memory idempotency key"));
                }
                let entry = self.eval(&args["entry"]["expression"], state)?;
                let payload =
                    canonical(&entry).map_err(|_| Error::Invalid("memory event_log entry"))?;
                let frame = state.frame(step.path)?;
                if deferred && journal.barriers.last().is_some() {
                    journal.record_live_event_write(&scope, &memory_name);
                    let barrier = journal.barriers.last_mut().expect("verified barrier");
                    let local_seq = barrier.next_local_seq();
                    let epoch = barrier.epoch;
                    let handle = format!("{epoch}:{}:{local_seq}", frame.as_str());
                    barrier.outbox.event_appends.push(BarrierEventAppend {
                        run_id: journal.run_id.into(),
                        scope,
                        memory_name,
                        idempotency_key: idem.into(),
                        join_barrier_epoch: epoch,
                        canonical_frame_key: frame,
                        local_seq,
                        payload,
                    });
                    return Ok(Control::Bind(json!({"handle": handle})));
                }
                let run_id = journal.run_id;
                let result = journal.store.with(|store| {
                    store.memory_event_log_append(&EventLogAppend {
                        run_id,
                        scope: &scope,
                        memory_name: &memory_name,
                        idempotency_key: idem,
                        join_barrier_epoch: 0,
                        canonical_frame_key: &frame,
                        local_seq: 0,
                        payload: &payload,
                    })
                })?;
                Ok(Control::Bind(json!({"seq": result.seq})))
            }
            _ => Err(Error::Unavailable(operation.into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use afl_ir::package::{self, LockMode};
    use serde_json::json;

    use crate::{
        reducer::{Error, Program},
        storage::Store,
    };

    fn compile_program(source: &str) -> Program {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.afl");
        fs::write(&path, source).unwrap();
        let generated = package::load(&path, LockMode::Generate).unwrap();
        fs::write(dir.path().join("afl.lock"), generated.lock_bytes()).unwrap();
        let loaded = package::load(&path, LockMode::Pinned(generated.closure_digest())).unwrap();
        Program::compile(&loaded, "workflow.afl").unwrap()
    }

    #[test]
    fn empty_write_keys_are_terminal_step_errors() {
        let mut program = compile_program(
            r#"afl 1
workflow empty_keys {
  limits { max_active_wall: 1h, max_wall: 2h, max_cost_usd: 1 }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  memory kv : KeyValue<Identifier, Text> { scope: run, min_trust: Untrusted }
  hook failed on_error(target: work) for empty_keys { let marker = true }
  step work = call log.append_entry(idempotency_key: frame_key(), entry: "work", timeout: 1s)
}
"#,
        );
        let hook = program
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "hook")
            .unwrap();
        let witness =
            crate::storage::FrameKey::new(format!("fk1:work/$on_error/$hook/{}/marker", hook.path))
                .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("empty_keys.sqlite")).unwrap();
        let empty = json!({});
        for (run, operation, memory) in [
            ("append", "@std/memory@1.event_log.append_entry@1", "log"),
            ("cas", "@std/memory@1.kv.cas_put@1", "kv"),
        ] {
            let work = program
                .ir
                .opcodes
                .iter_mut()
                .find(|op| op.path == "work")
                .unwrap();
            work.operands["operation"] = json!(operation);
            work.operands["memory"] = json!(memory);
            work.operands["args"] = json!({
                "idempotency_key": {"expression": {"literal": ""}},
                "entry": {"expression": {"literal": "work"}},
                "key": {"expression": {"literal": "key"}},
                "expected_version": {"expression": {"literal": 0}},
                "value": {"expression": {"literal": "work"}}
            });
            let result = program.start(&mut store, run, &empty, &empty);
            assert!(matches!(
                result,
                Err(Error::Invalid("memory idempotency key"))
            ));
            assert!(store.checkpoint(run, &witness).unwrap().is_some());
        }
    }

    #[test]
    fn runtime_rejects_barrier_read_after_deferred_write() {
        // 1. KeyValue: mutate a compiled `get`-then-`put` parallel arm into `put`-then-`get`
        //    to verify the reducer fails closed even if handed unverified IR.
        let mut kv_program = compile_program(
            r#"afl 1
workflow kv_barrier_read_after_write {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        let k = frame_key()
        step r = call kv.get(key: k)
        step w = call kv.put(key: k, value: "v1")
        emit r.found
      }
      else => { emit false }
    }
    b: branch true {
      true => { emit true }
      else => { emit false }
    }
  }
  outputs { ok: p.a }
}
"#,
        );
        let get_idx = kv_program
            .ir
            .opcodes
            .iter()
            .position(|op| op.operands["operation"] == "@std/memory@1.kv.get@1")
            .expect("kv.get op");
        let put_idx = kv_program
            .ir
            .opcodes
            .iter()
            .position(|op| op.operands["operation"] == "@std/memory@1.kv.put@1")
            .expect("kv.put op");
        kv_program.ir.opcodes.swap(get_idx, put_idx);

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("kv_fail_closed.sqlite")).unwrap();
        let err = kv_program
            .start(&mut store, "run-kv-raw", &json!({}), &json!({}))
            .unwrap_err();
        assert!(
            matches!(err, Error::Invalid(msg) if msg.contains("uncommitted deferred writes")),
            "expected fail-closed barrier read error, got: {err:?}"
        );

        // 2. EventLog: mutate a compiled `recent`-then-`append_entry` parallel arm into
        //    `append_entry`-then-`recent` and verify the reducer fails closed.
        let mut log_program = compile_program(
            r#"afl 1
workflow log_barrier_read_after_write {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        step r = call log.recent(limit: 5)
        step w = call log.append_entry(idempotency_key: "e1", entry: "hello")
        emit r.summary
      }
      else => { emit "" }
    }
    b: branch true {
      true => { emit "ok" }
      else => { emit "" }
    }
  }
  outputs { summary: p.a }
}
"#,
        );
        let recent_idx = log_program
            .ir
            .opcodes
            .iter()
            .position(|op| op.operands["operation"] == "@std/memory@1.event_log.recent@1")
            .expect("event_log.recent op");
        let append_idx = log_program
            .ir
            .opcodes
            .iter()
            .position(|op| op.operands["operation"] == "@std/memory@1.event_log.append_entry@1")
            .expect("event_log.append_entry op");
        log_program.ir.opcodes.swap(recent_idx, append_idx);

        let err = log_program
            .start(&mut store, "run-log-raw", &json!({}), &json!({}))
            .unwrap_err();
        assert!(
            matches!(err, Error::Invalid(msg) if msg.contains("uncommitted deferred writes")),
            "expected fail-closed barrier read error, got: {err:?}"
        );
    }
}
