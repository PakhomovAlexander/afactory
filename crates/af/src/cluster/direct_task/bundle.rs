//! Exact native Task history and referenced CAS objects on the replica plane.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use af_contracts::event::{EventType, RunEvent};
use af_contracts::task::event::TaskChangeV1;
use af_store::store::task::{read_task_transition, task_run_id};
use af_store::{Cas, EventStore};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use super::{Answer, Candidate, FinishAssignment, GateResult, WorkerPresence};
use crate::cluster::artifacts::Object;

const MAX_RAW: u64 = 180 * 1024 * 1024;
const MAX_OBJECTS: usize = 25_000;

#[derive(Deserialize, Serialize)]
enum Version {
    #[serde(rename = "af/cluster-direct-bundle@4")]
    V4,
    #[serde(rename = "af/cluster-direct-bundle@5")]
    V5,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Binding {
    Input,
    Candidate {
        input: Object,
        compute: WorkerPresence,
    },
    Gate {
        candidate: Candidate,
        builder: WorkerPresence,
    },
    Completion {
        gate: Box<GateResult>,
        answer: Answer,
        assignment: FinishAssignment,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    schema: Version,
    binding: Binding,
    events: Vec<RunEvent>,
    objects: BTreeMap<String, String>,
}

pub(crate) struct Package {
    directory: tempfile::TempDir,
}

impl Package {
    pub(crate) fn path(&self) -> std::path::PathBuf {
        self.directory.path().join("bundle.json")
    }
}

pub(crate) fn pack_input(
    cas: &Cas,
    store: &EventStore,
    task: &str,
    plan: &str,
) -> Result<Package, String> {
    pack(cas, store, task, Some(plan), Binding::Input)
}

pub(super) fn pack(
    cas: &Cas,
    store: &EventStore,
    task: &str,
    captured_plan: Option<&str>,
    binding: Binding,
) -> Result<Package, String> {
    let package = Package {
        directory: af_sandbox::attempt_directory().map_err(|error| error.to_string())?,
    };
    let bundle = collect(cas, store, task, captured_plan, binding)?;
    let file = af_store::local_fs::private_file_options()
        .create_new(true)
        .write(true)
        .open(package.path())
        .map_err(|error| error.to_string())?;
    let mut writer = BufWriter::new(&file);
    serde_json::to_writer(&mut writer, &bundle).map_err(|error| error.to_string())?;
    writer.flush().map_err(|error| error.to_string())?;
    check_package_size(&file)?;
    Ok(package)
}

pub(super) fn candidate_bytes(
    cas: &Cas,
    store: &EventStore,
    task: &str,
    binding: Binding,
) -> Result<Vec<u8>, String> {
    let bundle = collect(cas, store, task, None, binding)?;
    let bytes = serde_json::to_vec(&bundle).map_err(|error| error.to_string())?;
    super::super::artifacts::bound_direct_package(bytes.len() as u64)?;
    Ok(bytes)
}

fn check_package_size(file: &File) -> Result<(), String> {
    super::super::artifacts::bound_direct_package(
        file.metadata().map_err(|error| error.to_string())?.len(),
    )
}

fn collect(
    cas: &Cas,
    store: &EventStore,
    task: &str,
    captured_plan: Option<&str>,
    binding: Binding,
) -> Result<Bundle, String> {
    let run = task_run_id(task).map_err(|error| error.to_string())?;
    let mut events = store.replay(&run).map_err(|error| error.to_string())?;
    // Keep the input bundle stable across confirmation retries and client leases.
    if let Some(plan) = captured_plan {
        let proposed = events.iter().rposition(|event| {
            read_task_transition(event).is_ok_and(|transition| {
                matches!(&transition.change, TaskChangeV1::PlanProposed { plan_id } if plan_id == plan)
                || matches!(&transition.change, TaskChangeV1::SourceRefreshed { plan_id: Some(plan_id), .. } if plan_id == plan)
            })
        }).ok_or("The Task log did not propose the captured plan")?;
        let released = events[proposed + 1..]
            .iter()
            .position(|event| {
                read_task_transition(event).is_ok_and(|transition| {
                    matches!(&transition.change, TaskChangeV1::LeaseReleased {})
                })
            })
            .ok_or("The captured plan's writer has not released its lease")?;
        events.truncate(proposed + released + 2);
    }
    let event_bytes = serde_json::to_vec(&events).map_err(|error| error.to_string())?;
    let mut remaining = MAX_RAW
        .checked_sub(event_bytes.len() as u64)
        .ok_or("The direct Task journal exceeds the artifact size limit")?;
    let mut pending = events
        .iter()
        .flat_map(|event| event.artifact_refs.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut objects = BTreeMap::new();
    let mut leaves = BTreeSet::new();
    while let Some(id) = pending.pop_first().or_else(|| leaves.first().cloned()) {
        let opaque = leaves.remove(&id);
        if objects.contains_key(&id) {
            continue;
        }
        if objects.len() == MAX_OBJECTS {
            return Err("The direct Task bundle exceeds the object count limit".into());
        }
        let bytes = cas
            .get_bounded(&id, remaining)
            .map_err(|error| error.to_string())?;
        remaining -= bytes.len() as u64;
        if !opaque && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            discover_references(cas, value, &mut pending, &mut leaves);
        }
        objects.insert(id, STANDARD.encode(bytes));
    }
    let schema = if events
        .iter()
        .any(|event| event.event_type == EventType::TaskProviderEventV2)
    {
        Version::V5
    } else {
        Version::V4
    };
    Ok(Bundle {
        schema,
        binding,
        events,
        objects,
    })
}

fn discover_references(
    cas: &Cas,
    mut value: serde_json::Value,
    pending: &mut BTreeSet<String>,
    leaves: &mut BTreeSet<String>,
) {
    if value
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key("entries"))
        && let Ok(manifest) = serde_json::from_value::<af_source_git::Manifest>(value.clone())
    {
        // A file's contents are source bytes, including a JSON file that spells another digest.
        leaves.extend(manifest.entries.into_iter().map(|entry| entry.content));
        return;
    }
    if let Some(object) = value.as_object_mut()
        && object.contains_key("artifact_id")
        && let Some(content) = object
            .remove("content_id")
            .and_then(|id| id.as_str().map(str::to_owned))
    {
        leaves.insert(content);
        if object.get("type").and_then(serde_json::Value::as_str) == Some("af/Requirements@1") {
            object.remove("payload");
        }
    }
    fn visit(cas: &Cas, value: serde_json::Value, pending: &mut BTreeSet<String>) {
        match value {
            serde_json::Value::String(id) if af_contracts::is_digest(&id) && cas.contains(&id) => {
                pending.insert(id);
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    visit(cas, value, pending);
                }
            }
            serde_json::Value::Object(fields) => {
                for value in fields.into_values() {
                    visit(cas, value, pending);
                }
            }
            _ => {}
        }
    }
    visit(cas, value, pending);
}

fn decoded_base64_upper_bound(encoded: &str) -> u64 {
    let trimmed = encoded.as_bytes();
    let padding = trimmed.iter().rev().take(2).filter(|&&b| b == b'=').count();
    ((trimmed.len() / 4) * 3).saturating_sub(padding) as u64
}

pub(super) fn unpack(
    path: &Path,
    state: &Path,
    task: &str,
    expected: &Binding,
) -> Result<(Cas, EventStore), String> {
    let source = File::open(path).map_err(|error| error.to_string())?;
    check_package_size(&source)?;
    let bundle: Bundle =
        serde_json::from_reader(BufReader::new(source)).map_err(|error| error.to_string())?;
    if matches!(bundle.schema, Version::V4)
        && bundle
            .events
            .iter()
            .any(|event| event.event_type == EventType::TaskProviderEventV2)
    {
        return Err("A v4 direct Task bundle cannot contain v7 RunEvents".into());
    }
    if &bundle.binding != expected {
        return Err("The direct Task package is not bound to this assignment".into());
    }
    if bundle.objects.len() > MAX_OBJECTS {
        return Err("The direct Task bundle exceeds the object count limit".into());
    }
    let event_bytes = serde_json::to_vec(&bundle.events).map_err(|error| error.to_string())?;
    let mut remaining = MAX_RAW
        .checked_sub(event_bytes.len() as u64)
        .ok_or("The direct Task journal exceeds the artifact size limit")?;
    let mut estimated_remaining = remaining;
    for encoded in bundle.objects.values() {
        estimated_remaining = estimated_remaining
            .checked_sub(decoded_base64_upper_bound(encoded))
            .ok_or("The direct Task bundle exceeds the raw artifact size limit")?;
    }
    let mut decoded = Vec::with_capacity(bundle.objects.len());
    for (id, encoded) in bundle.objects {
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|error| error.to_string())?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or("The direct Task bundle exceeds the raw artifact size limit")?;
        decoded.push((id, bytes));
    }
    let cas = Cas::open(state.join("cas"))
        .map_err(|error| error.to_string())?
        .with_provider_catalog(crate::providers::provider_catalog()?);
    for (id, bytes) in decoded {
        cas.restore_object(&id, &bytes)
            .map_err(|error| error.to_string())?;
    }
    let mut store =
        EventStore::open(state.join("events.sqlite")).map_err(|error| error.to_string())?;
    store
        .restore_task_prefix(&cas, task, bundle.events)
        .map_err(|error| error.to_string())?;
    Ok((cas, store))
}

pub(super) fn check_extension(
    task: &str,
    prior: &EventStore,
    extended: &EventStore,
) -> Result<(), String> {
    let run = task_run_id(task).map_err(|error| error.to_string())?;
    let prior = prior.replay(&run).map_err(|error| error.to_string())?;
    let extended = extended.replay(&run).map_err(|error| error.to_string())?;
    if !extended.starts_with(&prior) {
        return Err("The package changed the accepted native Task history".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_bundle_limits_admit_large_repos_above_legacy_64mib_cap_and_refuse_oversized() {
        const LEGACY_PACKAGE: u64 = 64 * 1024 * 1024;
        const AFACTORY_ENCODED: u64 = 75 * 1024 * 1024;
        const LIMIT: u64 = 256 * 1024 * 1024;
        assert_eq!(MAX_RAW, 180 * 1024 * 1024);
        assert!(super::super::super::artifacts::bound_direct_package(LEGACY_PACKAGE + 1).is_ok());
        assert!(super::super::super::artifacts::bound_direct_package(AFACTORY_ENCODED).is_ok());
        assert!(super::super::super::artifacts::bound_direct_package(LIMIT).is_ok());
        let refused = super::super::super::artifacts::bound_direct_package(LIMIT + 1).unwrap_err();
        assert!(refused.contains("artifact size limit"), "{refused}");
    }

    #[test]
    fn unpack_refuses_raw_bytes_above_max_raw_even_when_encoded_below_256mib() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("over-raw.json");
        let state = dir.path().join("state");
        // 180 MiB + 3 bytes raw base64-encodes to ~240 MiB, strictly under the 256 MiB package
        // ceiling, so unpack must enforce MAX_RAW independently before opening CAS.
        let raw_len = (MAX_RAW as usize) + 3;
        let encoded_len = (raw_len / 3) * 4;
        {
            let file = File::create(&pkg).unwrap();
            let mut out = BufWriter::new(file);
            out.write_all(
                br#"{"schema":"af/cluster-direct-bundle@4","binding":{"kind":"input"},"events":[],"objects":{"sha256:0000000000000000000000000000000000000000000000000000000000000000":""#,
            )
            .unwrap();
            let chunk = [b'A'; 64 * 1024];
            let mut written = 0usize;
            while written < encoded_len {
                let take = (encoded_len - written).min(chunk.len());
                out.write_all(&chunk[..take]).unwrap();
                written += take;
            }
            out.write_all(br#""}}"#).unwrap();
            out.flush().unwrap();
        }
        let pkg_len = std::fs::metadata(&pkg).unwrap().len();
        assert!(pkg_len < 256 * 1024 * 1024, "encoded len {pkg_len}");
        let err = match unpack(&pkg, &state, "task-over-raw", &Binding::Input) {
            Ok(_) => panic!("unpack must refuse bundles exceeding MAX_RAW"),
            Err(err) => err,
        };
        assert!(err.contains("raw artifact size limit"), "{err}");
        assert!(
            !state.join("cas").exists(),
            "refused bundle must not initialize receiver CAS"
        );
    }
}
