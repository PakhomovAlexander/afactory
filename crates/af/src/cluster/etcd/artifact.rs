use std::collections::{BTreeMap, BTreeSet};

use super::{
    Client, Failure, Kv, Result, base64, compare, leased_put, one, put, range, range_prefix,
};
use crate::cluster::artifacts::{MAX_VERSIONS, READ_SLOTS, Record, State, Topology};
use crate::cluster::profile::{id, label};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const LEASE_SECS: u32 = 600;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct ReadPin {
    slot: usize,
    lease: String,
}

fn delete(key: &str) -> Value {
    json!({"request_delete_range": {"key": base64(key)}})
}

fn lease_row(row: Option<&Kv>) -> Result<Option<String>> {
    row.map(|row| {
        row.immutable()?;
        let lease: String = row.decode()?;
        if !id(&lease) || row.lease.as_deref() != Some(&lease) {
            return Err(Failure::InvalidResponse);
        }
        Ok(lease)
    })
    .transpose()
}

#[derive(Deserialize, Serialize)]
enum ArtifactIndexVersion {
    #[serde(rename = "af/cluster-artifact-index@1")]
    V1,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArtifactIndex {
    schema: ArtifactIndexVersion,
    versions: BTreeMap<String, Record>,
}

#[derive(Deserialize, Serialize)]
enum RepairObservation {
    #[serde(rename = "af/cluster-artifact-repair@1")]
    Unreadable,
}

impl Client<'_> {
    pub(in crate::cluster) fn attach_artifacts(&self, topology: &Topology) -> Result<()> {
        let identity_key = self.profile.key("identity");
        let topology_key = self.profile.key("artifact-topology");
        let index_key = self.profile.key("artifact-index");
        let (_, rows) = self.read(vec![
            range(&identity_key),
            range(&self.profile.key("capacity")),
            range(&topology_key),
            range(&index_key),
            self.mac_epoch_range(),
        ])?;
        self.authority(&rows)?;
        if one(&rows[2], &topology_key)?.is_some() {
            self.load_artifact_index(topology)?;
            return Ok(());
        }
        let index = ArtifactIndex {
            schema: ArtifactIndexVersion::V1,
            versions: BTreeMap::new(),
        };
        self.write(
            vec![
                compare(&identity_key, one(&rows[0], &identity_key)?),
                compare(&topology_key, None),
                compare(&index_key, None),
            ],
            vec![put(&topology_key, topology), put(&index_key, &index)],
        )?;
        self.load_artifact_index(topology)?;
        Ok(())
    }

    fn load_artifact_index(&self, topology: &Topology) -> Result<(ArtifactIndex, Vec<Value>)> {
        let identity_key = self.profile.key("identity");
        let topology_key = self.profile.key("artifact-topology");
        let index_key = self.profile.key("artifact-index");
        let (_, rows) = self.read(vec![
            range(&identity_key),
            range(&self.profile.key("capacity")),
            range(&topology_key),
            range(&index_key),
            self.mac_epoch_range(),
        ])?;
        self.authority(&rows)?;
        let placement = one(&rows[2], &topology_key)?.ok_or(Failure::NotAttached)?;
        placement.immutable()?;
        if placement.decode::<Topology>()? != *topology {
            return Err(Failure::IdentityMismatch);
        }
        let row = one(&rows[3], &index_key)?.ok_or(Failure::InvalidResponse)?;
        let index: ArtifactIndex = row.decode()?;
        if index.versions.len() > MAX_VERSIONS || index.versions.iter().any(|(version, record)| {
            !record.object.matches(self.profile, version)
                || matches!(&record.state, State::Committed { receipts } if !(2..=3).contains(&receipts.len()))
        }) {
            return Err(Failure::InvalidResponse);
        }
        Ok((
            index,
            vec![
                compare(&identity_key, one(&rows[0], &identity_key)?),
                compare(&topology_key, Some(placement)),
                compare(&index_key, Some(row)),
            ],
        ))
    }

    pub(in crate::cluster) fn artifact_record(
        &self,
        topology: &Topology,
        version: &str,
    ) -> Result<Option<Record>> {
        let (mut index, _) = self.load_artifact_index(topology)?;
        Ok(index.versions.remove(version))
    }

    pub(in crate::cluster) fn artifact_records(&self, topology: &Topology) -> Result<Vec<Record>> {
        let (index, _) = self.load_artifact_index(topology)?;
        Ok(index.versions.into_values().collect())
    }

    pub(in crate::cluster) fn stage_artifact(
        &self,
        topology: &Topology,
        staging: Record,
    ) -> Result<Record> {
        for _ in 0..4 {
            let (mut index, checks) = self.load_artifact_index(topology)?;
            let version = &staging.object.version;
            if let Some(original) = index.versions.get(version) {
                if original.object != staging.object {
                    return Err(Failure::RetryMismatch);
                }
                return Ok(original.clone());
            }
            if index.versions.len() == MAX_VERSIONS {
                return Err(Failure::BoundsExceeded);
            }
            let lease = self.grant_lease(LEASE_SECS)?;
            let stage = self.stage_key(version);
            let mut checks = checks;
            checks.push(compare(&stage, None));
            index.versions.insert(version.clone(), staging.clone());
            if self
                .write(
                    checks,
                    vec![
                        put(&self.profile.key("artifact-index"), &index),
                        leased_put(&stage, &lease, &lease),
                    ],
                )?
                .is_some()
            {
                return Ok(staging);
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn commit_artifact_with(
        &self,
        topology: &Topology,
        record: &Record,
        receipts: BTreeMap<String, String>,
        prepare_commit: impl Fn(&super::super::artifacts::Object) -> Result<(Vec<Value>, Vec<Value>)>,
    ) -> Result<Record> {
        topology.validate_receipts(&record.object, &receipts)?;
        let version = &record.object.version;
        for _ in 0..4 {
            let (mut index, mut checks) = self.load_artifact_index(topology)?;
            let updated = index
                .versions
                .get_mut(version)
                .ok_or(Failure::NotAttached)?;
            if updated.object != record.object {
                return Err(Failure::RetryMismatch);
            }
            let mut writes = Vec::new();
            match &updated.state {
                State::Staging => {
                    let stage = self.stage_key(version);
                    let (_, rows) = self.read(vec![range(&stage)])?;
                    let live = one(&rows[0], &stage)?;
                    if lease_row(live)?.is_none() {
                        return Err(Failure::NotAttached);
                    }
                    checks.push(compare(&stage, live));
                    writes.push(delete(&stage));
                }
                State::Committed { .. } => {
                    writes.extend(
                        receipts
                            .keys()
                            .map(|replica| delete(&self.repair_key(version, replica))),
                    );
                }
                _ => return Err(Failure::Conflict),
            }
            // This is a fresh census of acknowledged replicas. A repair never counts a
            // historical acknowledgement from an endpoint that failed this operation.
            updated.state = State::Committed {
                receipts: receipts.clone(),
            };
            let committed = updated.clone();
            writes.push(put(&self.profile.key("artifact-index"), &index));
            let (additional_checks, additional_writes) = prepare_commit(&record.object)?;
            checks.extend(additional_checks);
            writes.extend(additional_writes);
            if self.write(checks, writes)?.is_some() {
                return Ok(committed);
            }
        }
        Err(Failure::Conflict)
    }

    fn stage_key(&self, version: &str) -> String {
        self.profile.key(&format!("artifact-staging/{version}"))
    }

    fn repair_key(&self, version: &str, replica: &str) -> String {
        self.profile
            .key(&format!("artifact-repairs/{version}/{replica}"))
    }

    pub(in crate::cluster) fn record_artifact_repair(
        &self,
        topology: &Topology,
        record: &Record,
        replica: &str,
    ) -> Result<()> {
        let version = &record.object.version;
        let key = self.repair_key(version, replica);
        for _ in 0..4 {
            let (index, mut checks) = self.load_artifact_index(topology)?;
            let current = index.versions.get(version).ok_or(Failure::NotAttached)?;
            if current.object != record.object {
                return Err(Failure::IdentityMismatch);
            }
            if !matches!(&current.state, State::Committed {receipts} if receipts.contains_key(replica))
            {
                // A concurrent repair or release has already removed this receipt.
                return Ok(());
            }
            let (_, rows) = self.read(vec![range(&key)])?;
            if let Some(row) = one(&rows[0], &key)? {
                row.immutable()?;
                row.decode::<RepairObservation>()?;
                return Ok(());
            }
            checks.push(compare(&key, None));
            if self
                .write(checks, vec![put(&key, &RepairObservation::Unreadable)])?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn artifact_repair_marks(
        &self,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let prefix = self.profile.key("artifact-repairs/");
        let limit = MAX_VERSIONS * 3;
        let (_, rows) = self.read(vec![range_prefix(&prefix, limit as u64 + 1)])?;
        if rows[0].kvs.len() > limit {
            return Err(Failure::BoundsExceeded);
        }
        let mut result = BTreeMap::<_, BTreeSet<_>>::new();
        for row in &rows[0].kvs {
            row.immutable()?;
            row.decode::<RepairObservation>()?;
            let key = row.key()?;
            let (version, replica) = key
                .strip_prefix(&prefix)
                .and_then(|key| key.split_once('/'))
                .filter(|(version, replica)| label(version) && label(replica))
                .ok_or(Failure::InvalidResponse)?;
            result
                .entry(version.to_owned())
                .or_default()
                .insert(replica.to_owned());
        }
        Ok(result)
    }

    fn pin_key(&self, version: &str, slot: usize) -> String {
        self.profile
            .key(&format!("artifact-reads/{version}/{slot}"))
    }

    pub(in crate::cluster) fn admit_artifact_upload(
        &self,
        topology: &Topology,
        object: &crate::cluster::artifacts::Object,
    ) -> Result<()> {
        let record = self
            .artifact_record(topology, &object.version)?
            .ok_or(Failure::NotAttached)?;
        if record.object != *object {
            return Err(Failure::Unauthorized);
        }
        match record.state {
            State::Committed { .. } => Ok(()),
            State::Staging => {
                let stage = self.stage_key(&object.version);
                let (_, rows) = self.read(vec![range(&stage)])?;
                if lease_row(one(&rows[0], &stage)?)?.is_none() {
                    return Err(Failure::NotAttached);
                }
                Ok(())
            }
            _ => Err(Failure::NotAttached),
        }
    }

    pub(in crate::cluster) fn pin_artifact(
        &self,
        topology: &Topology,
        record: &Record,
    ) -> Result<ReadPin> {
        let version = &record.object.version;
        let keys: Vec<_> = (0..READ_SLOTS)
            .map(|slot| self.pin_key(version, slot))
            .collect();
        let lease = self.grant_lease(LEASE_SECS)?;
        for _ in 0..4 {
            let (index, mut checks) = self.load_artifact_index(topology)?;
            let current = index.versions.get(version).ok_or(Failure::NotAttached)?;
            if current.object != record.object || !matches!(current.state, State::Committed { .. })
            {
                return Err(Failure::NotAttached);
            }
            let (_, rows) = self.read(keys.iter().map(|key| range(key)).collect())?;
            let mut available = None;
            for (slot, (key, row)) in keys.iter().zip(&rows).enumerate() {
                if lease_row(one(row, key)?)?.is_none() {
                    available = Some((slot, key));
                    break;
                }
            }
            let (slot, key) = available.ok_or(Failure::BoundsExceeded)?;
            checks.push(compare(key, None));
            if self
                .write(checks, vec![leased_put(key, &lease, &lease)])?
                .is_some()
            {
                return Ok(ReadPin { slot, lease });
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn check_artifact_pin(
        &self,
        version: &str,
        pin: &ReadPin,
    ) -> Result<()> {
        self.artifact_pin_comparison(version, pin).map(|_| ())
    }

    fn artifact_pin_comparison(&self, version: &str, pin: &ReadPin) -> Result<Value> {
        if pin.slot >= READ_SLOTS || !id(&pin.lease) {
            return Err(Failure::InvalidInput);
        }
        let key = self.pin_key(version, pin.slot);
        let (_, rows) = self.read(vec![range(&key)])?;
        let row = one(&rows[0], &key)?;
        if lease_row(row)?.as_ref() != Some(&pin.lease) {
            return Err(Failure::NotAttached);
        }
        Ok(compare(&key, row))
    }

    pub(in crate::cluster) fn check_direct_artifact(
        &self,
        topology: &Topology,
        record: &Record,
    ) -> Result<Vec<Value>> {
        let (index, checks) = self.load_artifact_index(topology)?;
        let current = index
            .versions
            .get(&record.object.version)
            .ok_or(Failure::NotAttached)?;
        if current != record || !matches!(current.state, State::Committed { .. }) {
            return Err(Failure::Conflict);
        }
        Ok(checks)
    }

    pub(in crate::cluster) fn check_artifact_admission(
        &self,
        topology: &Topology,
        record: &Record,
        pin: &ReadPin,
    ) -> Result<Vec<Value>> {
        let (index, mut checks) = self.load_artifact_index(topology)?;
        let version = &record.object.version;
        let current = index.versions.get(version).ok_or(Failure::NotAttached)?;
        if !matches!(current.state, State::Committed { .. }) {
            return Err(Failure::NotAttached);
        }
        if current != record {
            return Err(Failure::Conflict);
        }
        checks.push(self.artifact_pin_comparison(version, pin)?);
        Ok(checks)
    }

    pub(in crate::cluster) fn unpin_artifact(&self, pin: &ReadPin) {
        // The lease still expires if the process exits or the revoke reply is lost.
        let _ = self.request("/v3/lease/revoke", Some(&json!({"ID": pin.lease})));
    }

    pub(in crate::cluster) fn retire_artifact(
        &self,
        topology: &Topology,
        version: &str,
    ) -> Result<Record> {
        self.transition_artifact(topology, version, |record, _| match record.state {
            State::Committed { .. } => Ok(State::Retired),
            State::Retired | State::Deleting | State::Deleted => Ok(record.state.clone()),
            State::Staging => Err(Failure::Conflict),
        })
    }

    pub(in crate::cluster) fn mark_artifact_deleting(
        &self,
        topology: &Topology,
        version: &str,
    ) -> Result<Record> {
        self.transition_artifact(topology, version, |record, checks| {
            let keys = match record.state {
                State::Committed { .. } => return Err(Failure::Conflict),
                State::Deleting | State::Deleted => return Ok(record.state.clone()),
                State::Staging => vec![self.stage_key(version)],
                State::Retired => (0..READ_SLOTS)
                    .map(|slot| self.pin_key(version, slot))
                    .collect(),
            };
            let (_, rows) = self.read(keys.iter().map(|key| range(key)).collect())?;
            for (key, row) in keys.iter().zip(&rows) {
                if lease_row(one(row, key)?)?.is_some() {
                    return Err(Failure::Conflict);
                }
                checks.push(compare(key, None));
            }
            Ok(State::Deleting)
        })
    }

    pub(in crate::cluster) fn finish_artifact_delete(
        &self,
        topology: &Topology,
        deleted: &Record,
    ) -> Result<Record> {
        self.transition_artifact(topology, &deleted.object.version, |record, _| {
            if record.object != deleted.object
                || !matches!(record.state, State::Deleting | State::Deleted)
            {
                return Err(Failure::Conflict);
            }
            Ok(State::Deleted)
        })
    }

    fn transition_artifact(
        &self,
        topology: &Topology,
        version: &str,
        mut transition: impl FnMut(&Record, &mut Vec<Value>) -> Result<State>,
    ) -> Result<Record> {
        for _ in 0..4 {
            let (mut index, mut checks) = self.load_artifact_index(topology)?;
            let record = index
                .versions
                .get_mut(version)
                .ok_or(Failure::NotAttached)?;
            let state = transition(record, &mut checks)?;
            if state == record.state {
                return Ok(record.clone());
            }
            record.state = state;
            let result = record.clone();
            if self
                .write(
                    checks,
                    vec![put(&self.profile.key("artifact-index"), &index)],
                )?
                .is_some()
            {
                return Ok(result);
            }
        }
        Err(Failure::Conflict)
    }
}
