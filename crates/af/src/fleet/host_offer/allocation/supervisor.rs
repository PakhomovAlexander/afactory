//! The owner-pinned supervisor controls one guest slot and observes its state.

use std::path::Path;
use std::process::Command as Process;
use std::time::{Duration, Instant};

use af_contracts::is_digest;
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use serde::{Deserialize, Serialize};

use super::Spec;

const REQUEST: &str = "af/mac-supervisor-request@2";
const RESPONSE: &str = "af/mac-supervisor-response@1";
const MAX_REPLY: usize = 8192;

pub(super) struct Supervisor<'a> {
    pub program: &'a Path,
}

#[derive(Serialize)]
struct Request<'a> {
    schema: &'static str,
    command: Command<'a>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Command<'a> {
    Check {
        spec: &'a Spec,
        image: &'a Path,
        storage: &'a Path,
    },
    Ensure {
        allocation: &'a str,
        spec: &'a Spec,
        image: &'a Path,
        storage: &'a Path,
        guest: Option<&'a str>,
    },
    Observe {
        allocation: &'a str,
    },
    Verify {
        allocation: &'a str,
        boot_digest: &'a str,
    },
    Stop {
        allocation: &'a str,
        guest: &'a str,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    schema: String,
    outcome: Outcome,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Outcome {
    Ready { spec: Spec },
    Accepted,
    Observed { observation: Observation },
    Unavailable,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    allocation: String,
    pub guest: String,
    host: String,
    policy: String,
    storage_identity: String,
    image_digest: String,
    hardware_model_digest: String,
    vcpu: u32,
    ram_bytes: u64,
    guest_disk_bytes: u64,
    auxiliary_bytes: u64,
    staging_bytes: u64,
    pub disk_used_bytes: u64,
    pub running: bool,
    pub released: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub session: Option<Session>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Session {
    pub id: String,
    pub os: String,
    pub arch: String,
    pub runtime: String,
}

impl Supervisor<'_> {
    fn call(&self, command: Command<'_>) -> Result<Outcome, String> {
        let request = serde_json::to_vec(&Request {
            schema: REQUEST,
            command,
        })
        .map_err(|error| error.to_string())?;
        let mut process = Process::new(self.program);
        process.env_clear().current_dir("/");
        let output = run_supervised_captured_bounded_until(
            &mut process,
            Some(request),
            Instant::now() + Duration::from_secs(6),
            ExitPolicy::KillProcessGroup,
            None,
            MAX_REPLY,
        )
        .into_result()
        .map_err(|_| "Mac supervisor unavailable")?;
        if !output.status.success() || output.truncation.is_truncated() || output.stderr_held {
            return Err("Mac supervisor unavailable".into());
        }
        let response: Response = serde_json::from_slice(&output.stdout)
            .map_err(|_| "Invalid Mac supervisor response")?;
        if response.schema != RESPONSE || matches!(response.outcome, Outcome::Unavailable) {
            return Err("Mac allocation enforcement unavailable".into());
        }
        Ok(response.outcome)
    }

    pub fn check(&self, spec: &Spec, image: &Path, storage: &Path) -> Result<Spec, String> {
        let Outcome::Ready { spec: checked } = self.call(Command::Check {
            spec,
            image,
            storage,
        })?
        else {
            return Err("Mac supervisor did not verify the exact planned footprint".into());
        };
        let mut expected = spec.clone();
        if expected.storage_identity.is_none() {
            expected
                .storage_identity
                .clone_from(&checked.storage_identity);
        }
        if checked != expected || !checked.storage_identity.as_deref().is_some_and(is_digest) {
            return Err("Mac supervisor did not verify the exact planned reservation".into());
        }
        Ok(checked)
    }

    pub fn ensure(&self, command: Command<'_>) -> Result<(), String> {
        match self.call(command)? {
            Outcome::Accepted => Ok(()),
            _ => Err("Mac supervisor did not acknowledge the operation".into()),
        }
    }

    pub fn observe(&self, allocation: &str, spec: &Spec) -> Result<Observation, String> {
        self.observation(allocation, spec, Command::Observe { allocation })
    }

    pub fn verify(
        &self,
        allocation: &str,
        spec: &Spec,
        boot_digest: &str,
    ) -> Result<Observation, String> {
        self.observation(
            allocation,
            spec,
            Command::Verify {
                allocation,
                boot_digest,
            },
        )
    }

    fn observation(
        &self,
        allocation: &str,
        spec: &Spec,
        command: Command<'_>,
    ) -> Result<Observation, String> {
        let Outcome::Observed { observation } = self.call(command)? else {
            return Err("Mac supervisor did not return a guest observation".into());
        };
        if observation.allocation != allocation
            || !is_digest(&observation.guest)
            || observation.host != spec.host
            || observation.policy != spec.policy
            || spec.storage_identity.as_ref() != Some(&observation.storage_identity)
            || observation.image_digest != spec.image_digest
            || observation.hardware_model_digest != spec.hardware_model_digest
            || observation.vcpu != spec.footprint.vcpu
            || observation.ram_bytes != spec.ram_bytes()
            || observation.guest_disk_bytes != spec.guest_disk_bytes
            || observation.auxiliary_bytes != spec.auxiliary_bytes
            || observation.staging_bytes != spec.staging_bytes
            || !(1..=spec.disk_bytes()).contains(&observation.disk_used_bytes)
            || (observation.running && observation.released)
            || observation.session.as_ref().is_some_and(|session| {
                !observation.running || !is_digest(&session.id) || !is_digest(&session.runtime)
            })
        {
            return Err("Mac supervisor did not verify the exact allocation and resources".into());
        }
        Ok(observation)
    }
}
