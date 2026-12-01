//! The broker receives only its declared loopback API calls.

use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use af_contracts::fleet::{
    Capacity,
    lifecycle::{Footprint, ObservedFootprint, Vm},
};
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor},
};
use serde_json::value::RawValue;

use super::super::{inventory, transport::MAX_REPLY_BYTES};

const ROOT: &str = "http://localhost";
const ALLOCATIONS: &str = "/dynamic/allocations";

pub(super) struct Broker<'a> {
    pub program: &'a Path,
    pub disk_probe: Option<&'a Path>,
    pub deadline: Instant,
}

#[derive(Serialize)]
struct Spec<'a> {
    task: &'a str,
    vcpus: u32,
    ram_gib: u32,
    ssd_gib: u32,
}

fn spec(task: &str, desired: Footprint) -> Spec<'_> {
    Spec {
        task,
        vcpus: desired.vcpu,
        ram_gib: desired.ram_gib,
        ssd_gib: desired.disk_gib,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    node: String,
    task: String,
    vcpus: u32,
    ram_gib: u32,
    ssd_gib: u32,
    cpu_ids: Vec<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    vmid: Option<u64>,
    name: Option<String>,
    node: Option<String>,
    task: Option<String>,
    pub state: Option<String>,
    pub power: Option<String>,
    vcpus: Option<u32>,
    cpu_ids: Option<Vec<u32>>,
    ram_gib: Option<u32>,
    ssd_gib: Option<u32>,
    charged: Option<Capacity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskProof {
    vmid: u64,
    name: String,
    retained_disk_gib: f64,
}

fn create_resources(bytes: &[u8]) -> ObservedFootprint {
    struct ResourceEvidence<'a>(&'a mut ObservedFootprint);

    impl<'de> Visitor<'de> for ResourceEvidence<'_> {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a broker create response object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
            while let Some(field) = map.next_key::<String>()? {
                let slot = match field.as_str() {
                    "vcpus" => &mut self.0.vcpus,
                    "ram_gib" => &mut self.0.ram_gib,
                    "ssd_gib" => &mut self.0.ssd_gib,
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                };
                let value: &RawValue = map.next_value()?;
                if let Ok(value) = serde_json::from_str::<NonZeroU32>(value.get()) {
                    *slot = (*slot).max(Some(value.get()));
                }
            }
            Ok(())
        }
    }

    let mut resources = ObservedFootprint::default();
    // Keep evidence already read if later JSON is malformed. Strict decoding validates the reply.
    let _ = serde_json::Deserializer::from_slice(bytes)
        .deserialize_map(ResourceEvidence(&mut resources));
    resources
}

fn resource_name(value: &str) -> bool {
    (1..=253).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

impl Observation {
    pub(super) fn definitively_refused(&self, task: &str) -> bool {
        self.state.as_deref() == Some("refused")
            && self.task.as_deref() == Some(task)
            && self.vmid.is_none()
            && self.name.is_none()
            && self.node.is_none()
            && self.power.is_none()
            && self.charged.is_none()
            && self.cpu_ids.is_none()
    }

    pub(super) fn needs_review(&self, task: &str) -> bool {
        self.state.as_deref() == Some("needs-review") && self.task.as_deref() == Some(task)
    }

    pub(super) fn resources(&self) -> ObservedFootprint {
        ObservedFootprint {
            vcpus: self.vcpus,
            ram_gib: self.ram_gib,
            ssd_gib: self.ssd_gib,
        }
    }

    pub(super) fn identity(&self, task: &str) -> Result<Vm, String> {
        let (Some(vmid), Some(name), Some(node)) = (self.vmid, &self.name, &self.node) else {
            return Err("Broker VM identity is incomplete".into());
        };
        if vmid == 0
            || !resource_name(name)
            || !resource_name(node)
            || self.task.as_deref() != Some(task)
        {
            return Err("Broker VM identity does not match the recorded operation".into());
        }
        Ok(Vm {
            vmid,
            name: name.clone(),
            node: node.clone(),
        })
    }
}

impl Broker<'_> {
    pub fn discover(&self) -> Result<(), String> {
        let pools: inventory::Pools = self.call("/pools", None, None)?;
        pools.normalize().map_err(|e| e.reason())?;
        let rows = self.call::<Vec<inventory::BrokerAllocation>>(ALLOCATIONS, None, None)?;
        inventory::allocations(rows).map_err(|e| e.reason())?;
        Ok(())
    }

    pub fn preview(&self, task: &str, desired: Footprint) -> Result<String, String> {
        let body = self.body(task, desired)?;
        let result: Preview = self.call("/dynamic/plan", Some(body), None)?;
        if !resource_name(&result.node)
            || result.task != task
            || result.vcpus != desired.vcpu
            || result.ram_gib != desired.ram_gib
            || result.ssd_gib != desired.disk_gib
            || result.cpu_ids.len() != desired.vcpu as usize
        {
            return Err("Broker preview does not match the requested footprint".into());
        }
        Ok(result.node)
    }

    pub fn create(
        &self,
        key: &str,
        task: &str,
        desired: Footprint,
    ) -> Result<(ObservedFootprint, Result<Observation, String>), String> {
        let bytes = self.call_bytes(ALLOCATIONS, Some(self.body(task, desired)?), Some(key))?;
        let resources = create_resources(&bytes);
        let reply = serde_json::from_slice::<Observation>(&bytes)
            .map_err(|_| "Invalid broker response".into())
            .and_then(|reply| {
                if [reply.vcpus, reply.ram_gib, reply.ssd_gib].contains(&Some(0)) {
                    return Err("Invalid broker response".into());
                }
                Ok(reply)
            });
        Ok((resources, reply))
    }

    pub fn observe(&self, vmid: u64) -> Result<Observation, String> {
        self.call(&format!("{ALLOCATIONS}/{vmid}"), None, None)
    }

    pub fn release(&self, vmid: u64) -> Result<(), String> {
        let reply: Observation = self.call(
            &format!("{ALLOCATIONS}/{vmid}/release"),
            Some(Vec::new()),
            None,
        )?;
        if reply.vmid.is_none() {
            return Err("Invalid broker response".into());
        }
        Ok(())
    }

    pub fn disk(&self, vm: &Vm, observation: &Observation) -> Option<f64> {
        if let Some(charge) = &observation.charged
            && charge.ssd_gib > 0.0
        {
            return Some(charge.ssd_gib);
        }
        let path = self.disk_probe?;
        let mut command = Command::new(path);
        command.args([&vm.vmid.to_string(), &vm.name, &vm.node]);
        let bytes = self.run(&mut command, None).ok()?;
        let proof: DiskProof = serde_json::from_slice(&bytes).ok()?;
        (proof.vmid == vm.vmid && proof.name == vm.name && proof.retained_disk_gib > 0.0)
            .then_some(proof.retained_disk_gib)
    }

    fn body(&self, task: &str, desired: Footprint) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&spec(task, desired)).map_err(|e| e.to_string())
    }

    fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Vec<u8>>,
        key: Option<&str>,
    ) -> Result<T, String> {
        let bytes = self.call_bytes(path, body, key)?;
        serde_json::from_slice(&bytes).map_err(|_| "Invalid broker response".into())
    }

    fn call_bytes(
        &self,
        path: &str,
        body: Option<Vec<u8>>,
        key: Option<&str>,
    ) -> Result<Vec<u8>, String> {
        let mut command = Command::new(self.program);
        command.args([
            &format!("{ROOT}{path}"),
            "--noproxy",
            "*",
            "--write-out",
            "\\n%{http_code}",
        ]);
        if let Some(key) = key {
            command.args(["--header", &format!("Idempotency-Key: {key}")]);
        }
        match body.as_deref() {
            Some([]) => {
                command.args(["--request", "POST"]);
            }
            Some(_) => {
                command.args([
                    "--request",
                    "POST",
                    "--header",
                    "Content-Type: application/json",
                    "--data-binary",
                    "@-",
                ]);
            }
            None => {}
        }
        let mut bytes = self.run(&mut command, body)?;
        let newline = bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .ok_or("Broker response omitted HTTP status")?;
        let status = std::str::from_utf8(&bytes[newline + 1..])
            .ok()
            .and_then(|status| status.parse::<u16>().ok())
            .filter(|status| (100..=599).contains(status))
            .ok_or("Broker response has invalid HTTP status")?;
        if !(200..300).contains(&status) {
            return Err(format!("Broker returned HTTP {status} for {path}"));
        }
        bytes.truncate(newline);
        Ok(bytes)
    }

    fn run(&self, command: &mut Command, body: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
        command.env("PATH", af_process::sanitized_path());
        let output = run_supervised_captured_bounded_until(
            command,
            body,
            self.deadline.min(Instant::now() + Duration::from_secs(12)),
            ExitPolicy::KillProcessGroup,
            None,
            MAX_REPLY_BYTES,
        )
        .into_result()
        .map_err(|_| "Management provider command did not finish")?;
        if !output.status.success() || output.truncation.is_truncated() || output.stderr_held {
            return Err("Management provider command failed or returned incomplete output".into());
        }
        Ok(output.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_resources_keeps_largest_valid_top_level_occurrences() {
        let bytes = br#"{
            "vcpus": 1, "vcpus": 4, "vcpus": 2.0,
            "ram_gib": 16, "ram_gib": 4294967296, "ram_gib": 0,
            "ssd_gib": 1e9999, "ssd_gib": 12, "ssd_gib": "24", "ssd_gib": -1,
            "nested": {"ram_gib": 64}
        }"#;
        assert_eq!(
            create_resources(bytes),
            ObservedFootprint {
                vcpus: Some(4),
                ram_gib: Some(16),
                ssd_gib: Some(12),
            }
        );
    }

    #[test]
    fn create_resources_keeps_evidence_from_rejected_replies() {
        for bytes in [
            br#"{"vmid":123,"ram_gib":16,"ram_gib":2}"#.as_slice(),
            br#"{"ram_gib":16,"vmid":"#.as_slice(),
            br#"{"ram_gib":16} trailing"#.as_slice(),
        ] {
            assert!(serde_json::from_slice::<Observation>(bytes).is_err());
            assert_eq!(create_resources(bytes).ram_gib, Some(16));
        }
    }
}
