use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{LazyLock, atomic::AtomicBool},
};

use af_connector::{
    Connector, Operation,
    protocol::{EffectClass, Protocol, ToolDescriptor},
};
use afl_engine::{
    approval::{PreparedDecision, RunContext, VerifiedTrust},
    reducer::{
        self,
        execution::{
            Adapter, Allowance, Call, ClockEvidence, DecisionResponse, DispatchKind,
            ExecutionPolicy, Host, OperationPin, PublicationAdapter, builtin_review,
        },
    },
    storage::DecisionKey,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    LoadedPin, Result, State, digest, host, local_git, open_regular, provider, publication, refused,
};

const NOTIFY: &str = "@std/notify@1.send@1";
const RUN_PREFIX: &str = "run-exec-";
const SCHEMA: &str = "afl/cli-execution@2";
static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../schemas/afl-cli-execution-v2.json"
    ))
    .expect("valid embedded AFL execution schema JSON");
    jsonschema::validator_for(&schema).expect("valid embedded AFL execution schema")
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    clock: ClockCalibration,
    run_ceiling: Allowance,
    #[serde(default)]
    connectors: BTreeMap<String, ConnectorConfiguration>,
    #[serde(default)]
    providers: BTreeMap<String, provider::Configuration>,
    #[serde(default)]
    local_repositories: BTreeMap<String, local_git::Configuration>,
    #[serde(default)]
    github_publication: BTreeMap<String, publication::Configuration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClockCalibration {
    max_slew_ppm: u32,
    utc_error_ms: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectorConfiguration {
    executable: PathBuf,
    pub(super) executable_digest: String,
    pub(super) authority_instance_id: String,
    pub(super) repositories: BTreeSet<String>,
    pub(super) protocol: Protocol,
    pub(super) operation: ToolDescriptor,
    pub(super) result_schema: Value,
    pub(super) ceiling: Allowance,
}

impl ConnectorConfiguration {
    fn declaration(&self, operation: &str) -> Result<OperationPin> {
        if self.operation.name != operation
            || !matches!(
                self.operation.effect_class,
                EffectClass::Pure | EffectClass::ReadOnly
            )
            || self.authority_instance_id.is_empty()
        {
            return Err(refused("invalid AFL local connector declaration"));
        }
        if operation == NOTIFY
            && !self.notification_scope().is_some_and(|scope| {
                match (scope.get("const"), scope.get("enum")) {
                    (Some(group), None) => valid_recipients(group),
                    (None, Some(groups)) => groups.as_array().is_some_and(|groups| {
                        !groups.is_empty() && groups.iter().all(valid_recipients)
                    }),
                    _ => false,
                }
            })
        {
            return Err(refused(
                "AFL notification connector requires explicit recipients",
            ));
        }
        Ok(OperationPin {
            adapter_digest: digest(&serde_json::to_vec(self).map_err(refused)?),
            authority_instance_id: self.authority_instance_id.clone(),
            kind: DispatchKind::Local,
            ceiling: self.ceiling,
        })
    }

    fn notification_scope(&self) -> Option<&Value> {
        self.operation
            .args_schema
            .get("properties")?
            .get("recipient")
    }

    fn verify_executable(&self) -> Result<()> {
        if !self.executable.is_absolute()
            || fs::canonicalize(&self.executable).map_err(refused)? != self.executable
        {
            return Err(refused(
                "AFL connector requires a canonical executable path",
            ));
        }
        #[cfg(not(test))]
        host::check_root_directories(&self.executable)?;
        let mut file = open_regular(&self.executable)?;
        let metadata = file.metadata().map_err(refused)?;
        if metadata.mode() & 0o022 != 0
            || metadata.mode() & 0o111 == 0
            || (!cfg!(test) && metadata.uid() != 0)
        {
            return Err(refused(
                "AFL connector requires a host-controlled executable",
            ));
        }
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let len = file.read(&mut buffer).map_err(refused)?;
            if len == 0 {
                break;
            }
            hash.update(&buffer[..len]);
        }
        let actual = format!("sha256:{}", af_contracts::hex::encode(&hash.finalize()));
        if actual != self.executable_digest {
            return Err(refused(
                "AFL connector executable digest differs from the host declaration",
            ));
        }
        Ok(())
    }

    #[cfg(not(test))]
    pub(super) fn verify_running_af(&self) -> Result<()> {
        let running = std::env::current_exe()
            .and_then(fs::canonicalize)
            .map_err(refused)?;
        if self.executable != running {
            return Err(refused(
                "The AFL provider requires the running af executable as its harness",
            ));
        }
        Ok(())
    }

    pub(super) fn connector(&self) -> Result<Connector> {
        self.connector_with_result(&self.result_schema)
    }

    pub(super) fn connector_with_result(&self, result: &Value) -> Result<Connector> {
        self.verify_executable()?;
        let operation = Operation::new(self.operation.clone(), result).map_err(refused)?;
        Connector::new(self.executable.clone(), self.protocol.clone(), [operation]).map_err(refused)
    }
}

fn valid_recipients(value: &Value) -> bool {
    fn principal(value: &Value) -> bool {
        value
            .as_str()
            .and_then(|name| name.strip_prefix("principal:"))
            .is_some_and(|name| !name.is_empty())
    }

    principal(value)
        || value
            .as_array()
            .is_some_and(|group| !group.is_empty() && group.iter().all(principal))
}

/// The signed run ID commits to these bytes. The random ID preserves distinct runs
/// of the same Pin and inputs, even when the clock gives them the same origin.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BoundExecution {
    schema: String,
    pin_digest: String,
    random_id: String,
    policy: ExecutionPolicy,
}

impl BoundExecution {
    pub(super) fn bind(
        state: &State,
        run: &mut RunContext,
        pin: &LoadedPin,
        host: &host::Host,
    ) -> Result<()> {
        let Some(config) = host.execution.as_ref().filter(|_| !pin.unsafe_local) else {
            return Ok(());
        };
        let mut operations = BTreeMap::new();
        let mut providers = BTreeMap::new();
        for op in &pin.program.ir().opcodes {
            if op.op == "call" && op.operands["harness"] == "afl-harness@1" {
                let Some(id) = provider::alias(&op.operands["args"]["provider"]) else {
                    return Err(refused(
                        "AFL agent provider must reference a declared env alias",
                    ));
                };
                if let Some(provider) = config
                    .providers
                    .get(id)
                    .filter(|config| config.applies(&run.repository))
                {
                    providers.insert(
                        id.to_owned(),
                        provider.declaration(
                            id,
                            pin,
                            config.local_repositories.get(&run.repository),
                        )?,
                    );
                }
            }
            let Some(operation) = op.operands["operation"]
                .as_str()
                .filter(|_| op.op == "call" && op.operands["harness"].is_null())
            else {
                continue;
            };
            if afl_ir::is_remote_mutation(operation) {
                if let Some(registration) = config
                    .github_publication
                    .get(&run.repository)
                    .filter(|registration| registration.handles(operation))
                {
                    operations.insert(
                        operation.to_owned(),
                        registration.declaration(&run.repository, operation)?,
                    );
                }
            } else if let Some(builtin) = builtin_review(operation) {
                operations.insert(operation.to_owned(), builtin);
            } else if local_git::handles(operation) {
                if let Some(repository) = config.local_repositories.get(&run.repository) {
                    operations.insert(
                        operation.to_owned(),
                        repository.declaration(&run.repository, operation)?,
                    );
                }
            } else if let Some(connector) = config
                .connectors
                .get(operation)
                .filter(|connector| connector.repositories.contains(&run.repository))
            {
                operations.insert(operation.to_owned(), connector.declaration(operation)?);
            }
        }
        if operations.is_empty() && providers.is_empty() {
            return Ok(());
        }
        let max_slew_ppm = pin.environment.max_slew_ppm();
        let binding = Self {
            schema: SCHEMA.into(),
            pin_digest: run.pin_digest.clone(),
            random_id: run.run_id.clone(),
            policy: ExecutionPolicy {
                origin: config.clock.read(max_slew_ppm).map_err(refused)?,
                max_slew_ppm,
                run_ceiling: config.run_ceiling,
                operations,
                providers,
            },
        };
        let bytes = serde_json::to_vec(&binding).map_err(refused)?;
        Self::validate(&serde_json::from_slice(&bytes).map_err(refused)?)?;
        let id = digest(&bytes);
        state.put("execution", &id, &bytes)?;
        run.run_id = format!("{RUN_PREFIX}{}", super::digest_name(&id)?);
        Ok(())
    }

    pub(super) fn open(state: &State, run: &RunContext) -> Result<Option<Self>> {
        let Some(commitment) = run.run_id.strip_prefix(RUN_PREFIX) else {
            return Ok(None);
        };
        let bytes = state.get("execution", &format!("sha256:{commitment}"))?;
        let binding: Self = serde_json::from_str(&bytes).map_err(refused)?;
        Self::validate(&serde_json::from_str(&bytes).map_err(refused)?)?;
        if binding.pin_digest != run.pin_digest {
            return Err(refused(
                "AFL execution declaration differs from the signed run",
            ));
        }
        Ok(Some(binding))
    }

    fn validate(value: &Value) -> Result<()> {
        if !VALIDATOR.is_valid(value) {
            return Err(refused("invalid afl/cli-execution@2 declaration"));
        }
        Ok(())
    }

    pub(super) fn policy(&self) -> &ExecutionPolicy {
        &self.policy
    }

    pub(super) fn runtime<'a>(
        &'a self,
        state: &'a State,
        host: &'a host::Host,
        pin: &'a LoadedPin,
        run: &'a RunContext,
        response: Option<(&'a DecisionKey, DecisionResponse)>,
    ) -> Result<Runtime<'a>> {
        let config = host
            .execution
            .as_ref()
            .ok_or_else(|| refused("AFL host execution configuration is unavailable"))?;
        if self.policy.max_slew_ppm != pin.environment.max_slew_ppm()
            || self.policy.run_ceiling != config.run_ceiling
        {
            return Err(refused("AFL execution ceilings differ from the signed run"));
        }
        let (local_operations, connector_operations): (BTreeMap<_, _>, BTreeMap<_, _>) = self
            .policy
            .operations
            .iter()
            .filter(|(operation, pinned)| {
                pinned.kind == DispatchKind::Local && builtin_review(operation).is_none()
            })
            .map(|(id, pin)| (id.as_str(), pin))
            .partition(|(operation, _)| local_git::handles(operation));
        let local_git = if local_operations.is_empty() {
            None
        } else {
            let repository = config
                .local_repositories
                .get(&run.repository)
                .ok_or_else(|| refused("AFL local repository mapping is unavailable"))?;
            for (operation, pinned) in &local_operations {
                if &repository.declaration(&run.repository, operation)? != *pinned {
                    return Err(refused("AFL local Git mapping differs from the signed run"));
                }
            }
            Some(local_git::LocalGit {
                config: repository,
                state,
                run: &run.run_id,
            })
        };
        let mut publication = None;
        for (operation, pinned) in &self.policy.operations {
            if pinned.kind != DispatchKind::RemoteMutation {
                continue;
            }
            let registration = config
                .github_publication
                .get(&run.repository)
                .filter(|registration| registration.handles(operation))
                .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(operation.clone())))?;
            if registration.declaration(&run.repository, operation)? != *pinned {
                return Err(refused(
                    "AFL publication registration differs from the signed run",
                ));
            }
            if operation == afl_engine::publication::OPEN && local_git.is_none() {
                return Err(refused(
                    "AFL opening requires an admitted local snapshot repository",
                ));
            }
            publication = Some(publication::GitHubPublication {
                config: registration,
                repository: &run.repository,
                local_git,
                state,
                host,
            });
        }
        let connectors = connector_operations
            .into_iter()
            .map(|(operation, pinned)| {
                let declaration = config
                    .connectors
                    .get(operation)
                    .filter(|declaration| declaration.repositories.contains(&run.repository))
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(operation.into())))?;
                let live = declaration.declaration(operation)?;
                if &live != pinned {
                    return Err(refused("AFL local connector differs from the signed run"));
                }
                Ok((operation, (declaration.connector()?, live)))
            })
            .collect::<Result<_>>()?;
        let providers = self
            .policy
            .providers
            .iter()
            .map(|(id, pinned)| {
                let config = config
                    .providers
                    .get(id)
                    .filter(|config| config.applies(&run.repository))
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.clone())))?;
                let live = config.declaration(id, pin, local_git.map(|git| git.config))?;
                if &live != pinned {
                    return Err(refused("AFL provider differs from the signed run"));
                }
                Ok((id.as_str(), (config.adapter(id, pin, local_git)?, live)))
            })
            .collect::<Result<_>>()?;
        let runtime = Runtime {
            host,
            trust: &pin.trust,
            max_slew_ppm: self.policy.max_slew_ppm,
            cancellation: AtomicBool::new(false),
            connectors,
            local_git,
            local_operations,
            providers,
            publication,
            response,
        };
        runtime.clock().map_err(refused)?;
        Ok(runtime)
    }
}

pub(super) struct Runtime<'a> {
    host: &'a host::Host,
    trust: &'a VerifiedTrust,
    max_slew_ppm: u32,
    pub(super) cancellation: AtomicBool,
    connectors: BTreeMap<&'a str, (Connector, OperationPin)>,
    local_git: Option<local_git::LocalGit<'a>>,
    local_operations: BTreeMap<&'a str, &'a OperationPin>,
    providers: BTreeMap<&'a str, (provider::ProviderAdapter<'a>, OperationPin)>,
    publication: Option<publication::GitHubPublication<'a>>,
    response: Option<(&'a DecisionKey, DecisionResponse)>,
}

#[cfg(test)]
impl<'a> Runtime<'a> {
    pub(super) fn provider_adapter(&self, id: &str) -> Option<&provider::ProviderAdapter<'a>> {
        self.providers.get(id).map(|(adapter, _)| adapter)
    }
}

impl Host for Runtime<'_> {
    fn trust(&self) -> &VerifiedTrust {
        self.trust
    }

    fn clock(&self) -> reducer::Result<ClockEvidence> {
        self.host
            .execution
            .as_ref()
            .ok_or(reducer::Error::Deadline)?
            .clock
            .read(self.max_slew_ppm)
    }

    fn revoked(&self) -> reducer::Result<BTreeSet<String>> {
        Ok(self.host.revoked_principals.clone())
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn adapter(&self, call: &Call<'_>) -> reducer::Result<(&dyn Adapter, &OperationPin)> {
        if let Some(id) = call.provider {
            let (adapter, declaration) = self
                .providers
                .get(id)
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
            return Ok((adapter, declaration));
        }
        if let Some(adapter) = &self.local_git
            && let Some(declaration) = self.local_operations.get(call.operation)
        {
            return Ok((adapter, declaration));
        }
        let (connector, declaration) = self
            .connectors
            .get(call.operation)
            .filter(|_| call.provider.is_none())
            .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
        Ok((connector, declaration))
    }

    fn authorize(&self, run: &RunContext, call: &Call<'_>) -> reducer::Result<()> {
        if let Some(id) = call.provider {
            let (adapter, _) = self
                .providers
                .get(id)
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
            return adapter.authorize(self.trust, run, call);
        }
        if call.pin.kind == DispatchKind::RemoteMutation {
            return self
                .publication
                .as_ref()
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?
                .authorize(call);
        }
        if local_git::handles(call.operation) {
            return self
                .local_git
                .as_ref()
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?
                .authorize(call);
        }
        if builtin_review(call.operation).as_ref() == Some(call.pin) {
            return Ok(());
        }
        let declaration = self
            .host
            .execution
            .as_ref()
            .and_then(|config| config.connectors.get(call.operation))
            .filter(|declaration| declaration.repositories.contains(&run.repository))
            .filter(|_| call.pin.kind == DispatchKind::Local)
            .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
        if call.operation == NOTIFY
            && (!declaration.notification_scope().is_some_and(|scope| {
                let recipients = &call.arguments["recipient"];
                scope.get("const") == Some(recipients)
                    || scope["enum"]
                        .as_array()
                        .is_some_and(|groups| groups.contains(recipients))
            }) || !call.arguments["message"].as_str().is_some_and(|message| {
                message
                    .chars()
                    .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            }))
        {
            return Err(reducer::Error::Invalid(
                "notification recipient or message outside host scope",
            ));
        }
        Ok(())
    }

    fn publication(&self, call: &Call<'_>) -> Option<&dyn PublicationAdapter> {
        self.publication
            .as_ref()
            .filter(|publication| publication.config.handles(call.operation))
            .filter(|_| call.pin.kind == DispatchKind::RemoteMutation && call.provider.is_none())
            .map(|publication| publication as &dyn PublicationAdapter)
    }

    fn decision(&self, prepared: &PreparedDecision) -> reducer::Result<Option<DecisionResponse>> {
        let Some((key, response)) = &self.response else {
            return Ok(None);
        };
        Ok((&prepared.key()? == *key).then(|| DecisionResponse {
            choice: response.choice.clone(),
            receipt: response.receipt.clone(),
        }))
    }

    fn memory_snapshot_limit(&self, call: &Call<'_>) -> usize {
        call.provider
            .and_then(|id| self.providers.get(id))
            .map_or(1024 * 1024, |(adapter, _)| adapter.max_request_bytes())
    }
}

impl ClockCalibration {
    fn read(&self, pinned_slew_ppm: u32) -> reducer::Result<ClockEvidence> {
        if self.max_slew_ppm > pinned_slew_ppm || self.utc_error_ms == 0 {
            return Err(reducer::Error::Deadline);
        }
        read_clock(self.utc_error_ms)
    }
}

#[cfg(target_os = "linux")]
fn read_clock(utc_error_ms: u32) -> reducer::Result<ClockEvidence> {
    use rustix::time::{ClockId, clock_gettime};
    let boot = clock_gettime(ClockId::Boottime);
    let boot_ms = u64::try_from(boot.tv_sec)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|ms| ms.checked_add(u64::try_from(boot.tv_nsec).ok()? / 1_000_000))
        .ok_or(reducer::Error::Deadline)?;
    let utc_upper_ms = super::now()
        .ok()
        .and_then(|ms| ms.checked_add(i64::from(utc_error_ms)))
        .ok_or(reducer::Error::Deadline)?;
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|_| reducer::Error::Deadline)?;
    Ok(ClockEvidence {
        boot_id: boot_id.trim().into(),
        boot_ms,
        utc_upper_ms,
    })
}

#[cfg(target_os = "macos")]
fn read_clock(utc_error_ms: u32) -> reducer::Result<ClockEvidence> {
    use nix::time::{ClockId, clock_gettime};

    let boot_id = macos_boot_id()?;
    // Darwin's CLOCK_MONOTONIC_RAW includes sleep and is unaffected by frequency adjustments.
    let boot = clock_gettime(ClockId::from_raw(nix::libc::CLOCK_MONOTONIC_RAW))
        .map_err(|_| reducer::Error::Deadline)?;
    let boot_ms = u64::try_from(boot.tv_sec())
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|ms| {
            let nanos = u64::try_from(boot.tv_nsec()).ok()?;
            if nanos >= 1_000_000_000 {
                return None;
            }
            ms.checked_add(nanos / 1_000_000)
        })
        .ok_or(reducer::Error::Deadline)?;
    let utc_upper_ms = super::now()
        .ok()
        .and_then(|ms| ms.checked_add(i64::from(utc_error_ms)))
        .ok_or(reducer::Error::Deadline)?;
    Ok(ClockEvidence {
        boot_id,
        boot_ms,
        utc_upper_ms,
    })
}

#[cfg(target_os = "macos")]
fn macos_boot_id() -> reducer::Result<String> {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    let mut command = Command::new("/usr/sbin/sysctl");
    command.args(["-n", "kern.bootsessionuuid"]).env_clear();
    let output = af_process::run_supervised_captured_bounded_until(
        &mut command,
        None,
        Instant::now() + Duration::from_secs(2),
        af_process::ExitPolicy::KillProcessGroup,
        None,
        128,
    )
    .into_result()
    .map_err(|_| reducer::Error::Deadline)?;
    if !output.status.success() || output.truncation.is_truncated() || output.stderr_held {
        return Err(reducer::Error::Deadline);
    }
    parse_macos_boot_id(&output.stdout)
}

#[cfg(target_os = "macos")]
fn parse_macos_boot_id(bytes: &[u8]) -> reducer::Result<String> {
    let uuid = std::str::from_utf8(bytes)
        .map_err(|_| reducer::Error::Deadline)?
        .trim();
    if uuid.len() != 36
        || !uuid.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        || uuid == "00000000-0000-0000-0000-000000000000"
    {
        return Err(reducer::Error::Deadline);
    }
    Ok(uuid.to_ascii_lowercase())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_clock(_utc_error_ms: u32) -> reducer::Result<ClockEvidence> {
    Err(reducer::Error::Deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use afl_engine::publication::{MERGE, OPEN};
    use serde_json::json;

    #[test]
    fn clock_rejects_invalid_calibration() {
        for (max_slew_ppm, utc_error_ms) in [(101, 25), (100, 0)] {
            let calibration = ClockCalibration {
                max_slew_ppm,
                utc_error_ms,
            };
            assert!(matches!(
                calibration.read(100),
                Err(reducer::Error::Deadline)
            ));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_boot_id_rejects_invalid_evidence() {
        assert_eq!(
            parse_macos_boot_id(b"01234567-89AB-4DEF-8123-456789ABCDEF\n").unwrap(),
            "01234567-89ab-4def-8123-456789abcdef"
        );
        for bytes in [
            b"".as_slice(),
            b"\xff",
            b"------------------------------------",
            b"012345678-9AB-4DEF-8123-456789ABCDEF",
            b"00000000-0000-0000-0000-000000000000",
        ] {
            assert!(matches!(
                parse_macos_boot_id(bytes),
                Err(reducer::Error::Deadline)
            ));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_clock_samples_keep_boot_identity_and_advance() {
        use std::time::{Duration, Instant};

        let calibration = ClockCalibration {
            max_slew_ppm: 100,
            utc_error_ms: 25,
        };
        let utc_before = super::super::now().ok().unwrap();
        let started = Instant::now();
        let first = calibration.read(100).unwrap();
        let interval = Duration::from_millis(25);
        std::thread::sleep(interval);
        let second = calibration.read(100).unwrap();
        let elapsed = started.elapsed();
        let utc_after = super::super::now().ok().unwrap();

        assert!(!first.boot_id.is_empty());
        assert_eq!(first.boot_id, second.boot_id);
        assert!(first.boot_ms > 0);
        let boot_elapsed_ms = u128::from(second.boot_ms.checked_sub(first.boot_ms).unwrap());
        assert!((interval.as_millis() - 1..=elapsed.as_millis() + 1).contains(&boot_elapsed_ms));
        let error = i64::from(calibration.utc_error_ms);
        assert!(first.utc_upper_ms >= utc_before + error);
        assert!(second.utc_upper_ms >= first.utc_upper_ms);
        assert!(second.utc_upper_ms <= utc_after + error);
    }

    #[test]
    fn publication_pins_match_the_execution_schema() {
        let pin = OperationPin {
            adapter_digest: digest(b"fixture declaration"),
            authority_instance_id: "github-publication:local/example".into(),
            kind: DispatchKind::RemoteMutation,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        };
        let binding = BoundExecution {
            schema: SCHEMA.into(),
            pin_digest: digest(b"fixture pin"),
            random_id: format!("run-{}", "a".repeat(32)),
            policy: ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "fixture".into(),
                    boot_ms: 10,
                    utc_upper_ms: 20,
                },
                max_slew_ppm: 100,
                run_ceiling: pin.ceiling,
                operations: BTreeMap::from([(OPEN.into(), pin.clone()), (MERGE.into(), pin)]),
                providers: BTreeMap::new(),
            },
        };
        let mut document = serde_json::to_value(binding).unwrap();
        BoundExecution::validate(&document).unwrap_or_else(|error| panic!("{}", error.message));
        document["policy"]["operations"]["@af/git@1.tag@1"] =
            document["policy"]["operations"][OPEN].clone();
        assert!(BoundExecution::validate(&document).is_err());
        document["policy"]["operations"]
            .as_object_mut()
            .unwrap()
            .remove("@af/git@1.tag@1");
        document["schema"] = json!("afl/cli-execution@1");
        assert!(BoundExecution::validate(&document).is_err());
    }
}
