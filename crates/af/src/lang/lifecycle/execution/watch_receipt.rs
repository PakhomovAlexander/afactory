//! Host-side receipt for a terminal Connector observation. The confined
//! executable has no access to the receipt directory or to the run Store.

use super::{
    Call, ClockEvidence, EffectRequest, MetadataExt, State, WatchReply, digest, host, open_regular,
};
use afl_engine::reducer::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io, io::Read, path::PathBuf};

const KIND: &str = "connector-watch";
const SCHEMA: &str = "afl/installed-watch-receipt@1";
const MAX_RECEIPT_BYTES: u64 = 2 * af_connector::protocol::MAX_FRAME_BYTES as u64;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt<T, C> {
    schema: String,
    binding_digest: String,
    completed_at: C,
    reply: T,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CheckedReceipt<T> {
    digest: String,
    receipt: T,
}

fn path(state: &State, effect: &EffectRequest) -> Result<PathBuf> {
    state
        .object(KIND, &effect.idempotency_key)
        .map_err(|_| Error::Invalid("installed watch receipt path"))
}

fn binding_digest(call: &Call<'_>, effect: &EffectRequest, started_utc_ms: i64) -> Result<String> {
    Ok(digest(&serde_json::to_vec(&(
        &effect.run_id,
        effect.frame.as_str(),
        &effect.key.authority_instance_id,
        &effect.key.effect_id,
        &effect.idempotency_key,
        &call.pin.adapter_digest,
        call.operation,
        &effect.consumer.op_id,
        digest(&effect.consumer.args_jcs),
        started_utc_ms,
    ))?))
}

pub(super) fn save(
    state: &State,
    call: &Call<'_>,
    effect: &EffectRequest,
    started_utc_ms: i64,
    reply: &WatchReply,
    completed_at: &ClockEvidence,
) -> Result<()> {
    let receipt = Receipt {
        schema: SCHEMA.into(),
        binding_digest: binding_digest(call, effect, started_utc_ms)?,
        completed_at,
        reply,
    };
    let checked = CheckedReceipt {
        digest: digest(&serde_json::to_vec(&receipt)?),
        receipt,
    };
    let bytes = serde_json::to_vec(&checked)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(Error::Invalid("installed watch receipt size"));
    }
    host::write_new(&path(state, effect)?, &bytes)
        .map_err(|_| Error::Invalid("installed watch receipt could not be committed"))
}

pub(super) fn read(
    state: &State,
    call: &Call<'_>,
    effect: &EffectRequest,
    started_utc_ms: i64,
) -> Result<Option<(WatchReply, ClockEvidence)>> {
    let path = path(state, effect)?;
    let invalid = || Error::Invalid("installed watch receipt");
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        metadata => {
            metadata.map_err(|_| invalid())?;
        }
    }
    let file = open_regular(&path).map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    if metadata.mode() & 0o077 != 0 || metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(invalid());
    }
    let checked: CheckedReceipt<Receipt<WatchReply, ClockEvidence>> =
        serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if bytes != serde_json::to_vec(&checked)? {
        return Err(invalid());
    }
    let receipt = checked.receipt;
    if receipt.schema != SCHEMA
        || receipt.binding_digest != binding_digest(call, effect, started_utc_ms)?
        || checked.digest != digest(&serde_json::to_vec(&receipt)?)
        || receipt.completed_at.boot_id.is_empty()
        || receipt.completed_at.utc_lower_ms < 0
        || receipt.completed_at.utc_upper_ms < receipt.completed_at.utc_lower_ms
        || receipt.completed_at.utc_upper_ms < started_utc_ms
    {
        return Err(invalid());
    }
    Ok(Some((receipt.reply, receipt.completed_at)))
}

pub(super) fn discard(state: &State, effect: &EffectRequest) {
    if let Ok(path) = path(state, effect) {
        // The Store now owns the outcome. An interrupted cleanup leaves a
        // redundant receipt; it never authorizes a dispatch or a charge.
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_connector::protocol::{WatchOutcome, WatchUsage};
    use afl_engine::{
        reducer::execution::{Allowance, DispatchKind, OperationPin},
        storage::{ConsumerBinding, EffectKey, FrameKey},
    };
    use serde_json::{Value, json};
    use std::{sync::atomic::AtomicBool, time::Duration};

    #[test]
    fn installed_watch_receipt_schema_and_exact_binding() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let key = digest(b"watch invocation");
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: "installed connector".into(),
                effect_id: key.clone(),
            },
            run_id: "signed run".into(),
            frame: FrameKey::new("fk1:monitor#poll@0").unwrap(),
            idempotency_key: key,
            consumer: ConsumerBinding {
                op_id: "read".into(),
                args_jcs: br#"{"repo":"local/example"}"#.to_vec(),
            },
        };
        let pin = OperationPin {
            adapter_digest: digest(b"connector contents and declaration"),
            authority_instance_id: effect.key.authority_instance_id.clone(),
            kind: DispatchKind::ReadOnlyObservation,
            ceiling: Allowance {
                cost_microusd: 7,
                tokens: 3,
            },
        };
        let different_connector = OperationPin {
            adapter_digest: digest(b"different connector"),
            ..pin.clone()
        };
        let arguments = json!({"repo":"local/example"});
        let cancellation = AtomicBool::new(false);
        let call = |pin| Call {
            frame: &effect.frame,
            operation: &effect.consumer.op_id,
            arguments: &arguments,
            provider: None,
            pin,
            timeout: Duration::from_secs(1),
            cancellation: &cancellation,
            tools: &[],
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            read_only: true,
            result_type: &Value::Null,
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let completed_at = ClockEvidence {
            boot_id: "boot".into(),
            boot_ms: 20,
            utc_upper_ms: 120,
            utc_lower_ms: 118,
        };
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../../../schemas/afl-installed-watch-receipt-v1.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for outcome in [
            WatchOutcome::Completed {
                value: json!({"value":"initial"}),
            },
            WatchOutcome::ReadFailed {},
        ] {
            let reply = WatchReply {
                outcome,
                usage: Some(WatchUsage {
                    cost_microusd: 2,
                    tokens: 1,
                }),
            };
            save(&state, &call(&pin), &effect, 110, &reply, &completed_at).unwrap();
            let receipt_path = path(&state, &effect).unwrap();
            let bytes = fs::read(&receipt_path).unwrap();
            let document: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(validator.is_valid(&document));
            let (saved, clock) = read(&state, &call(&pin), &effect, 110).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(saved).unwrap(),
                serde_json::to_value(reply).unwrap()
            );
            assert_eq!(clock.boot_ms, completed_at.boot_ms);
            assert!(read(&state, &call(&pin), &effect, 111).is_err());
            let mut changed_args = effect.clone();
            changed_args.consumer.args_jcs = b"{}".to_vec();
            assert!(read(&state, &call(&pin), &changed_args, 110).is_err());
            assert!(read(&state, &call(&different_connector), &effect, 110).is_err());
            for (field, value) in [
                ("schema", json!("afl/installed-watch-receipt@0")),
                ("unknown", json!(true)),
            ] {
                let mut malformed = document.clone();
                malformed["receipt"][field] = value;
                assert!(!validator.is_valid(&malformed));
                fs::write(&receipt_path, serde_json::to_vec(&malformed).unwrap()).unwrap();
                assert!(read(&state, &call(&pin), &effect, 110).is_err());
            }
            discard(&state, &effect);
            assert!(read(&state, &call(&pin), &effect, 110).unwrap().is_none());
        }
    }
}
