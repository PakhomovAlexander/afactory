use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::profile::{MAX_SLOTS, Profile, label};
use super::{Failure, Result};

// A required discriminator makes older and unknown persisted versions fail closed.
macro_rules! version {
    ($name:ident, $tag:literal) => {
        #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
        pub(super) enum $name {
            #[serde(rename = $tag)]
            V1,
        }
    };
}

version!(OperationVersion, "af/cluster-operation@1");
version!(IdentityVersion, "af/cluster-identity@1");
version!(CapacityVersion, "af/cluster-capacity@1");
version!(DispatchVersion, "af/cluster-dispatch@1");

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operation {
    schema: OperationVersion,
    pub id: String,
    pub generation: String,
    pub action: Action,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    AdvanceEpoch {
        worker: String,
        expected_epoch: u64,
    },
    Claim {
        worker: String,
        epoch: u64,
        assignment: String,
        budget: u64,
    },
    Acknowledge {
        worker: String,
        epoch: u64,
        assignment: String,
    },
}

impl Operation {
    pub fn validate(&self) -> Result<()> {
        let valid = label(&self.id)
            && label(&self.generation)
            && match &self.action {
                Action::AdvanceEpoch {
                    worker,
                    expected_epoch,
                } => label(worker) && *expected_epoch < u64::MAX,
                Action::Claim {
                    worker,
                    epoch,
                    assignment,
                    budget,
                } => label(worker) && *epoch > 0 && label(assignment) && *budget > 0,
                Action::Acknowledge {
                    worker,
                    epoch,
                    assignment,
                } => label(worker) && *epoch > 0 && label(assignment),
            };
        if valid {
            Ok(())
        } else {
            Err(Failure::InvalidInput)
        }
    }

    pub fn assignment(&self) -> Option<&str> {
        match &self.action {
            Action::AdvanceEpoch { .. } => None,
            Action::Claim { assignment, .. } | Action::Acknowledge { assignment, .. } => {
                Some(assignment)
            }
        }
    }

    pub fn transition(
        &self,
        mut capacity: Capacity,
        dispatch: Option<&Dispatch>,
    ) -> Result<Change> {
        let (worker, epoch) = match &self.action {
            Action::AdvanceEpoch {
                worker,
                expected_epoch,
            } => (worker, *expected_epoch),
            Action::Claim { worker, epoch, .. } | Action::Acknowledge { worker, epoch, .. } => {
                (worker, *epoch)
            }
        };
        if capacity.epochs.get(worker).copied().unwrap_or(0) != epoch {
            return Err(Failure::StaleEpoch);
        }
        let pending = match &self.action {
            Action::AdvanceEpoch { .. } => {
                if epoch == 0 && capacity.epochs.len() as u64 >= MAX_SLOTS {
                    return Err(Failure::BoundsExceeded);
                }
                capacity.epochs.insert(worker.clone(), epoch + 1);
                Pending::Unchanged
            }
            Action::Claim {
                assignment, budget, ..
            } => {
                if dispatch.is_some() {
                    return Err(Failure::AlreadyAssigned);
                }
                capacity.slots = capacity
                    .slots
                    .checked_sub(1)
                    .ok_or(Failure::CapacityExhausted)?;
                capacity.budget = capacity
                    .budget
                    .checked_sub(*budget)
                    .ok_or(Failure::BudgetExhausted)?;
                Pending::Create(Dispatch {
                    schema: DispatchVersion::V1,
                    operation: self.id.clone(),
                    assignment: assignment.clone(),
                    worker: worker.clone(),
                    epoch,
                    budget: *budget,
                })
            }
            Action::Acknowledge { .. } => {
                let dispatch = dispatch.ok_or(Failure::MissingDispatch)?;
                if dispatch.worker != *worker || dispatch.epoch != epoch {
                    return Err(Failure::StaleEpoch);
                }
                Pending::Remove
            }
        };
        Ok(Change { capacity, pending })
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    schema: IdentityVersion,
    pub cluster_id: String,
    pub generation: String,
    pub initial_slots: u64,
    pub initial_budget: u64,
    pub voters: BTreeMap<String, String>,
}

impl From<&Profile> for Identity {
    fn from(profile: &Profile) -> Self {
        Self {
            schema: IdentityVersion::V1,
            cluster_id: profile.cluster_id.clone(),
            generation: profile.generation.clone(),
            initial_slots: profile.slots,
            initial_budget: profile.budget,
            voters: profile
                .voters
                .iter()
                .map(|(name, voter)| (name.clone(), voter.member_id.clone()))
                .collect(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capacity {
    schema: CapacityVersion,
    pub slots: u64,
    pub budget: u64,
    pub epochs: BTreeMap<String, u64>,
}

impl From<&Profile> for Capacity {
    fn from(profile: &Profile) -> Self {
        Self {
            schema: CapacityVersion::V1,
            slots: profile.slots,
            budget: profile.budget,
            epochs: BTreeMap::new(),
        }
    }
}

impl Capacity {
    pub fn validate(&self, profile: &Profile) -> Result<()> {
        if self.slots > profile.slots
            || self.budget > profile.budget
            || self.epochs.len() as u64 > MAX_SLOTS
            || self
                .epochs
                .iter()
                .any(|(worker, &epoch)| !label(worker) || epoch == 0)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Dispatch {
    schema: DispatchVersion,
    pub operation: String,
    pub assignment: String,
    pub worker: String,
    pub epoch: u64,
    pub budget: u64,
}

impl Dispatch {
    pub fn validate(&self, assignment: &str, capacity: &Capacity) -> Result<()> {
        if self.assignment != assignment
            || !label(assignment)
            || !label(&self.operation)
            || self.epoch == 0
            || self.budget == 0
            || capacity
                .epochs
                .get(&self.worker)
                .is_none_or(|&epoch| epoch < self.epoch)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }
}

pub(super) enum Pending {
    Unchanged,
    Create(Dispatch),
    Remove,
}

pub(super) struct Change {
    pub capacity: Capacity,
    pub pending: Pending,
}
