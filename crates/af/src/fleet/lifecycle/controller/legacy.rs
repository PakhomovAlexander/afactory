//! Read and authenticate original v1 receipts without writing or replaying provider operations.

use std::{collections::BTreeMap, fmt};

use af_contracts::fleet::lifecycle::{AllocationRecord, Phase, ReleaseRecord, Vm};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::{Value, value::RawValue};

use super::{Consent, Effect, Footprint, Journal, Manifest, REQUEST, hash, is_label};

const VERSION: &str = "af/infra-journal@1";
const INVALID: &str = "Invalid management journal: historical consent cannot be verified";

#[derive(Deserialize)]
struct Version {
    schema: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoricalJournal<'a> {
    schema: String,
    scope: String,
    binding_revision: String,
    #[serde(borrow)]
    setup: &'a RawValue,
    setup_approved_by: String,
    capacity_revision: u64,
    #[serde(borrow, deserialize_with = "unique_plans")]
    plans: BTreeMap<String, &'a RawValue>,
    allocations: BTreeMap<String, HistoricalAllocation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoricalAllocation {
    allocation_id: String,
    binding_revision: String,
    lifecycle_owner: String,
    approved_by: String,
    broker_key: String,
    desired: Footprint,
    phase: Phase,
    vm: Option<Vm>,
    release: Option<ReleaseRecord>,
}

fn unique_plans<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, &'de RawValue>, D::Error> {
    struct Plans;
    impl<'de> Visitor<'de> for Plans {
        type Value = BTreeMap<String, &'de RawValue>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("historical plans keyed by unique consent IDs")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut plans = BTreeMap::new();
            while let Some((id, raw)) = map.next_entry()? {
                if plans.insert(id, raw).is_some() {
                    return Err(serde::de::Error::custom("duplicate historical plan"));
                }
            }
            Ok(plans)
        }
    }
    deserializer.deserialize_map(Plans)
}

fn verified(raw: &RawValue, revision: &str, scope: &str) -> Result<Consent, String> {
    let plan: Consent = serde_json::from_str(raw.get()).map_err(|_| INVALID)?;
    let stored: Value = serde_json::from_str(raw.get()).map_err(|_| INVALID)?;
    // The original digest derives from serde's ordered v1 effect. Prove that decoding
    // preserved the stored JSON representation before relying on that digest.
    if serde_json::to_value(&plan).map_err(|_| INVALID)? != stored
        || plan.binding_revision != revision
        || plan.scope != scope
        || !is_label(&plan.planned_by)
        || matches!(plan.effect, Effect::AllocateBatch { .. })
        || hash(&(REQUEST, revision, scope, &plan.planned_by, &plan.effect))? != plan.id
    {
        return Err(INVALID.into());
    }
    Ok(plan)
}

pub(super) fn read(
    bytes: &[u8],
    policy: &Manifest,
    scope: &str,
) -> Result<(Journal, bool), String> {
    let invalid = |error| format!("Invalid management journal: {error}");
    let version: Version = serde_json::from_slice(bytes).map_err(invalid)?;
    if version.schema != VERSION {
        return serde_json::from_slice(bytes)
            .map(|journal| (journal, false))
            .map_err(invalid);
    }
    let old: HistoricalJournal<'_> = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    if old.schema != VERSION || old.scope != scope || !is_label(&old.setup_approved_by) {
        return Err(INVALID.into());
    }
    let setup = verified(old.setup, &old.binding_revision, scope)?;
    if !matches!(&setup.effect, Effect::Setup { manifest } if manifest == policy) {
        return Err(INVALID.into());
    }
    let mut plans = BTreeMap::new();
    for (id, raw) in old.plans {
        let plan = verified(raw, &old.binding_revision, scope)?;
        if plan.id != id {
            return Err(INVALID.into());
        }
        if id == setup.id {
            let stored_setup: Value = serde_json::from_str(old.setup.get()).map_err(|_| INVALID)?;
            let indexed_setup: Value = serde_json::from_str(raw.get()).map_err(|_| INVALID)?;
            if stored_setup != indexed_setup {
                return Err(INVALID.into());
            }
        }
        plans.insert(id, plan);
    }
    if !plans.contains_key(&setup.id) {
        return Err(INVALID.into());
    }

    let mut allocations = BTreeMap::new();
    for (id, record) in old.allocations {
        if !matches!(
            plans.get(&id).map(|plan| &plan.effect),
            Some(Effect::Allocate { pool, footprint, broker_key, .. })
                if pool == &policy.pools[0].name && *footprint == record.desired
                    && footprint.instances == 1 && broker_key == &record.broker_key
        ) || record.allocation_id != id
            || record.binding_revision != old.binding_revision
            || record.lifecycle_owner != policy.providers[0].name
            || !is_label(&record.approved_by)
        {
            return Err(INVALID.into());
        }
        match (&record.release, record.phase, &record.vm) {
            (None, Phase::CreatePending, _) | (None, Phase::Allocated, Some(_)) => {}
            (Some(release), Phase::ReleasePending | Phase::Released, Some(vm))
                if release.shutdown_verified == (record.phase == Phase::Released)
                    && release.retained_disk_gib.is_none_or(|gib| {
                        release.shutdown_verified && gib.is_finite() && gib > 0.0
                    })
                    && is_label(&release.approved_by)
                    && matches!(
                        plans.get(&release.plan_id).map(|plan| &plan.effect),
                        Some(Effect::Release { allocation_id, vm: approved })
                            if allocation_id == &id && approved == vm
                    ) => {}
            _ => return Err(INVALID.into()),
        }
        allocations.insert(
            id.clone(),
            AllocationRecord {
                allocation_id: id.clone(),
                allocation_plan_id: id,
                binding_revision: record.binding_revision,
                lifecycle_owner: record.lifecycle_owner,
                approved_by: record.approved_by,
                broker_key: record.broker_key,
                desired: record.desired,
                footprint_mismatch: Default::default(),
                phase: record.phase,
                vm: record.vm,
                release: record.release,
            },
        );
    }
    Ok((
        Journal {
            schema: old.schema,
            scope: old.scope,
            binding_revision: Some(old.binding_revision),
            setup: Some(setup),
            setup_approved_by: Some(old.setup_approved_by),
            capacity_revision: old.capacity_revision,
            plans,
            allocations,
        },
        true,
    ))
}
