use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::artifacts::ArtifactInput;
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
version!(CapacityVersion, "af/cluster-capacity@1");
version!(DispatchVersion, "af/cluster-dispatch@3");
version!(MacRegistrationVersion, "af/cluster-mac-registration@2");

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
enum IdentityVersion {
    #[serde(rename = "af/cluster-identity@2")]
    V2,
}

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
    pub fn acknowledge(
        id: String,
        generation: String,
        worker: String,
        epoch: u64,
        assignment: String,
    ) -> Self {
        Self {
            schema: OperationVersion::V1,
            id,
            generation,
            action: Action::Acknowledge {
                worker,
                epoch,
                assignment,
            },
        }
    }

    pub fn check_epoch(&self, capacity: &Capacity) -> Result<()> {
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
        Ok(())
    }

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

    pub fn worker(&self) -> &str {
        match &self.action {
            Action::AdvanceEpoch { worker, .. }
            | Action::Claim { worker, .. }
            | Action::Acknowledge { worker, .. } => worker,
        }
    }

    pub fn transition(
        &self,
        mut capacity: Capacity,
        dispatch: Option<&Dispatch>,
        artifact_input: Option<&ArtifactInput>,
    ) -> Result<Change> {
        self.check_epoch(&capacity)?;
        let pending = match &self.action {
            Action::AdvanceEpoch {
                worker,
                expected_epoch,
            } => {
                if *expected_epoch == 0 && capacity.epochs.len() as u64 >= MAX_SLOTS {
                    return Err(Failure::BoundsExceeded);
                }
                capacity.epochs.insert(worker.clone(), expected_epoch + 1);
                Pending::Unchanged
            }
            Action::Claim {
                assignment,
                budget,
                worker,
                epoch,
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
                Pending::Create(Box::new(Dispatch {
                    schema: DispatchVersion::V1,
                    operation: self.id.clone(),
                    assignment: assignment.clone(),
                    worker: worker.clone(),
                    epoch: *epoch,
                    budget: *budget,
                    artifact_input: artifact_input.cloned(),
                }))
            }
            Action::Acknowledge { worker, epoch, .. } => {
                let dispatch = dispatch.ok_or(Failure::MissingDispatch)?;
                if dispatch.worker != *worker || dispatch.epoch != *epoch {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac_controller: Option<String>,
}

impl Identity {
    pub fn new(profile: &Profile, mac_controller: Option<String>) -> Self {
        Self {
            schema: IdentityVersion::V2,
            cluster_id: profile.cluster_id.clone(),
            generation: profile.generation.clone(),
            initial_slots: profile.slots,
            initial_budget: profile.budget,
            voters: profile
                .voters
                .iter()
                .map(|(name, voter)| (name.clone(), voter.member_id.clone()))
                .collect(),
            mac_controller,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MacRegistration {
    schema: MacRegistrationVersion,
    pub epoch: u64,
    pub worker: crate::fleet::MacWorker,
    signature: String,
}

impl MacRegistration {
    const DOMAIN: &str = "af.cluster-mac-registration.v2";

    pub fn sign(
        profile: &Profile,
        epoch: u64,
        proof: &super::placement::Execution,
    ) -> Result<Self> {
        let mut registration = Self {
            schema: MacRegistrationVersion::V1,
            epoch,
            worker: proof.worker().clone(),
            signature: String::new(),
        };
        registration.signature = super::artifacts::transport::sign_message(
            &proof.signing_key()?,
            Self::DOMAIN,
            registration.message(profile, proof.controller())?,
        )?;
        registration.verify(profile, proof.controller())?;
        Ok(registration)
    }

    fn message(&self, profile: &Profile, controller: &str) -> Result<Vec<u8>> {
        serde_json::to_vec(&(
            self.schema,
            &profile.cluster_id,
            &profile.generation,
            &profile.namespace,
            controller,
            self.epoch,
            &self.worker,
        ))
        .map_err(|_| Failure::InvalidResponse)
    }

    pub fn verify(&self, profile: &Profile, controller: &str) -> Result<()> {
        let key = profile
            .mac_epoch_key
            .as_deref()
            .ok_or(Failure::InvalidResponse)?;
        if self.epoch == 0 || !self.worker.valid() {
            return Err(Failure::InvalidResponse);
        }
        super::artifacts::transport::verify_signature(
            key,
            Self::DOMAIN,
            &self.signature,
            self.message(profile, controller)?,
        )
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_input: Option<ArtifactInput>,
}

impl Dispatch {
    pub fn validate(&self, assignment: &str, capacity: &Capacity, profile: &Profile) -> Result<()> {
        if self.assignment != assignment
            || !label(assignment)
            || !label(&self.operation)
            || self.epoch == 0
            || self.budget == 0
            || self.artifact_input.as_ref().is_some_and(|input| {
                !input.object.matches(profile, &input.object.version) || !input.target.valid()
            })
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
    Create(Box<Dispatch>),
    Remove,
}

pub(super) struct Change {
    pub capacity: Capacity,
    pub pending: Pending,
}
