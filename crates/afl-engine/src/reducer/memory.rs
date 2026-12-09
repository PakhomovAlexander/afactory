//! Reducer execution of `memory` declarations and `@std/memory@1.*` operations.

use serde_json::{Value, json};

use super::{Control, Error, Journal, Reducer, Result, State, Step, string};
use crate::{
    approval::encoding::canonical,
    storage::{BarrierEventAppend, BarrierKvPut, CasPutRequest, EventLogAppend, MemoryScopeKey},
};

impl Reducer {
    pub(super) fn memory_decl(
        &self,
        args: &Value,
        state: &State,
        journal: &mut Option<Journal<'_, '_>>,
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
                let tenant = state
                    .values
                    .get("policy")
                    .and_then(|policy| policy.get("org_ns"))
                    .and_then(Value::as_str)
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
            .bind_memory_contract(&scope_key, name, &contract_jcs)?;
        Ok(Control::Bind(json!({
            "name": name,
            "scope_key": scope_key.as_str(),
        })))
    }

    pub(super) fn memory_op(
        &self,
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_>>,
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
                let key = self.eval(&args["key"]["expression"], state)?;
                let key_bytes = canonical(&key).map_err(|_| Error::Invalid("memory kv key"))?;
                let entry = journal
                    .store
                    .memory_kv_get(&scope, &memory_name, &key_bytes)?;
                let result = match entry {
                    Some(entry) => {
                        let val: Value = serde_json::from_slice(&entry.value)?;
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
                if deferred && let Some(barrier) = journal.barriers.last_mut() {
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
                let version = journal.store.memory_kv_put_idempotent(
                    journal.run_id,
                    &scope,
                    &memory_name,
                    &idempotency_key,
                    &key_bytes,
                    &val_bytes,
                )?;
                Ok(Control::Bind(json!({"version": version})))
            }
            "@std/memory@1.kv.cas_put@1" => {
                let idem_val = self.eval(&args["idempotency_key"]["expression"], state)?;
                let idem = string(&idem_val)?;
                let key = self.eval(&args["key"]["expression"], state)?;
                let expected = self.eval(&args["expected_version"]["expression"], state)?;
                let expected_version = expected
                    .as_u64()
                    .ok_or(Error::Invalid("memory cas_put expected_version"))?;
                let value = self.eval(&args["value"]["expression"], state)?;
                let key_bytes = canonical(&key).map_err(|_| Error::Invalid("memory kv key"))?;
                let val_bytes = canonical(&value).map_err(|_| Error::Invalid("memory kv value"))?;
                let result = journal.store.memory_kv_cas_put(&CasPutRequest {
                    run_id: journal.run_id,
                    scope: &scope,
                    memory_name: &memory_name,
                    idempotency_key: idem,
                    key: &key_bytes,
                    expected_version,
                    value: &val_bytes,
                })?;
                Ok(Control::Bind(json!({
                    "committed": result.committed,
                    "version": result.version,
                })))
            }
            "@std/memory@1.event_log.recent@1" => {
                let limit_val = self.eval(&args["limit"]["expression"], state)?;
                let limit = limit_val
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or(Error::Invalid("memory event_log limit"))?;
                let rows = journal
                    .store
                    .memory_event_log_recent(&scope, &memory_name, limit)?;
                let mut entries = Vec::with_capacity(rows.len());
                let mut parts = Vec::with_capacity(rows.len());
                for row in rows {
                    let value: Value = serde_json::from_slice(&row.payload)?;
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
                let entry = self.eval(&args["entry"]["expression"], state)?;
                let payload =
                    canonical(&entry).map_err(|_| Error::Invalid("memory event_log entry"))?;
                let frame = state.frame(step.path)?;
                if deferred && let Some(barrier) = journal.barriers.last_mut() {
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
                let result = journal.store.memory_event_log_append(&EventLogAppend {
                    run_id: journal.run_id,
                    scope: &scope,
                    memory_name: &memory_name,
                    idempotency_key: idem,
                    join_barrier_epoch: 0,
                    canonical_frame_key: &frame,
                    local_seq: 0,
                    payload: &payload,
                })?;
                Ok(Control::Bind(json!({"seq": result.seq})))
            }
            _ => Err(Error::Unavailable(operation.into())),
        }
    }
}
