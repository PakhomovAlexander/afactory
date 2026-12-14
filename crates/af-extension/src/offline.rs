//! Host admission for one confined, non-SHM JSON-RPC session.
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::error::Error as StdError;
use std::io::{Read, Write};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{EffectClass, MAX_FRAME_BYTES, RPC_VERSION, read_frame, write_frame};
use crate::{ConfinedWorkerBatch, Error, Operation};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    jsonrpc: String,
    protocol: String,
    id: Value,
    method: String,
    params: Value,
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply {
    Success(SuccessReply),
    Failure(FailureReply),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuccessReply {
    jsonrpc: String,
    protocol: String,
    id: Value,
    shm: bool,
    result: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FailureReply {
    jsonrpc: String,
    id: Value,
    #[serde(rename = "error")]
    _error: WorkerError,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerError {
    #[serde(rename = "code")]
    _code: i64,
    #[serde(rename = "message")]
    _message: String,
}

impl Reply {
    fn read(input: &mut &[u8], id: &Value) -> Result<Option<Value>, Error> {
        let reply: Self = read_frame(input)?;
        match reply {
            Self::Success(reply)
                if reply.jsonrpc == "2.0"
                    && reply.protocol == RPC_VERSION
                    && &reply.id == id
                    && !reply.shm =>
            {
                Ok(Some(reply.result))
            }
            Self::Failure(reply) if reply.jsonrpc == "2.0" && &reply.id == id => Ok(None),
            _ => Err(Error::ProtocolMismatch),
        }
    }
}

/// A host-selected offline worker and its independently declared operations.
pub struct OfflineConnector<'a> {
    worker: &'a Path,
    operations: &'a [Operation],
    /// Only the host can enable a mutation and supply its read-only lookup method.
    mutation: Option<(&'a str, &'a str)>,
}

impl<'a> OfflineConnector<'a> {
    pub fn new(worker: &'a Path, operations: &'a [Operation]) -> Self {
        Self {
            worker,
            operations,
            mutation: None,
        }
    }

    pub fn with_reconcilable_mutation(mut self, operation: &'a str, lookup: &'a str) -> Self {
        self.mutation = Some((operation, lookup));
        self
    }

    /// Admit the complete batch before launch. Prove every successful mutation
    /// by read-only lookup of its key and arguments before exposing results.
    /// Forward a mutation error only when the same lookup confirms absence.
    pub fn exchange(
        &self,
        input: &mut dyn Read,
        output: &mut dyn Write,
    ) -> Result<(), Box<dyn StdError>> {
        self.exchange_using(input, output, |frames| {
            ConfinedWorkerBatch::new(self.worker, [])?.exchange(&mut frames.as_slice())
        })
    }

    /// Admit and validate an exchange with a host-supplied transport. The transport
    /// receives only admitted requests and host-generated reconciliation lookups.
    pub fn exchange_using(
        &self,
        input: &mut dyn Read,
        output: &mut dyn Write,
        launch: impl FnOnce(Vec<u8>) -> Result<Vec<u8>, Box<dyn StdError>>,
    ) -> Result<(), Box<dyn StdError>> {
        let mut bytes = Vec::new();
        input
            .take((MAX_FRAME_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err("request batch too large".into());
        }
        let mut input = bytes.as_slice();
        let mut admitted = Vec::new();
        let mut frames = Vec::new();
        let mut mutation_arguments = BTreeMap::new();
        while !input.is_empty() {
            let before = input;
            let request: Request = read_frame(&mut input)?;
            if request.jsonrpc != "2.0" || request.protocol != RPC_VERSION {
                return Err(Error::ProtocolMismatch.into());
            }
            let operation = self
                .operations
                .iter()
                .find(|op| op.descriptor().name == request.method)
                .ok_or(Error::OperationUnavailable)?;
            let lookup = match (operation.descriptor().effect_class, request.idempotency_key) {
                (EffectClass::Pure | EffectClass::ReadOnly, None) => None,
                (EffectClass::ReconcilableMutation, Some(key)) if !key.is_empty() => {
                    let (_, lookup) = self
                        .mutation
                        .filter(|(operation, _)| *operation == request.method)
                        .ok_or(Error::PermitDenied)?;
                    Some((lookup, key))
                }
                _ => return Err(Error::PermitDenied.into()),
            };
            operation.validate_arguments(&request.params)?;
            frames.extend_from_slice(&before[..before.len() - input.len()]);
            let mutation = lookup.is_some();
            if let Some((lookup, key)) = lookup {
                write_frame(
                    &mut frames,
                    &json!({
                        "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": request.id,
                        "method": lookup,
                        "params": {"idempotency_key": key, "arguments": request.params},
                    }),
                )?;
                match mutation_arguments.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert(request.params);
                    }
                    Entry::Occupied(entry) if entry.get() != &request.params => {
                        return Err(Error::InvalidArguments.into());
                    }
                    Entry::Occupied(_) => {}
                }
            }
            if frames.len() > MAX_FRAME_BYTES {
                return Err("request batch too large".into());
            }
            admitted.push((operation, request.id, mutation));
        }

        let bytes = launch(frames)?;
        let mut input = bytes.as_slice();
        let mut response = Vec::new();
        for (operation, id, mutation) in admitted {
            let before = input;
            let result = Reply::read(&mut input, &id)?;
            response.extend_from_slice(&before[..before.len() - input.len()]);
            if mutation {
                let expected = match &result {
                    Some(result) => json!({"committed": result}),
                    None => json!({"absent": true}),
                };
                if Reply::read(&mut input, &id)? != Some(expected) {
                    return Err(Error::InvalidResult.into());
                }
            }
            if let Some(result) = result {
                operation.validate_result(&result)?;
            }
        }
        if !input.is_empty() {
            return Err(Error::Frame.into());
        }
        output.write_all(&response)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol::ToolDescriptor, schema_digest};

    fn operation(name: &str, effect_class: EffectClass) -> Operation {
        let schema = json!({"type": "object", "required": ["value"]});
        Operation::new(
            ToolDescriptor {
                name: name.into(),
                args_schema_digest: schema_digest(&schema).unwrap(),
                args_schema: schema.as_object().unwrap().clone(),
                effect_class,
                max_result_bytes: 256,
            },
            &schema,
        )
        .unwrap()
    }

    fn request(method: &str, key: Option<&str>) -> Vec<u8> {
        let mut request = json!({
            "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": 3,
            "method": method, "params": {"value": "subject"},
        });
        if let Some(key) = key {
            request["idempotency_key"] = json!(key);
        }
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &request).unwrap();
        bytes
    }

    #[test]
    fn rejects_unapproved_unkeyed_and_undeclared_mutations_before_launch() {
        let ops = [operation("write", EffectClass::ReconcilableMutation)];
        let connector = OfflineConnector::new(Path::new("/missing"), &ops);
        let reject = |connector: &OfflineConnector<'_>, method, key| {
            connector
                .exchange_using(
                    &mut request(method, key).as_slice(),
                    &mut Vec::new(),
                    |_| panic!("unauthorized batch launched"),
                )
                .unwrap_err()
        };
        assert_eq!(
            reject(&connector, "write", Some("effect")).downcast_ref(),
            Some(&Error::PermitDenied)
        );
        let connector = connector.with_reconcilable_mutation("write", "lookup");
        assert_eq!(
            reject(&connector, "write", None).downcast_ref(),
            Some(&Error::PermitDenied)
        );
        assert_eq!(
            reject(&connector, "lookup", Some("effect")).downcast_ref(),
            Some(&Error::OperationUnavailable)
        );
    }

    #[test]
    fn requires_same_session_reconciliation_before_exposing_replies() {
        let ops = [
            operation("write", EffectClass::ReconcilableMutation),
            operation("read", EffectClass::ReadOnly),
        ];
        let connector = OfflineConnector::new(Path::new("/missing"), &ops)
            .with_reconcilable_mutation("write", "lookup");
        let mut batch = request("write", Some("effect"));
        batch.extend(request("read", None));
        let value = json!({"value": "result"});
        let reply = |result| {
            let mut bytes = Vec::new();
            write_frame(
                &mut bytes,
                &json!({
                    "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": 3,
                    "shm": false, "result": result
                }),
            )
            .unwrap();
            bytes
        };
        let expected = reply(value.clone()).repeat(2);
        for lookup in [
            json!({"committed": value}),
            json!({"absent": true}),
            json!({"ambiguous": true}),
            json!({"committed": {"value": "different"}}),
        ] {
            let mut output = Vec::new();
            let result = connector.exchange_using(&mut batch.as_slice(), &mut output, |frames| {
                let mut input = frames.as_slice();
                let write: Value = read_frame(&mut input).unwrap();
                let query: Value = read_frame(&mut input).unwrap();
                let read: Value = read_frame(&mut input).unwrap();
                assert!(input.is_empty());
                assert_eq!(write["idempotency_key"], "effect");
                assert_eq!(query["method"], "lookup");
                assert_eq!(
                    query["params"],
                    json!({"idempotency_key": "effect", "arguments": write["params"]})
                );
                assert_eq!(read["method"], "read");
                let mut response = reply(value.clone());
                response.extend(reply(lookup.clone()));
                response.extend(reply(value.clone()));
                Ok(response)
            });
            if lookup == json!({"committed": value}) {
                result.unwrap();
                assert_eq!(output, expected);
            } else {
                assert_eq!(
                    result.unwrap_err().downcast_ref(),
                    Some(&Error::InvalidResult)
                );
                assert!(output.is_empty());
            }
        }
    }

    #[test]
    fn forwards_only_well_formed_worker_errors() {
        let ops = [operation("read", EffectClass::ReadOnly)];
        let connector = OfflineConnector::new(Path::new("/missing"), &ops);
        let error = json!({
            "jsonrpc": "2.0", "id": 3, "error": {"code": -32602, "message": "rejected by worker"}
        });
        let mut wrong_id = error.clone();
        wrong_id["id"] = json!(4);
        let mut wrong_code = error.clone();
        wrong_code["error"]["code"] = json!("-32602");
        let mut mixed = error.clone();
        mixed["result"] = json!({});
        let request = request("read", None);
        for (reply, expected) in [
            (error, Ok(())),
            (wrong_id, Err(Error::ProtocolMismatch)),
            (wrong_code, Err(Error::Frame)),
            (mixed, Err(Error::Frame)),
        ] {
            let mut frame = Vec::new();
            write_frame(&mut frame, &reply).unwrap();
            let mut output = Vec::new();
            let result = connector
                .exchange_using(&mut request.as_slice(), &mut output, |_| Ok(frame.clone()));
            match expected {
                Ok(()) => {
                    result.unwrap();
                    assert_eq!(output, frame);
                }
                Err(error) => {
                    assert_eq!(result.unwrap_err().downcast_ref(), Some(&error));
                    assert!(output.is_empty());
                }
            }
        }
    }

    #[test]
    fn forwards_mutation_error_only_after_lookup_confirms_absence() {
        let ops = [operation("write", EffectClass::ReconcilableMutation)];
        let connector = OfflineConnector::new(Path::new("/missing"), &ops)
            .with_reconcilable_mutation("write", "lookup");
        let error = json!({
            "jsonrpc": "2.0", "id": 3, "error": {"code": -32602, "message": "rejected by worker"}
        });
        let success = |result| {
            json!({
                "jsonrpc": "2.0", "id": 3, "protocol": RPC_VERSION, "shm": false,
                "result": result,
            })
        };
        let mut malformed = success(json!({"absent": true}));
        malformed["unexpected"] = json!(true);
        let request = request("write", Some("effect"));
        for (reply, lookup, expected) in [
            (&error, Some(success(json!({"absent": true}))), Ok(())),
            (
                &error,
                Some(success(json!({"committed": {"value": "result"}}))),
                Err(Error::InvalidResult),
            ),
            (
                &error,
                Some(success(json!({"ambiguous": true}))),
                Err(Error::InvalidResult),
            ),
            (
                &error,
                Some(success(json!({"absent": true, "ambiguous": true}))),
                Err(Error::InvalidResult),
            ),
            (&error, Some(error.clone()), Err(Error::InvalidResult)),
            (&error, Some(malformed), Err(Error::Frame)),
            (&error, None, Err(Error::Frame)),
            (
                &success(json!({"value": "result"})),
                Some(error.clone()),
                Err(Error::InvalidResult),
            ),
        ] {
            let mut frame = Vec::new();
            write_frame(&mut frame, reply).unwrap();
            let mut output = Vec::new();
            let result = connector.exchange_using(&mut request.as_slice(), &mut output, |_| {
                let mut response = frame.clone();
                if let Some(lookup) = &lookup {
                    write_frame(&mut response, lookup)?;
                }
                Ok(response)
            });
            match expected {
                Ok(()) => {
                    result.unwrap();
                    assert_eq!(output, frame);
                }
                Err(error) => {
                    assert_eq!(result.unwrap_err().downcast_ref(), Some(&error));
                    assert!(output.is_empty());
                }
            }
        }
    }
}
