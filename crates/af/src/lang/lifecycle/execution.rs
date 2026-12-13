use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{LazyLock, atomic::AtomicBool},
};

use af_connector::{
    Connector, Invocation, Operation,
    protocol::{EffectClass, Protocol, ToolDescriptor, WatchOutcome, WatchReply},
};
use afl_engine::{
    approval::{PreparedDecision, RunContext, VerifiedTrust},
    reducer::{
        self,
        execution::{
            Adapter, Allowance, Call, ClockContract, ClockEvidence, DecisionResponse, DispatchKind,
            ExecutionPolicy, Host, Observation, OperationPin, PublicationAdapter, WatchObservation,
            builtin_review,
        },
    },
    storage::{DecisionKey, EffectRequest},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    LoadedPin, Result, State, digest, host, local_git, open_regular, provider, publication, refused,
};

const NOTIFY: &str = "@std/notify@1.send@1";
const RUN_PREFIX: &str = "run-exec-";
const SCHEMA: &str = "afl/cli-execution@3";
static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../schemas/afl-cli-execution-v3.json"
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
    #[serde(default)]
    clock_contracts: BTreeMap<String, ClockContract>,
    #[serde(default)]
    settlement_sources: BTreeMap<String, BTreeMap<String, PathBuf>>,
}

impl Configuration {
    fn clock_contract_for(
        &self,
        operation: &str,
        repository: &str,
    ) -> Result<Option<ClockContract>> {
        let connector = self
            .connectors
            .get(operation)
            .filter(|connector| connector.repositories.contains(repository));
        let from_connector = connector.and_then(|c| c.clock_contract);
        let from_map = self.clock_contracts.get(operation).copied();
        let contract = match (from_connector, from_map) {
            (Some(a), Some(b)) if a != b => {
                return Err(refused("conflicting AFL clock contracts for operation"));
            }
            (Some(c), _) | (_, Some(c)) => Some(validate_clock_contract(c)?),
            (None, None) => None,
        };
        if connector.is_some_and(|c| c.require_clock_contract) && contract.is_none() {
            return Err(refused(
                "AFL monitor operation declares a retention contract requirement without evidence",
            ));
        }
        Ok(contract)
    }
}

fn validate_clock_contract(contract: ClockContract) -> Result<ClockContract> {
    if contract.min_retention_ms == 0 || contract.max_clock_rate_error_ppm >= 1_000_000 {
        return Err(refused("invalid AFL clock contract"));
    }
    Ok(contract)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClockCalibration {
    max_slew_ppm: u32,
    utc_error_ms: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectorConfiguration {
    pub(super) executable: PathBuf,
    pub(super) executable_digest: String,
    pub(super) authority_instance_id: String,
    pub(super) repositories: BTreeSet<String>,
    pub(super) protocol: Protocol,
    pub(super) operation: ToolDescriptor,
    pub(super) result_schema: Value,
    pub(super) ceiling: Allowance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) clock_contract: Option<ClockContract>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) require_clock_contract: bool,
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
            kind: if afl_ir::is_monitor_watch(operation) {
                DispatchKind::ReadOnlyObservation
            } else {
                DispatchKind::Local
            },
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

mod watch_receipt;

struct InstalledConnector<'a> {
    connector: Connector,
    state: &'a State,
    clock: ClockCalibration,
    max_slew_ppm: u32,
}

impl Adapter for InstalledConnector<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        #[cfg(test)]
        log_monitor_invocation(effect)?;
        self.connector.dispatch(call, effect)
    }

    fn dispatch_watch(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        started_utc_ms: i64,
    ) -> reducer::Result<WatchObservation> {
        if call.pin.kind != DispatchKind::ReadOnlyObservation || call.provider.is_some() {
            return Err(reducer::Error::Invalid(
                "installed monitor watch dispatch class",
            ));
        }
        #[cfg(test)]
        log_monitor_invocation(effect)?;
        let reply = self.connector.invoke_watch(Invocation {
            operation: call.operation,
            arguments: call.arguments.clone(),
            mounts: Vec::new(),
            resource: None,
            permit: None,
            timeout: call.timeout,
            cancellation: call.cancellation,
        })?;
        let completed_at = self.clock.read(self.max_slew_ppm)?;
        watch_receipt::save(
            self.state,
            call,
            effect,
            started_utc_ms,
            &reply,
            &completed_at,
        )?;

        #[cfg(test)]
        stop_monitor_fixture(match &reply.outcome {
            WatchOutcome::Completed { .. } => "after-unrecorded-result",
            WatchOutcome::ReadFailed {} => "after-unrecorded-error",
        });
        Ok(watch_observation(reply, completed_at))
    }

    fn reconcile_watch(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        started_utc_ms: i64,
    ) -> reducer::Result<WatchObservation> {
        match watch_receipt::read(self.state, call, effect, started_utc_ms)? {
            Some((reply, completed_at)) => {
                if let WatchOutcome::Completed { value } = &reply.outcome {
                    self.connector.validate_result(call.operation, value)?;
                }
                Ok(watch_observation(reply, completed_at))
            }
            None => Ok(WatchObservation {
                outcome: Observation::Unknown,
                usage: None,
                completed_at: None,
            }),
        }
    }

    #[cfg(test)]
    fn watch_prepared(&self) {
        stop_monitor_fixture("before-dispatch");
    }

    fn watch_receipt_recorded(&self, effect: &EffectRequest) {
        self.discard_watch_evidence(effect);
        #[cfg(test)]
        stop_monitor_fixture("after-result");
    }

    fn discard_watch_evidence(&self, effect: &EffectRequest) {
        watch_receipt::discard(self.state, effect);
    }
}

fn watch_observation(reply: WatchReply, completed_at: ClockEvidence) -> WatchObservation {
    WatchObservation {
        outcome: match reply.outcome {
            WatchOutcome::Completed { value } => Observation::Completed(value),
            WatchOutcome::ReadFailed {} => Observation::ReadFailed,
        },
        usage: reply.usage.map(|usage| Allowance {
            cost_microusd: usage.cost_microusd,
            tokens: usage.tokens,
        }),
        completed_at: Some(completed_at),
    }
}

#[cfg(test)]
fn log_monitor_invocation(effect: &EffectRequest) -> reducer::Result<()> {
    use std::io::Write;
    if let Some(path) = std::env::var_os("AF_TEST_AFL_MONITOR_INVOCATIONS") {
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(afl_engine::storage::Error::from)?;
        writeln!(log, "{}", effect.frame.as_str()).map_err(afl_engine::storage::Error::from)?;
    }
    Ok(())
}

#[cfg(test)]
fn stop_monitor_fixture(point: &str) {
    if std::env::var("AF_TEST_AFL_STOP_MONITOR_WATCH").as_deref() == Ok(point) {
        std::process::exit(75);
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    clock_contracts: BTreeMap<String, ClockContract>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    settlement_sources: BTreeMap<String, PathBuf>,
}

fn monitor_settlement_names(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            if let Some(name) = fields.get("settled").and_then(Value::as_str) {
                names.insert(name.to_owned());
            }
            for (key, child) in fields {
                if key != "literal" {
                    monitor_settlement_names(child, names);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                monitor_settlement_names(child, names);
            }
        }
        _ => {}
    }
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
        let mut clock_contracts = BTreeMap::new();
        let mut settlement_names = BTreeSet::new();
        for op in &pin.program.ir().opcodes {
            if op.op == "monitor" {
                monitor_settlement_names(&op.operands["until"], &mut settlement_names);
            }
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
            let operation = if op.op == "call" && op.operands["harness"].is_null() {
                op.operands["operation"].as_str()
            } else if op.op == "monitor" {
                op.operands["watch"]["operation"].as_str()
            } else {
                None
            };
            let Some(operation) = operation else {
                continue;
            };
            if let Some(contract) = config.clock_contract_for(operation, &run.repository)? {
                clock_contracts.insert(operation.to_owned(), contract);
            }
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
            clock_contracts,
            settlement_sources: config
                .settlement_sources
                .get(&run.repository)
                .into_iter()
                .flatten()
                .filter(|(name, _)| settlement_names.contains(*name))
                .map(|(name, path)| (name.clone(), path.clone()))
                .collect(),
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
            return Err(refused("invalid afl/cli-execution@3 declaration"));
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
                matches!(
                    pinned.kind,
                    DispatchKind::Local | DispatchKind::ReadOnlyObservation
                ) && builtin_review(operation).is_none()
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
                let connector = InstalledConnector {
                    connector: declaration.connector()?,
                    state,
                    clock: config.clock,
                    max_slew_ppm: self.policy.max_slew_ppm,
                };
                Ok((operation, (connector, live)))
            })
            .collect::<Result<_>>()?;
        let providers = self
            .policy
            .providers
            .iter()
            .map(|(id, pinned)| {
                let repository = config.local_repositories.get(&run.repository);
                let config = config
                    .providers
                    .get(id)
                    .filter(|config| config.applies(&run.repository))
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.clone())))?;
                let live = config.declaration(id, pin, repository)?;
                if &live != pinned {
                    return Err(refused("AFL provider differs from the signed run"));
                }
                Ok((id.as_str(), (config.adapter(id, pin, local_git)?, live)))
            })
            .collect::<Result<_>>()?;
        let mut clock_contracts = BTreeMap::new();
        for (operation, pinned_contract) in &self.clock_contracts {
            let valid = validate_clock_contract(*pinned_contract)?;
            let live = config.clock_contract_for(operation, &run.repository)?;
            if live != Some(valid) {
                return Err(refused("AFL clock contract differs from the signed run"));
            }
            clock_contracts.insert(operation.as_str(), valid);
        }
        for op in &pin.program.ir().opcodes {
            if op.op == "monitor"
                && let Some(operation) = op.operands["watch"]["operation"].as_str()
            {
                let live = config.clock_contract_for(operation, &run.repository)?;
                if live != self.clock_contracts.get(operation).copied() {
                    return Err(refused("AFL clock contract differs from the signed run"));
                }
            }
        }
        let live_sources = config.settlement_sources.get(&run.repository);
        if self
            .settlement_sources
            .iter()
            .any(|(name, path)| live_sources.and_then(|sources| sources.get(name)) != Some(path))
        {
            return Err(refused("AFL settlement source differs from the signed run"));
        }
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
            clock_contracts,
            settlement_sources: &self.settlement_sources,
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
    connectors: BTreeMap<&'a str, (InstalledConnector<'a>, OperationPin)>,
    local_git: Option<local_git::LocalGit<'a>>,
    local_operations: BTreeMap<&'a str, &'a OperationPin>,
    providers: BTreeMap<&'a str, (provider::ProviderAdapter<'a>, OperationPin)>,
    publication: Option<publication::GitHubPublication<'a>>,
    clock_contracts: BTreeMap<&'a str, ClockContract>,
    settlement_sources: &'a BTreeMap<String, PathBuf>,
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
            .filter(|_| {
                matches!(
                    call.pin.kind,
                    DispatchKind::Local | DispatchKind::ReadOnlyObservation
                )
            })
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

    fn clock_contract(&self, operation: &str) -> Option<ClockContract> {
        self.clock_contracts.get(operation).copied()
    }

    fn settled_observation(&self, name: &str) -> reducer::Result<bool> {
        #[cfg(test)]
        stop_monitor_fixture("before-phase2-closeout");
        let unavailable = || reducer::Error::SettlementUnavailable(name.into());
        let path = self.settlement_sources.get(name).ok_or_else(unavailable)?;
        if !path.is_absolute() || fs::canonicalize(path).ok().as_ref() != Some(path) {
            return Err(unavailable());
        }
        #[cfg(not(test))]
        host::check_root_directories(path).map_err(|_| unavailable())?;
        let file = open_regular(path).map_err(|_| unavailable())?;
        let metadata = file.metadata().map_err(|_| unavailable())?;
        if metadata.mode() & 0o022 != 0 || (!cfg!(test) && metadata.uid() != 0) {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        file.take(7)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        match bytes.as_slice() {
            b"true" | b"true\n" => Ok(true),
            b"false" | b"false\n" => Ok(false),
            _ => Err(unavailable()),
        }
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
    let utc_ms = super::now().map_err(|_| reducer::Error::Deadline)?;
    let utc_upper_ms = utc_ms
        .checked_add(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    let utc_lower_ms = utc_ms
        .checked_sub(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|_| reducer::Error::Deadline)?;
    Ok(ClockEvidence {
        boot_id: boot_id.trim().into(),
        boot_ms,
        utc_upper_ms,
        utc_lower_ms,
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
    let utc_ms = super::now().map_err(|_| reducer::Error::Deadline)?;
    let utc_upper_ms = utc_ms
        .checked_add(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    let utc_lower_ms = utc_ms
        .checked_sub(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    Ok(ClockEvidence {
        boot_id,
        boot_ms,
        utc_upper_ms,
        utc_lower_ms,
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
                    utc_lower_ms: 20,
                },
                max_slew_ppm: 100,
                run_ceiling: pin.ceiling,
                operations: BTreeMap::from([(OPEN.into(), pin.clone()), (MERGE.into(), pin)]),
                providers: BTreeMap::new(),
            },
            clock_contracts: BTreeMap::new(),
            settlement_sources: BTreeMap::new(),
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
        document["schema"] = json!("afl/cli-execution@2");
        assert!(BoundExecution::validate(&document).is_err());
    }

    #[test]
    fn clock_contract_binding_and_runtime_enforcement() {
        use afl_engine::{
            approval::{KeyQuorum, Proof, TrustAnchor},
            reducer::clock::{RetentionCheckInput, check_retention_safety},
        };
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

        let watch_op = "@af/github@2.fetch_issue@2";
        let contract = ClockContract {
            max_clock_rate_error_ppm: 50_000,
            max_skew_ms: 1_000,
            worst_accept_delay_ms: 500,
            timestamp_granularity_ms: 500,
            min_retention_ms: 50_000,
        };
        let pin = OperationPin {
            adapter_digest: digest(b"watch fixture"),
            authority_instance_id: "watch:local/example".into(),
            kind: DispatchKind::ReadOnlyObservation,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        };
        let binding = BoundExecution {
            schema: SCHEMA.into(),
            pin_digest: digest(b"fixture pin"),
            random_id: format!("run-{}", "b".repeat(32)),
            policy: ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "fixture".into(),
                    boot_ms: 10,
                    utc_upper_ms: 20,
                    utc_lower_ms: 20,
                },
                max_slew_ppm: 100_500,
                run_ceiling: pin.ceiling,
                operations: BTreeMap::from([(watch_op.into(), pin)]),
                providers: BTreeMap::new(),
            },
            clock_contracts: BTreeMap::from([(watch_op.into(), contract)]),
            settlement_sources: BTreeMap::new(),
        };
        let document = serde_json::to_value(&binding).unwrap();
        BoundExecution::validate(&document).unwrap_or_else(|error| panic!("{}", error.message));

        // Missing retention contract evidence when required must fail closed.
        let required_without_evidence = Configuration {
            clock: ClockCalibration {
                max_slew_ppm: 100_500,
                utc_error_ms: 25,
            },
            run_ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            connectors: BTreeMap::from([(
                watch_op.into(),
                ConnectorConfiguration {
                    executable: PathBuf::from("/usr/bin/true"),
                    executable_digest: digest(b"true"),
                    authority_instance_id: "watch:local/example".into(),
                    repositories: BTreeSet::from(["org/app".into()]),
                    protocol: Protocol::rc1(digest(b"schemas"), digest(b"wit")).unwrap(),
                    operation: ToolDescriptor {
                        name: watch_op.into(),
                        args_schema_digest: digest(b"{}"),
                        args_schema: serde_json::Map::new(),
                        effect_class: EffectClass::ReadOnly,
                        max_result_bytes: 1024,
                    },
                    result_schema: json!({"type": "object"}),
                    ceiling: Allowance {
                        cost_microusd: 0,
                        tokens: 0,
                    },
                    clock_contract: None,
                    require_clock_contract: true,
                },
            )]),
            providers: BTreeMap::new(),
            local_repositories: BTreeMap::new(),
            github_publication: BTreeMap::new(),
            clock_contracts: BTreeMap::new(),
            settlement_sources: BTreeMap::new(),
        };
        assert!(
            required_without_evidence
                .clock_contract_for(watch_op, "org/app")
                .is_err()
        );

        // Runtime::clock_contract surfaces the pinned contract and enforces retention safety.
        let key = SigningKey::from_bytes(&[7; 32]);
        let pubkey = format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        );
        let body = format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"
packages = {{}}

[principals."principal:test"]
pubkey = "{pubkey}"

[owners]
test = ["principal:test"]

[workflows.test]
repositories = ["org/app"]
allowed_ops = ["{watch_op}"]
allow_self_approval = true
sole_operator = "principal:test"
quorum_group = "test"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
        );
        let signing_bytes = VerifiedTrust::signing_bytes(&body).unwrap();
        let proof = Proof {
            signer: "root".into(),
            signature: format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(key.sign(&signing_bytes).to_bytes())
            ),
        };
        let doc = format!(
            "root_signatures = [{{ signer = \"root\", signature = \"{}\" }}]\n\
             policy_admin_signatures = [{{ signer = \"root\", signature = \"{}\" }}]\n\
             {body}",
            proof.signature, proof.signature
        );
        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: KeyQuorum {
                keys: BTreeMap::from([("root".into(), pubkey.clone())]),
                threshold: 1,
            },
            policy_admins: KeyQuorum {
                keys: BTreeMap::from([("root".into(), pubkey)]),
                threshold: 1,
            },
        };
        let trust = VerifiedTrust::verify(&doc, &anchor, 1_796_000_000_000).unwrap();
        let host = host::Host::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("settled");
        let sources = BTreeMap::from([("issue_settled".into(), path.clone())]);
        let runtime = Runtime {
            host: &host,
            trust: &trust,
            max_slew_ppm: 100_500,
            cancellation: AtomicBool::new(false),
            connectors: BTreeMap::new(),
            local_git: None,
            local_operations: BTreeMap::new(),
            providers: BTreeMap::new(),
            publication: None,
            clock_contracts: BTreeMap::from([(watch_op, contract)]),
            settlement_sources: &sources,
            response: None,
        };
        assert!(matches!(
            runtime.settled_observation("issue_settled"),
            Err(reducer::Error::SettlementUnavailable(_))
        ));
        for (content, expected) in [("false\n", false), ("true", true)] {
            fs::write(&path, content).unwrap();
            assert_eq!(
                runtime.settled_observation("issue_settled").unwrap(),
                expected
            );
        }
        fs::write(&path, "false\ntrailing").unwrap();
        assert!(runtime.settled_observation("issue_settled").is_err());
        assert_eq!(runtime.clock_contract(watch_op), Some(contract));
        assert_eq!(runtime.clock_contract("@std/notify@1.send@1"), None);
        let enforced = check_retention_safety(&RetentionCheckInput {
            cursor_utc_ms: 1_796_000_000_000,
            now_utc_hi_ms: 1_796_000_000_000,
            active_bound_ms: 60_000,
            suspend_timeout_ms: 0,
            poll_jitter_ms: 10_000,
            reconcile_grace_ms: 0,
            rho_local_ppm: 100_500,
            contract: runtime.clock_contract(watch_op).unwrap(),
        });
        assert!(matches!(enforced, Err(reducer::Error::Deadline)));
    }
}
