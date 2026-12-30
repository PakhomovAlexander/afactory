use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, atomic::AtomicBool},
    time::Instant,
};

use af_connector::{
    BenchmarkBaseline, BenchmarkInput, BenchmarkTree, ConfinedInvocation, Connector, Invocation,
    Operation, ReadOnlyMount, ReadWriteMount, UnixMount, WaitIdentity,
    protocol::{EffectClass, Protocol, ToolDescriptor, WatchOutcome, WatchReply},
};
use af_contracts::afl_callback::{self, RetentionHorizon};
use afl_engine::{
    approval::{PreparedDecision, RunContext, VerifiedTrust},
    pool::{ConnectorWorkerHandler, PoolWorkerServer},
    reducer::{
        self,
        execution::{
            Adapter, Allowance, BenchHarnessAnchor, Call, ClockContract, ClockEvidence,
            ClockSample, DecisionResponse, DispatchKind, ExecutionPolicy, Host, MetricDirection,
            Observation, OperationPin, PinnedSubrun, PublicationAdapter, SuspendInitiateOutcome,
            SuspendResumeOutcome, WatchObservation, builtin_bench, builtin_review, builtin_subrun,
            sign_bench_attestation, verify_bench_attestation,
        },
    },
    storage::{DecisionKey, EffectRequest, SuspendWaitRecord},
};
use afl_ir::trust::{self, EffectClass as AflEffect};
use ed25519_dalek::{SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::local_git::binding_error;
use super::{
    LoadedPin, Result, State, digest, host, io_failure, local_git, open_regular, provider,
    publication, refused,
};

const BENCH_RUN_SUITE: &str = "@af/bench@1.run_suite@1";
const BENCH_RUN_PATCH: &str = "@af/bench@1.run_patch@1";
const BENCH_EVALUATE_DELTA: &str = "@af/bench@1.evaluate_delta@1";
const BENCH_PATCH_INPUTS: &str = "patch-inputs";
const BENCH_INCREMENTAL_PATCH: &str = "incremental.diff";
const BENCH_CUMULATIVE_PATCH: &str = "cumulative.diff";
const NOTIFY: &str = "@std/notify@1.send@1";
const ANOMALY_SCAN: &str = "@ext/af_anomaly_obs@1.scan@1";
const ANOMALY_MIRROR: &str = "/run/af-anomaly-obs/telemetry.json";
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
    codex_subscriptions: BTreeMap<String, provider::codex_subscription::Configuration>,
    #[serde(default)]
    antigravity: BTreeMap<String, provider::antigravity::Configuration>,
    #[serde(default)]
    claude_subscriptions: BTreeMap<String, provider::claude_subscription::Configuration>,
    #[serde(default)]
    local_repositories: BTreeMap<String, local_git::Configuration>,
    #[serde(default)]
    github_publication: BTreeMap<String, publication::Configuration>,
    #[serde(default)]
    readonly_github_repositories: BTreeSet<String>,
    #[serde(default)]
    readonly_github_gh: Option<PathBuf>,
    #[serde(default)]
    readonly_github_gh_config_dir: Option<PathBuf>,
    #[serde(default)]
    bench_harness: Option<BenchHarnessConfiguration>,
    #[serde(default)]
    clock_contracts: BTreeMap<String, ClockContract>,
    #[serde(default)]
    settlement_sources: BTreeMap<String, BTreeMap<String, PathBuf>>,
    #[serde(default)]
    local_worker: Option<LocalWorkerConfiguration>,
}

#[derive(Default)]
pub(super) struct AdmittedRepositories {
    pub(super) all: bool,
    pub(super) specific_lower: BTreeSet<String>,
}

impl AdmittedRepositories {
    pub(super) fn insert(&mut self, repo: &str) {
        self.specific_lower.insert(repo.to_ascii_lowercase());
    }

    pub(super) fn record_subscription_scope(
        &mut self,
        repository: Option<&str>,
        allowed_repositories: &BTreeSet<String>,
    ) {
        match repository {
            Some(repo) => {
                if allowed_repositories.is_empty()
                    || allowed_repositories
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(repo))
                {
                    self.insert(repo);
                }
            }
            None => {
                if allowed_repositories.is_empty() {
                    self.all = true;
                } else {
                    for repo in allowed_repositories {
                        self.insert(repo);
                    }
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LocalWorkerConfiguration {
    pub(super) work_dir: PathBuf,
    #[serde(default)]
    pub(super) placement_labels: BTreeSet<String>,
    #[serde(default = "default_true")]
    pub(super) ready: bool,
    #[serde(default)]
    pub(super) not_ready_reason: Option<String>,
}

fn default_true() -> bool {
    true
}

impl Configuration {
    pub(super) fn default_for_profiles() -> Self {
        Self {
            clock: ClockCalibration {
                max_slew_ppm: 100_500,
                utc_error_ms: 50,
            },
            run_ceiling: Allowance {
                cost_microusd: 0,
                tokens: 20_000_000,
            },
            connectors: BTreeMap::new(),
            providers: BTreeMap::new(),
            codex_subscriptions: BTreeMap::new(),
            antigravity: BTreeMap::new(),
            claude_subscriptions: BTreeMap::new(),
            local_repositories: BTreeMap::new(),
            github_publication: BTreeMap::new(),
            readonly_github_repositories: BTreeSet::new(),
            readonly_github_gh: None,
            readonly_github_gh_config_dir: None,
            bench_harness: None,
            clock_contracts: BTreeMap::new(),
            settlement_sources: BTreeMap::new(),
            local_worker: None,
        }
    }

    #[cfg(test)]
    pub(super) fn provider_config(&self, id: &str) -> Option<&provider::Configuration> {
        self.providers.get(id)
    }

    pub(super) fn antigravity_explicit(
        &self,
        alias: &str,
    ) -> Option<&provider::antigravity::Configuration> {
        self.antigravity.get(alias)
    }

    pub(super) fn codex_subscription_explicit(
        &self,
        alias: &str,
    ) -> Option<&provider::codex_subscription::Configuration> {
        self.codex_subscriptions.get(alias)
    }

    pub(super) fn merge_local_repositories(
        &mut self,
        drop_ins: BTreeMap<String, local_git::Configuration>,
    ) -> Result<()> {
        for (slug, config) in drop_ins {
            if self.local_repositories.contains_key(&slug) {
                return Err(refused(format!(
                    "repository profile slug `{slug}` in repositories.d conflicts with existing [execution.local_repositories] entry in host admission"
                )));
            }
            self.local_repositories.insert(slug, config);
        }
        Ok(())
    }

    pub(super) fn local_repositories(&self) -> &BTreeMap<String, local_git::Configuration> {
        &self.local_repositories
    }

    pub(super) fn admitted_repositories(&self) -> AdmittedRepositories {
        let mut admitted = AdmittedRepositories::default();
        for repo in self.github_publication.keys() {
            admitted.insert(repo);
        }
        for repo in self.local_repositories.keys() {
            admitted.insert(repo);
        }
        for repo in &self.readonly_github_repositories {
            admitted.insert(repo);
        }
        for repo in self.settlement_sources.keys() {
            admitted.insert(repo);
        }
        for connector in self.connectors.values() {
            for repo in &connector.repositories {
                admitted.insert(repo);
            }
        }
        for provider in self.providers.values() {
            for repo in provider.repositories() {
                admitted.insert(repo);
            }
        }
        if let Some(harness) = &self.bench_harness {
            for repo in &harness.repositories {
                admitted.insert(repo);
            }
        }
        for sub in self.codex_subscriptions.values() {
            admitted
                .record_subscription_scope(sub.repository.as_deref(), &sub.allowed_repositories);
        }
        for agy in self.antigravity.values() {
            admitted
                .record_subscription_scope(agy.repository.as_deref(), &agy.allowed_repositories);
        }
        for claude in self.claude_subscriptions.values() {
            admitted.insert(claude.repository());
        }
        admitted
    }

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) result_schema: Option<Value>,
    pub(super) ceiling: Allowance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) clock_contract: Option<ClockContract>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) require_clock_contract: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gateway: Option<CallbackGateway>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CallbackGateway {
    database: PathBuf,
    max_total_stored_bytes: u64,
    max_clock_width_ms: u64,
}

impl CallbackGateway {
    fn open(&self) -> Result<rusqlite::Connection> {
        host::require_canonical(&self.database, "AFL callback gateway database")?;
        if self.max_clock_width_ms == 0 || self.max_total_stored_bytes == 0 {
            return Err(refused("invalid AFL callback gateway declaration"));
        }
        #[cfg(not(test))]
        host::check_root_directories(&self.database)?;
        let file = open_regular(&self.database)?;
        let metadata = file.metadata().map_err(io_failure)?;
        if !cfg!(test) && (metadata.uid() != 0 || metadata.mode() & 0o022 != 0) {
            return Err(refused(
                "AFL callback gateway requires a host-controlled database",
            ));
        }
        afl_callback::attach(&self.database).map_err(refused)
    }
}

struct RegisteredConnector<'a> {
    connector: Connector,
    declaration: &'a ConnectorConfiguration,
    state: &'a State,
    clock: ClockCalibration,
    max_slew_ppm: u32,
}

impl RegisteredConnector<'_> {
    fn gateway(&self, call: &Call<'_>) -> reducer::Result<&CallbackGateway> {
        self.declaration
            .gateway
            .as_ref()
            .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))
    }

    fn callback_access<T>(
        &self,
        call: &Call<'_>,
        access: impl FnOnce(
            &CallbackGateway,
            rusqlite::Connection,
        ) -> std::result::Result<T, afl_callback::Error>,
    ) -> reducer::Result<T> {
        let gateway = self.gateway(call)?;
        let unavailable = || reducer::Error::UncertainDispatch {
            frame: call.frame.as_str().into(),
            source: Box::new(reducer::Error::Invalid("callback gateway access")),
        };
        let store = gateway.open().map_err(|_| unavailable())?;
        access(gateway, store).map_err(|error| match error {
            afl_callback::Error::PayloadTooLarge { .. } => {
                af_connector::Error::InvalidResult.into()
            }
            _ => unavailable(),
        })
    }
}

impl Adapter for RegisteredConnector<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        #[cfg(test)]
        log_monitor_invocation(effect)?;
        #[cfg(test)]
        return super::tests::ObservedConnector(&self.connector).dispatch(call, effect);
        #[cfg(not(test))]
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
        let mut mounts = Vec::new();
        if call.operation == ANOMALY_SCAN {
            if !cfg!(target_os = "linux") {
                return Err(af_connector::Error::ConfinementUnavailable.into());
            }
            let path = Path::new(ANOMALY_MIRROR);
            host::check_root_directories(path)
                .map_err(|_| reducer::Error::Invalid("anomaly mirror directory ownership"))?;
            let metadata =
                fs::symlink_metadata(path).map_err(|_| af_connector::Error::MountUnavailable)?;
            if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return Err(reducer::Error::Invalid("anomaly mirror file ownership"));
            }
            mounts.push(ReadOnlyMount::file("af-anomaly-telemetry", path.into())?);
        }
        let reply = self.connector.invoke_watch_with_ro_mounts(
            Invocation {
                operation: call.operation,
                arguments: call.arguments.clone(),
                mounts: Vec::new(),
                resource: None,
                permit: None,
                timeout: call.timeout,
                cancellation: call.cancellation,
            },
            mounts,
        )?;
        let completed_at = self.clock.read(self.max_slew_ppm)?.evidence;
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

    fn prepare_suspend_wait(
        &self,
        call: &Call<'_>,
        wait: &SuspendWaitRecord,
    ) -> reducer::Result<()> {
        self.connector
            .validate_arguments(call.operation, call.arguments)?;
        let anchor =
            u64::try_from(wait.deadline_anchor_utc_hi_ms).map_err(|_| reducer::Error::Deadline)?;
        self.callback_access(call, |gateway, mut store| {
            let horizon = RetentionHorizon {
                deadline_anchor_utc_hi_ms: anchor,
                reconcile_timeout_ms: wait.reconcile_timeout_ms,
                cancel_grace_ms: 0,
                grace_g_ms: 0,
                max_clock_width_ms: gateway.max_clock_width_ms,
                max_slew_ppm: u64::from(self.max_slew_ppm),
            };
            afl_callback::register_wait_token(
                &mut store,
                &wait.host_wait_token,
                anchor,
                horizon.retain_until_utc_ms()?,
                gateway.max_total_stored_bytes,
            )
        })
    }

    fn initiate_suspend_wait(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        wait: &SuspendWaitRecord,
    ) -> reducer::Result<SuspendInitiateOutcome> {
        self.gateway(call)?;
        let result = self.connector.initiate_wait(
            Invocation {
                operation: call.operation,
                arguments: call.arguments.clone(),
                mounts: Vec::new(),
                resource: None,
                permit: None,
                timeout: call.timeout,
                cancellation: call.cancellation,
            },
            WaitIdentity {
                host_wait_token: &wait.host_wait_token,
                idempotency_key: &effect.idempotency_key,
                deadline_anchor_utc_hi_ms: wait.deadline_anchor_utc_hi_ms,
            },
        )?;
        Ok(result.map_or(
            SuspendInitiateOutcome::Suspended,
            SuspendInitiateOutcome::Completed,
        ))
    }

    fn poll_suspend_wait(
        &self,
        call: &Call<'_>,
        _effect: &EffectRequest,
        wait: &SuspendWaitRecord,
    ) -> reducer::Result<SuspendResumeOutcome> {
        let deadline = wait
            .suspend_deadline_utc_hi_ms
            .unwrap_or(wait.deadline_anchor_utc_hi_ms);
        let payload = self.callback_access(call, |_, store| {
            afl_callback::wait_callback(
                &store,
                &wait.host_wait_token,
                deadline,
                self.declaration.operation.max_result_bytes,
            )
        })?;
        let Some(payload) = payload else {
            return Ok(SuspendResumeOutcome::Pending);
        };
        let value =
            serde_json::from_slice(&payload).map_err(|_| af_connector::Error::InvalidResult)?;
        self.connector.validate_result(call.operation, &value)?;
        Ok(SuspendResumeOutcome::Completed(value))
    }
}

impl ConnectorConfiguration {
    fn declaration(&self, operation: &str) -> Result<OperationPin> {
        if self.operation.name != operation
            || !matches!(
                self.operation.effect_class,
                EffectClass::Pure | EffectClass::ReadOnly
            )
            || self.authority_instance_id.is_empty()
            || !self.result_schema.as_ref().is_some_and(Value::is_object)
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
        if operation == ANOMALY_SCAN
            && (self.operation.effect_class != EffectClass::ReadOnly
                || self.repositories.len() != 1)
        {
            return Err(refused(
                "AFL anomaly observer requires read-only registration for one repository",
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

    pub(super) fn verify_executable(&self) -> Result<()> {
        verify_executable_file(&self.executable, &self.executable_digest)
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

    pub(super) fn verify_executable_and_descriptor(&self) -> Result<()> {
        self.verify_executable()?;
        let placeholder = serde_json::json!({});
        Operation::new(self.operation.clone(), &placeholder).map_err(refused)?;
        Ok(())
    }

    pub(super) fn connector(&self) -> Result<Connector> {
        let result_schema = self
            .result_schema
            .as_ref()
            .ok_or_else(|| refused(af_connector::Error::InvalidDeclaration))?;
        self.connector_with_result(result_schema)
    }

    pub(super) fn connector_with_result(&self, result: &Value) -> Result<Connector> {
        self.verify_executable()?;
        let operation = Operation::new(self.operation.clone(), result).map_err(refused)?;
        Connector::new(self.executable.clone(), self.protocol.clone(), [operation]).map_err(refused)
    }
}

fn is_bench_harness_op(operation: &str) -> bool {
    matches!(operation, BENCH_RUN_SUITE | BENCH_RUN_PATCH)
}

pub(super) fn verify_executable_file(executable: &Path, expected_digest: &str) -> Result<()> {
    host::require_canonical(executable, "AFL connector executable")?;
    #[cfg(not(test))]
    host::check_root_directories(executable)?;
    let mut file = open_regular(executable)?;
    let metadata = file.metadata().map_err(io_failure)?;
    if !cfg!(test) && metadata.uid() != 0 {
        return Err(refused(format!(
            "AFL connector requires a host-controlled executable: '{}' is owned by uid {}, expected uid 0",
            executable.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "AFL connector requires a host-controlled executable: '{}' has mode {:04o} (group/world writable)",
            executable.display(),
            metadata.mode() & 0o7777
        )));
    }
    if metadata.mode() & 0o111 == 0 {
        return Err(refused(format!(
            "AFL connector requires a host-controlled executable: '{}' has mode {:04o} (not executable)",
            executable.display(),
            metadata.mode() & 0o7777
        )));
    }
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let len = file.read(&mut buffer).map_err(io_failure)?;
        if len == 0 {
            break;
        }
        hash.update(&buffer[..len]);
    }
    let actual = format!("sha256:{}", af_contracts::hex::encode(&hash.finalize()));
    if actual != expected_digest {
        return Err(refused(
            "AFL connector executable digest differs from the host declaration",
        ));
    }
    Ok(())
}

fn parse_ed25519_verifying_key(encoded: &str) -> Result<[u8; 32]> {
    let key_hex = encoded
        .strip_prefix("ed25519:")
        .ok_or_else(|| refused("benchmark harness verifying_key must use ed25519:<hex>"))?;
    if key_hex.len() != 64
        || !key_hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(refused("invalid benchmark harness Ed25519 verifying_key"));
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key_hex[index * 2..index * 2 + 2], 16)
            .map_err(|_| refused("invalid benchmark harness Ed25519 verifying_key"))?;
    }
    let key = VerifyingKey::from_bytes(&bytes)
        .map_err(|_| refused("invalid benchmark harness Ed25519 verifying_key"))?;
    if key.is_weak() {
        return Err(refused("weak benchmark harness Ed25519 verifying_key"));
    }
    if key
        .to_montgomery()
        .to_edwards(bytes[31] >> 7)
        .is_none_or(|point| point.compress().to_bytes() != bytes)
    {
        return Err(refused(
            "non-canonical benchmark harness Ed25519 verifying_key",
        ));
    }
    Ok(bytes)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn validate_bench_signing_key(
    path: &Path,
    expected_verifying_key: &[u8; 32],
) -> Result<(PathBuf, [u8; 32])> {
    let invalid = || refused("invalid benchmark harness host signing key");
    if !path.is_absolute() {
        return Err(invalid());
    }
    let canonical = host::canonicalize(path).map_err(io_failure)?;
    if canonical != path {
        return Err(invalid());
    }
    #[cfg(not(test))]
    {
        let parent = canonical.parent().ok_or_else(invalid)?;
        if let Ok(metadata) = fs::symlink_metadata(parent)
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0
        {
            host::check_root_directories(parent)?;
        } else {
            host::check_root_directories(&canonical)?;
        }
    }
    let file = open_regular(&canonical)?;
    let metadata = file.metadata().map_err(io_failure)?;
    if metadata.uid() != nix::unistd::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(refused(
            "benchmark harness signing key must be owner-only (0600 or 0400)",
        ));
    }
    let mut raw = Vec::new();
    file.take(129).read_to_end(&mut raw).map_err(io_failure)?;
    let seed: [u8; 32] = if raw.len() == 32 {
        raw.try_into().map_err(|_| invalid())?
    } else {
        let trimmed = std::str::from_utf8(&raw).map_err(|_| invalid())?.trim();
        let hex = trimmed.strip_prefix("ed25519:").unwrap_or(trimmed);
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut bytes = [0u8; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte =
                u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
        }
        bytes
    };
    let signing = SigningKey::from_bytes(&seed);
    if signing.verifying_key().to_bytes() != *expected_verifying_key {
        return Err(refused(
            "benchmark harness signing key does not match declared verifying_key",
        ));
    }
    Ok((canonical, seed))
}

fn validate_trust_boundary(
    executable: &Path,
    candidate_executable: Option<&Path>,
    signing_key: Option<&Path>,
    state_dir: &Path,
    repository_roots: &BTreeMap<String, PathBuf>,
    artifact_directory: Option<&Path>,
    toolchain_directories: &[PathBuf],
) -> Result<()> {
    let mut candidate_paths: Vec<PathBuf> = Vec::new();
    for root in repository_roots.values() {
        candidate_paths.push(fs::canonicalize(root).unwrap_or_else(|_| root.clone()));
    }
    if let Some(dir) = artifact_directory {
        candidate_paths.push(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
    }
    for dir in toolchain_directories {
        candidate_paths.push(fs::canonicalize(dir).unwrap_or_else(|_| dir.clone()));
    }
    candidate_paths.push(fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf()));

    for candidate in &candidate_paths {
        if paths_overlap(executable, candidate) {
            return Err(refused(
                "benchmark harness executable must be isolated from candidate-accessible paths",
            ));
        }
        if let Some(cand_exe) = candidate_executable
            && paths_overlap(cand_exe, candidate)
        {
            return Err(refused(
                "benchmark candidate executable must be isolated from candidate-accessible paths",
            ));
        }
        if let Some(key) = signing_key
            && paths_overlap(key, candidate)
        {
            return Err(refused(
                "benchmark harness signing key must be isolated from candidate-accessible paths",
            ));
        }
    }
    if let Some(key) = signing_key
        && paths_overlap(key, executable)
    {
        return Err(refused(
            "benchmark harness signing key must not overlap with harness executable",
        ));
    }
    if let Some(cand_exe) = candidate_executable {
        if paths_overlap(cand_exe, executable) {
            return Err(refused(
                "benchmark candidate executable must not overlap with trusted evaluator executable",
            ));
        }
        if let Some(key) = signing_key
            && paths_overlap(key, cand_exe)
        {
            return Err(refused(
                "benchmark harness signing key must not overlap with candidate executable",
            ));
        }
    }
    Ok(())
}

fn benchmark_commit(value: &Value) -> reducer::Result<&str> {
    value
        .as_str()
        .and_then(|value| value.strip_prefix("sha1:"))
        .filter(|oid| {
            oid.len() == 40
                && oid
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or(reducer::Error::Invalid("invalid benchmark commit ID"))
}

fn benchmark_diff_ref(output: &Value) -> reducer::Result<(&str, afl_ir::value::ArtifactRef<'_>)> {
    let raw = output
        .get("cumulative_diff_ref")
        .filter(|value| !value.is_null())
        .unwrap_or(&output["diff_ref"])
        .as_str()
        .ok_or(reducer::Error::Invalid(
            "missing cumulative benchmark diff ref",
        ))?;
    let reference = afl_ir::value::ArtifactRef::parse(raw)
        .filter(|reference| reference.media_type == "text/x-patch")
        .ok_or(reducer::Error::Invalid(
            "invalid cumulative benchmark diff ref",
        ))?;
    Ok((raw, reference))
}

/// Compute the canonical `report_digest` on the trusted host from the evaluator's own
/// measurement report, excluding any prior untrusted `report_digest` or `harness_attestation`.
fn compute_trusted_report_digest(
    run_id: &str,
    frame: &str,
    operation: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> reducer::Result<String> {
    let mut measurement = output
        .as_object()
        .ok_or(reducer::Error::Invalid("benchmark output object"))?
        .clone();
    measurement.remove("report_digest");
    measurement.remove("harness_attestation");
    let preimage = serde_json::json!({
        "schema": "afl/bench-evaluator-report@1",
        "operation": operation,
        "run_id": run_id,
        "frame": frame,
        "arguments": arguments,
        "metric_direction": metric_direction.as_str(),
        "measurement": measurement,
    });
    let canonical = afl_ir::binding::canonical(&preimage)
        .map_err(|_| reducer::Error::Invalid("invalid benchmark measurement report"))?;
    Ok(digest(canonical.as_bytes()))
}

fn binding_io_error(error: io::Error) -> reducer::Error {
    binding_error(io_failure(error))
}

fn benchmark_file_error(
    error: super::Failure,
    detail: &'static str,
    program_started: bool,
) -> reducer::Error {
    if !program_started && error.unavailable {
        binding_error(error)
    } else {
        reducer::Error::Invalid(detail)
    }
}

fn benchmark_mount_error(error: af_connector::Error) -> reducer::Error {
    match error {
        error @ af_connector::Error::MountUnavailable => {
            reducer::Error::HostUnavailable(error.to_string())
        }
        error => reducer::Error::Connector(error),
    }
}

/// Host declaration for `@af/bench@1.run_suite@1` and `@af/bench@1.run_patch@1`.
///
/// Strict two-boundary trust split:
/// - **Boundary A (Untrusted Candidate Sandbox)**: when `candidate_executable` is
///   configured, it runs in a dedicated confined child process (`bwrap` / Seatbelt) with a
///   cleared environment, read-only `repo`/`patch`/`toolchain` mounts, an isolated
///   per-invocation `0700` writable `work` directory, NO `artifact_out` mount, NO inherited
///   RPC descriptors, and NO access to `signing_key` or the trusted evaluator `executable`.
/// - **Boundary B (Trusted Evaluator & Host Attester)**: `executable` runs in a separate
///   confined process with `artifact_out` mounted read-write. Patch trials expose the
///   verified repository as the measurement source and the canonical cumulative diff as a
///   read-only input. Suite runs may expose read-only `work`.
///   On the host, `BenchHarnessAdapter`
///   inspects the verified origin-to-candidate diff to compute/verify
///   `touches_protected_paths`, commits verified artifacts from `artifact_out`, computes the
///   canonical `report_digest` from the trusted evaluator's measurement report, and signs
///   ONLY those trusted values with the host-only `signing_key`. When `signing_key` is `None`
///   (external attested harness), the host NEVER re-signs sandbox output and instead verifies
///   the external harness's Ed25519 signature directly.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BenchHarnessConfiguration {
    executable: PathBuf,
    pub(super) executable_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) candidate_executable: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) candidate_executable_digest: Option<String>,
    pub(super) authority_instance_id: String,
    pub(super) repositories: BTreeSet<String>,
    pub(super) verifying_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) signing_key: Option<PathBuf>,
    pub(super) protocol: Protocol,
    pub(super) run_suite: ToolDescriptor,
    pub(super) run_suite_result_schema: Value,
    pub(super) run_patch: ToolDescriptor,
    pub(super) run_patch_result_schema: Value,
    pub(super) ceiling: Allowance,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) metric_directions: BTreeMap<String, MetricDirection>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) repository_roots: BTreeMap<String, PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) artifact_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) toolchain_directories: Vec<PathBuf>,
}

impl BenchHarnessConfiguration {
    fn effective_mounts(
        &self,
        local_repo: Option<(&str, &local_git::Configuration)>,
    ) -> (BTreeMap<String, PathBuf>, Option<PathBuf>) {
        let mut repository_roots = self.repository_roots.clone();
        if let Some((repo_name, repo_cfg)) = local_repo {
            repository_roots
                .entry(repo_name.to_owned())
                .or_insert_with(|| repo_cfg.repository().to_path_buf());
        }
        let artifact_directory = self.artifact_directory.clone().or_else(|| {
            local_repo.and_then(|(_, repo_cfg)| repo_cfg.patch_directory().map(Path::to_path_buf))
        });
        (repository_roots, artifact_directory)
    }

    fn declaration(
        &self,
        operation: &str,
        local_repo: Option<(&str, &local_git::Configuration)>,
    ) -> Result<OperationPin> {
        if !is_bench_harness_op(operation)
            || self.run_suite.name != BENCH_RUN_SUITE
            || self.run_patch.name != BENCH_RUN_PATCH
            || !matches!(
                self.run_suite.effect_class,
                EffectClass::Pure | EffectClass::ReadOnly
            )
            || !matches!(
                self.run_patch.effect_class,
                EffectClass::Pure | EffectClass::ReadOnly
            )
            || self.authority_instance_id.is_empty()
            || self.candidate_executable.is_some() != self.candidate_executable_digest.is_some()
        {
            return Err(refused("invalid AFL benchmark harness declaration"));
        }
        let _ = parse_ed25519_verifying_key(&self.verifying_key)?;
        let (repository_roots, artifact_directory) = self.effective_mounts(local_repo);
        let mut effective = self.clone();
        effective.repository_roots = repository_roots;
        effective.artifact_directory = artifact_directory;
        Ok(OperationPin {
            // Earlier pins did not admit the evaluator's cumulative diff mount.
            adapter_digest: digest(
                &serde_json::to_vec(&(
                    "afl/benchmark-adapter@7",
                    effective,
                    local_repo.map(|(_, config)| config.git()),
                ))
                .map_err(refused)?,
            ),
            authority_instance_id: self.authority_instance_id.clone(),
            kind: DispatchKind::Local,
            ceiling: self.ceiling,
        })
    }

    fn adapter<'a>(
        &self,
        pin: &OperationPin,
        state_dir: PathBuf,
        local_repo: Option<(&str, &local_git::Configuration)>,
        trust: Option<(&'a VerifiedTrust, String)>,
    ) -> Result<BenchHarnessAdapter<'a>> {
        if self
            .declaration(BENCH_RUN_SUITE, local_repo)?
            .adapter_digest
            != pin.adapter_digest
        {
            return Err(refused(
                "AFL benchmark harness effective mounts differ from captured binding",
            ));
        }
        verify_executable_file(&self.executable, &self.executable_digest)?;
        if let (Some(cand_exe), Some(cand_digest)) = (
            self.candidate_executable.as_deref(),
            self.candidate_executable_digest.as_deref(),
        ) {
            verify_executable_file(cand_exe, cand_digest)?;
        }
        let verifying_key = parse_ed25519_verifying_key(&self.verifying_key)?;
        let signing_key = match &self.signing_key {
            Some(path) => {
                let (canonical, _seed) = validate_bench_signing_key(path, &verifying_key)?;
                Some(canonical)
            }
            None => None,
        };
        let (repository_roots, artifact_directory) = self.effective_mounts(local_repo);
        validate_trust_boundary(
            &self.executable,
            self.candidate_executable.as_deref(),
            signing_key.as_deref(),
            &state_dir,
            &repository_roots,
            artifact_directory.as_deref(),
            &self.toolchain_directories,
        )?;
        let run_suite = Operation::new(self.run_suite.clone(), &self.run_suite_result_schema)
            .map_err(refused)?;
        let run_patch = Operation::new(self.run_patch.clone(), &self.run_patch_result_schema)
            .map_err(refused)?;
        let connector = Connector::new(
            self.executable.clone(),
            self.protocol.clone(),
            [run_suite, run_patch],
        )
        .map_err(refused)?;
        Ok(BenchHarnessAdapter {
            connector,
            executable: self.executable.clone(),
            candidate_executable: self.candidate_executable.clone(),
            signing_key,
            anchor: BenchHarnessAnchor {
                verifying_key,
                adapter_digest: pin.adapter_digest.clone(),
                harness_integrity_digest: self.executable_digest.clone(),
                metric_directions: self.metric_directions.clone(),
            },
            trust,
            state_dir,
            git: local_repo
                .map_or(Path::new("/usr/bin/git"), |(_, config)| config.git())
                .to_owned(),
            repository_roots,
            artifact_directory,
            toolchain_directories: self.toolchain_directories.clone(),
        })
    }
}

/// Host-side benchmark adapter enforcing the strict two-boundary split between the
/// untrusted candidate sandbox (Boundary A) and the trusted evaluator & host attester
/// (Boundary B).
struct BenchHarnessAdapter<'a> {
    connector: Connector,
    executable: PathBuf,
    candidate_executable: Option<PathBuf>,
    signing_key: Option<PathBuf>,
    anchor: BenchHarnessAnchor,
    trust: Option<(&'a VerifiedTrust, String)>,
    state_dir: PathBuf,
    git: PathBuf,
    repository_roots: BTreeMap<String, PathBuf>,
    artifact_directory: Option<PathBuf>,
    toolchain_directories: Vec<PathBuf>,
}

fn benchmark_directory(path: &Path, detail: &'static str) -> reducer::Result<PathBuf> {
    let file_error = |error| benchmark_file_error(io_failure(error), detail, false);
    if !path.is_absolute()
        || host::canonicalize(path).map_err(file_error)? != path
        || !fs::metadata(path).map_err(file_error)?.is_dir()
    {
        return Err(reducer::Error::Invalid(detail));
    }
    Ok(path.to_path_buf())
}

impl BenchHarnessAdapter<'_> {
    fn resolve_repo(&self, call: &Call<'_>) -> reducer::Result<PathBuf> {
        let repo_ref = call
            .arguments
            .get("repo_ref")
            .and_then(Value::as_str)
            .ok_or(reducer::Error::Invalid("missing benchmark repo_ref"))?;
        let configured_root =
            self.repository_roots
                .get(repo_ref)
                .ok_or(reducer::Error::Invalid(
                    "missing admitted benchmark repository mount",
                ))?;
        benchmark_directory(
            configured_root,
            "invalid admitted benchmark repository mount",
        )
    }

    fn resolve_toolchain_mounts(&self, call_dir: &Path) -> reducer::Result<Vec<ReadOnlyMount>> {
        let mut mounts = Vec::with_capacity(self.toolchain_directories.len());
        for (index, dir) in self.toolchain_directories.iter().enumerate() {
            let canonical =
                benchmark_directory(dir, "invalid admitted benchmark toolchain directory")?;
            if paths_overlap(&canonical, call_dir) {
                return Err(reducer::Error::Invalid(
                    "benchmark toolchain overlaps private invocation files",
                ));
            }
            mounts.push(
                ReadOnlyMount::directory(format!("toolchain_{index}"), canonical)
                    .map_err(benchmark_mount_error)?,
            );
        }
        Ok(mounts)
    }

    fn resolve_patch_mounts(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        call_dir: &Path,
    ) -> reducer::Result<(UnixMount, ReadOnlyMount, Vec<u8>)> {
        let patch_ref = call
            .arguments
            .get("patch_ref")
            .and_then(Value::as_str)
            .ok_or(reducer::Error::Invalid("missing benchmark patch_ref"))?;
        let reference = afl_ir::value::ArtifactRef::parse(patch_ref)
            .ok_or(reducer::Error::Invalid("invalid benchmark patch_ref"))?;
        if reference.size > af_connector::MAX_DIFF as u64 {
            return Err(reducer::Error::Invalid(
                "benchmark patch artifact exceeds size limit",
            ));
        }
        let digest_hex = super::digest_name(reference.digest)
            .map_err(|_| reducer::Error::Invalid("invalid benchmark patch_ref digest"))?;
        let run_hash = digest(effect.run_id.as_bytes());
        let run_hash = run_hash.trim_start_matches("sha256:");
        let mut candidates = vec![
            self.state_dir
                .join(format!("local-patch-{run_hash}-{digest_hex}")),
            self.state_dir
                .join(format!("local-diff-{run_hash}-{digest_hex}")),
        ];
        if let Some(dir) = &self.artifact_directory {
            let canonical_dir = benchmark_directory(dir, "invalid benchmark artifact directory")?;
            candidates.push(canonical_dir.join(digest_hex));
        }
        let missing = || reducer::Error::HostUnavailable("missing benchmark patch artifact".into());
        let noncanonical = || reducer::Error::Invalid("non-canonical benchmark patch artifact");
        let unreadable =
            |error| benchmark_file_error(error, "unreadable benchmark patch artifact", false);
        let patch_path = candidates
            .into_iter()
            .find_map(|path| match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() => Some(Err(noncanonical())),
                Ok(_) => Some(Ok(path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => Some(Err(unreadable(io_failure(error)))),
            })
            .transpose()?
            .ok_or_else(missing)?;
        let canonical_patch = fs::canonicalize(&patch_path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                missing()
            } else {
                unreadable(io_failure(error))
            }
        })?;
        if canonical_patch != patch_path {
            return Err(noncanonical());
        }
        let source_file = open_regular(&canonical_patch).map_err(unreadable)?;
        let mut bytes = Vec::new();
        source_file
            .take(reference.size.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| unreadable(io_failure(error)))?;
        if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
            return Err(reducer::Error::Invalid(
                "benchmark patch artifact digest mismatch",
            ));
        }
        // Materialize an immutable 0400 snapshot inside the private 0700 per-call directory
        // and derive both the SCM_RIGHTS FD (freshly opened at offset 0) and the mounted
        // patch path from this exact snapshot.
        let patch_inputs = call_dir.join(BENCH_PATCH_INPUTS);
        fs::create_dir(&patch_inputs).map_err(binding_io_error)?;
        let snapshot_path = patch_inputs.join(BENCH_INCREMENTAL_PATCH);
        {
            let mut snapshot_writer = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&snapshot_path)
                .map_err(binding_io_error)?;
            snapshot_writer
                .write_all(&bytes)
                .and_then(|()| snapshot_writer.sync_all())
                .map_err(binding_io_error)?;
        }
        fs::set_permissions(&snapshot_path, fs::Permissions::from_mode(0o400))
            .map_err(binding_io_error)?;
        let canonical_snapshot = fs::canonicalize(&snapshot_path).map_err(binding_io_error)?;
        let snapshot_file = open_regular(&canonical_snapshot)
            .map_err(|error| benchmark_file_error(error, "unreadable patch snapshot", false))?;
        let mount_ref = if patch_ref.len() <= 128 {
            Some(patch_ref.to_owned())
        } else {
            Some(reference.digest.to_owned())
        };
        let unix_mount = UnixMount::bind(
            "patch".into(),
            reference.digest.to_owned(),
            reference.size,
            mount_ref,
            snapshot_file,
        )
        .map_err(benchmark_mount_error)?;
        let ro_mount =
            ReadOnlyMount::file("patch", canonical_snapshot).map_err(benchmark_mount_error)?;
        Ok((unix_mount, ro_mount, bytes))
    }

    fn lineage_path(&self, call: &Call<'_>, effect: &EffectRequest, commit: &str) -> PathBuf {
        let scope = serde_json::json!([
            &effect.run_id,
            &call.arguments["repo_ref"],
            &call.arguments["origin_base_sha"],
            commit
        ]);
        let key = digest(scope.to_string().as_bytes());
        self.state_dir
            .join(format!("benchmark-diff-v1-{}", &key["sha256:".len()..]))
    }

    fn prior_diff(path: &Path, program_started: bool) -> reducer::Result<Option<Vec<u8>>> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(benchmark_file_error(
                    io_failure(error),
                    "unreadable benchmark predecessor",
                    program_started,
                ));
            }
            Ok(_) => {}
        }
        let mut bytes = Vec::new();
        open_regular(path)
            .map_err(|error| {
                benchmark_file_error(error, "invalid benchmark predecessor", program_started)
            })?
            .take(af_connector::MAX_DIFF as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                benchmark_file_error(
                    io_failure(error),
                    "unreadable benchmark predecessor",
                    program_started,
                )
            })?;
        if bytes.len() > af_connector::MAX_DIFF {
            return Err(reducer::Error::Invalid("oversized benchmark predecessor"));
        }
        Ok(Some(bytes))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_trial(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        repo: &Path,
        scratch: &Path,
        patch: &[u8],
        deadline: Instant,
        started: &mut bool,
    ) -> reducer::Result<(BenchmarkTree, Vec<u8>)> {
        let origin = benchmark_commit(&call.arguments["origin_base_sha"])?;
        let base = benchmark_commit(&call.arguments["base_ref"])?;
        let prior_diff = if base == origin {
            None
        } else {
            Self::prior_diff(&self.lineage_path(call, effect, base), false)?
        };
        let pack_base = if prior_diff.is_some() { origin } else { base };
        local_git::verify_program(&self.git).map_err(|error| {
            benchmark_file_error(error, "invalid benchmark Git executable", false)
        })?;
        *started = true;
        let capture_pack = |base| {
            af_source_git::Repo::open(repo, Path::new("/dev/null"))
                .capture_commit_snapshot_pack(
                    &self.git,
                    origin,
                    base,
                    af_connector::MAX_PACK,
                    deadline,
                    call.cancellation,
                )
                .map_err(|error| {
                    reducer::Error::Reference(format!("benchmark commit capture: {error}"))
                })
                .map(|(_, pack)| pack)
        };
        let pack = capture_pack(pack_base)?;
        // Local consumers replay the cumulative diff from the origin. Keeping
        // only that snapshot also keeps the rematerialized history boundary exact.
        let origin_pack = if pack_base == origin {
            pack.clone()
        } else {
            capture_pack(origin)?
        };
        let trial = BenchmarkTree::prepare(
            self.git.clone(),
            scratch.to_owned(),
            origin.to_owned(),
            BenchmarkInput {
                base,
                pack,
                prior_diff: prior_diff.as_deref(),
                patch,
            },
            deadline,
            call.cancellation,
        )?;
        Ok((trial, origin_pack))
    }

    fn read_output_artifacts(
        &self,
        operation: &str,
        output: &Value,
        artifact_out_dir: &Path,
    ) -> reducer::Result<BTreeMap<String, Vec<u8>>> {
        let obj = output
            .as_object()
            .ok_or(reducer::Error::Invalid("benchmark output object"))?;
        let mut refs: Vec<(&str, u64)> = Vec::new();
        match operation {
            BENCH_RUN_SUITE => {
                for (field, limit) in [
                    ("tree_ref", af_connector::MAX_PACK as u64),
                    ("empty_diff_ref", af_connector::MAX_DIFF as u64),
                    ("profile_ref", af_connector::MAX_DIFF as u64),
                ] {
                    let raw =
                        obj.get(field)
                            .and_then(Value::as_str)
                            .ok_or(reducer::Error::Invalid(
                                "missing benchmark output artifact ref",
                            ))?;
                    refs.push((raw, limit));
                }
                for (field, limit) in [
                    ("cumulative_diff_ref", af_connector::MAX_DIFF as u64),
                    ("diff_ref", af_connector::MAX_DIFF as u64),
                ] {
                    if let Some(val) = obj.get(field).filter(|v| !v.is_null()) {
                        let raw = val.as_str().ok_or(reducer::Error::Invalid(
                            "invalid benchmark output artifact ref",
                        ))?;
                        refs.push((raw, limit));
                    }
                }
            }
            BENCH_RUN_PATCH => {
                let tree_raw =
                    obj.get("tree_ref")
                        .and_then(Value::as_str)
                        .ok_or(reducer::Error::Invalid(
                            "missing benchmark output artifact ref",
                        ))?;
                refs.push((tree_raw, af_connector::MAX_PACK as u64));
                let mut saw_diff = false;
                for (field, limit) in [
                    ("diff_ref", af_connector::MAX_DIFF as u64),
                    ("cumulative_diff_ref", af_connector::MAX_DIFF as u64),
                ] {
                    if let Some(val) = obj.get(field).filter(|v| !v.is_null()) {
                        let raw = val.as_str().ok_or(reducer::Error::Invalid(
                            "invalid benchmark output artifact ref",
                        ))?;
                        refs.push((raw, limit));
                        saw_diff = true;
                    }
                }
                if !saw_diff {
                    return Err(reducer::Error::Invalid(
                        "missing benchmark output diff artifact ref",
                    ));
                }
                for (field, limit) in [
                    ("profile_ref", af_connector::MAX_DIFF as u64),
                    ("empty_diff_ref", af_connector::MAX_DIFF as u64),
                ] {
                    if let Some(val) = obj.get(field).filter(|v| !v.is_null()) {
                        let raw = val.as_str().ok_or(reducer::Error::Invalid(
                            "invalid benchmark output artifact ref",
                        ))?;
                        refs.push((raw, limit));
                    }
                }
            }
            _ => return Err(reducer::Error::Invalid("unexpected benchmark operation")),
        }

        // Verify every staged artifact before committing any of them into the host store.
        let mut verified: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (raw_ref, max_size) in refs {
            let reference = afl_ir::value::ArtifactRef::parse(raw_ref).ok_or(
                reducer::Error::Invalid("invalid benchmark output artifact ref"),
            )?;
            if reference.size > max_size {
                return Err(reducer::Error::Invalid(
                    "benchmark output artifact exceeds size limit",
                ));
            }
            let digest_hex = super::digest_name(reference.digest)
                .map_err(|_| reducer::Error::Invalid("invalid benchmark output artifact digest"))?;
            let staged_path = artifact_out_dir.join(digest_hex);
            let file = open_regular(&staged_path)
                .map_err(|_| reducer::Error::Invalid("missing staged benchmark output artifact"))?;
            let mut bytes = Vec::new();
            file.take(reference.size.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|_| {
                    reducer::Error::Invalid("unreadable staged benchmark output artifact")
                })?;
            if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
                return Err(reducer::Error::Invalid(
                    "staged benchmark output artifact digest mismatch",
                ));
            }
            verified.entry(digest_hex.to_owned()).or_insert(bytes);
        }

        Ok(verified)
    }

    fn commit_output_artifacts(&self, verified: BTreeMap<String, Vec<u8>>) -> reducer::Result<()> {
        let host_artifact_dir = self
            .artifact_directory
            .as_ref()
            .ok_or(reducer::Error::Invalid(
                "missing benchmark artifact directory",
            ))?;
        let canonical_host_dir = fs::canonicalize(host_artifact_dir)
            .map_err(|_| reducer::Error::Invalid("invalid benchmark artifact directory"))?;
        if !host_artifact_dir.is_absolute()
            || canonical_host_dir != *host_artifact_dir
            || !canonical_host_dir.is_dir()
        {
            return Err(reducer::Error::Invalid(
                "invalid benchmark artifact directory",
            ));
        }

        // Atomically commit each verified artifact to <artifact_dir>/<sha256_hex>.
        for (digest_hex, bytes) in verified {
            let mut tmp = tempfile::Builder::new()
                .prefix(".bench-artifact-")
                .tempfile_in(&canonical_host_dir)
                .map_err(|_| reducer::Error::Invalid("failed to stage host benchmark artifact"))?;
            tmp.as_file_mut()
                .write_all(&bytes)
                .and_then(|()| tmp.as_file().sync_all())
                .map_err(|_| reducer::Error::Invalid("failed to write host benchmark artifact"))?;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o444))
                .map_err(|_| reducer::Error::Invalid("failed to set artifact permissions"))?;
            tmp.persist(canonical_host_dir.join(digest_hex))
                .map_err(|_| reducer::Error::Invalid("failed to commit host benchmark artifact"))?;
        }
        Ok(())
    }

    fn dispatch_bench(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        started: &mut bool,
    ) -> reducer::Result<Value> {
        if call.pin.kind != DispatchKind::Local
            || call.provider.is_some()
            || !is_bench_harness_op(call.operation)
        {
            return Err(reducer::Error::Invalid("local connector dispatch class"));
        }
        if call.pin.adapter_digest != self.anchor.adapter_digest {
            return Err(reducer::Error::Invalid(
                "benchmark harness pin does not match captured effective binding",
            ));
        }
        let metric = call
            .arguments
            .get("metric")
            .and_then(Value::as_str)
            .ok_or(reducer::Error::Invalid("missing benchmark metric"))?;
        let metric_direction = self.anchor.metric_direction(metric)?;
        if let Some(obj) = call.arguments.as_object() {
            for forbidden in [
                "_signing_key",
                "_signing_key_path",
                "_attestation_key",
                "_attestation_channel",
                "harness_attestation",
            ] {
                if obj.contains_key(forbidden) {
                    return Err(reducer::Error::Invalid(
                        "forbidden benchmark attestation control argument",
                    ));
                }
            }
        }
        // Private 0700 per-call temp dir kept alive for the entire two-boundary invocation.
        let call_dir = tempfile::Builder::new()
            .prefix("af-bench-call-")
            .tempdir()
            .map_err(binding_io_error)?;
        fs::set_permissions(call_dir.path(), fs::Permissions::from_mode(0o700))
            .map_err(binding_io_error)?;
        let canonical_call_dir = fs::canonicalize(call_dir.path()).map_err(binding_io_error)?;
        let work_dir = canonical_call_dir.join("work");
        let artifact_out_dir = canonical_call_dir.join("artifact_out");
        fs::create_dir(&work_dir)
            .and_then(|()| fs::set_permissions(&work_dir, fs::Permissions::from_mode(0o700)))
            .map_err(binding_io_error)?;
        fs::create_dir(&artifact_out_dir)
            .and_then(|()| {
                fs::set_permissions(&artifact_out_dir, fs::Permissions::from_mode(0o700))
            })
            .map_err(binding_io_error)?;

        // Enforce strict non-overlap between per-invocation writable dirs and the trusted
        // harness boundary (evaluator executable, candidate executable, & host-only signing key).
        for rw_dir in [&work_dir, &artifact_out_dir] {
            if paths_overlap(rw_dir, &self.executable)
                || self
                    .candidate_executable
                    .as_deref()
                    .is_some_and(|cand| paths_overlap(rw_dir, cand))
                || self
                    .signing_key
                    .as_deref()
                    .is_some_and(|key| paths_overlap(rw_dir, key))
            {
                return Err(reducer::Error::Invalid(
                    "benchmark candidate work dir overlaps trusted harness boundary",
                ));
            }
        }

        let repo = self.resolve_repo(call)?;
        let toolchain_mounts = self.resolve_toolchain_mounts(&canonical_call_dir)?;
        let deadline = Instant::now() + call.timeout;

        // Both operations store their results there after the run.
        let directory = self
            .artifact_directory
            .as_ref()
            .ok_or(reducer::Error::Invalid(
                "missing benchmark artifact directory",
            ))?;
        benchmark_directory(directory, "invalid benchmark artifact directory")?;

        let mut patch_unix_mount = None;
        let mut patch_ro_mount = None;
        let mut trial = None;
        let mut mounted_patch_path = None;
        let baseline = if call.operation == BENCH_RUN_SUITE {
            let branch = call.arguments["branch"]
                .as_str()
                .ok_or(reducer::Error::Invalid("missing benchmark branch"))?;
            local_git::verify_program(&self.git).map_err(|error| {
                benchmark_file_error(error, "invalid benchmark Git executable", false)
            })?;
            // A failed or interrupted Git process does not prove a refusal.
            *started = true;
            let (commit, tree, pack) = af_source_git::Repo::open(&repo, Path::new("/dev/null"))
                .capture_branch_snapshot_pack(
                    &self.git,
                    branch,
                    af_connector::MAX_PACK,
                    deadline,
                    call.cancellation,
                )
                .map_err(|error| {
                    reducer::Error::Reference(format!("benchmark branch capture: {error}"))
                })?;
            let baseline = BenchmarkBaseline::prepare(
                self.git.clone(),
                canonical_call_dir.clone(),
                commit,
                &tree,
                pack,
                deadline,
                call.cancellation,
            )?;
            Some(baseline)
        } else {
            None
        };
        if call.operation == BENCH_RUN_PATCH {
            let (unix_mount, ro_mount, bytes) =
                self.resolve_patch_mounts(call, effect, &canonical_call_dir)?;
            mounted_patch_path = Some(
                ro_mount
                    .guest_path()
                    .to_str()
                    .ok_or(reducer::Error::Invalid("invalid mounted patch path"))?
                    .to_owned(),
            );
            patch_unix_mount = Some(unix_mount);
            patch_ro_mount = Some(ro_mount);
            trial = Some(self.prepare_trial(
                call,
                effect,
                &repo,
                &canonical_call_dir,
                &bytes,
                deadline,
                started,
            )?);
        }
        let repo_mount = ReadOnlyMount::directory(
            "repo",
            baseline
                .as_ref()
                .map(BenchmarkBaseline::worktree)
                .or_else(|| trial.as_ref().map(|(tree, _)| tree.worktree()))
                .ok_or(reducer::Error::Invalid("missing benchmark snapshot"))?
                .to_owned(),
        )?;
        let mounted_repo_path = repo_mount
            .guest_path()
            .to_str()
            .ok_or(reducer::Error::Invalid("invalid mounted repo path"))?
            .to_owned();

        // -------------------------------------------------------------------------
        // Boundary A (Untrusted Candidate Sandbox):
        // Dedicated confined child process with ONLY `work` mounted read-write,
        // `repo`/`patch`/`toolchains` mounted read-only, NO `artifact_out` mount,
        // NO inherited RPC descriptor, NO signing key, and NO evaluator binary.
        // -------------------------------------------------------------------------
        let mut eval_work_ro_mount = None;
        let mut mounted_eval_work_dir = None;
        if let Some(candidate_exe) = self.candidate_executable.as_deref() {
            let mut cand_ro_mounts = vec![repo_mount.clone()];
            cand_ro_mounts.extend(toolchain_mounts.iter().cloned());
            if let Some(patch_mount) = &patch_ro_mount {
                cand_ro_mounts.push(patch_mount.clone());
            }
            let cand_work_mount = ReadWriteMount::directory("work", work_dir.clone())?;
            let cand_work_path = cand_work_mount
                .guest_path()
                .to_str()
                .ok_or(reducer::Error::Invalid("invalid mounted work dir"))?
                .to_owned();
            let cand_rw_mounts = vec![cand_work_mount];

            let mut cand_args: Vec<&str> = vec![
                "--operation",
                call.operation,
                "--repo",
                &mounted_repo_path,
                "--work",
                &cand_work_path,
                "--metric",
                metric,
            ];
            if let Some(patch_path) = mounted_patch_path.as_deref() {
                cand_args.push("--patch");
                cand_args.push(patch_path);
            }
            *started = true;
            let cand_output = ConfinedInvocation {
                program: candidate_exe,
                ro_mounts: &cand_ro_mounts,
                rw_mounts: &cand_rw_mounts,
                arguments: &cand_args,
                deadline,
                cancellation: call.cancellation,
                output_limit: 64 * 1024,
            }
            .run()?;
            if !cand_output.status.success() {
                return Err(af_connector::Error::AgentDiagnostic(format!(
                    "confined benchmark candidate for {} exited with {}",
                    call.operation, cand_output.status
                ))
                .into());
            }
            // A patch evaluator sees the same verified bytes through either input path.
            // The candidate's writable scratch stays private to Boundary A.
            if trial.is_some() {
                mounted_eval_work_dir = Some(mounted_repo_path.clone());
            } else {
                let ro_work = ReadOnlyMount::directory("work", work_dir)?;
                mounted_eval_work_dir = Some(
                    ro_work
                        .guest_path()
                        .to_str()
                        .ok_or(reducer::Error::Invalid("invalid mounted work dir"))?
                        .to_owned(),
                );
                eval_work_ro_mount = Some(ro_work);
            }
        }

        // -------------------------------------------------------------------------
        // Boundary B (Trusted Evaluator & Host Attester):
        // Evaluator runs in a separate confined process with ONLY `artifact_out`
        // mounted read-write. A suite may also read Boundary A's finished scratch.
        // -------------------------------------------------------------------------
        let artifact_out_mount =
            ReadWriteMount::directory("artifact_out", artifact_out_dir.clone())?;
        let mounted_artifact_out_dir = artifact_out_mount
            .guest_path()
            .to_str()
            .ok_or(reducer::Error::Invalid("invalid mounted artifact_out dir"))?
            .to_owned();

        let mut eval_ro_mounts = vec![repo_mount];
        eval_ro_mounts.extend(toolchain_mounts);
        if let Some(ro_work) = eval_work_ro_mount {
            eval_ro_mounts.push(ro_work);
        }
        let eval_rw_mounts = vec![artifact_out_mount];
        let eval_unix_mounts: Vec<UnixMount> = patch_unix_mount.into_iter().collect();

        let mut arguments = call.arguments.clone();
        if let Some(obj) = arguments.as_object_mut() {
            // Never leak host-internal lineage metadata into the confined sandbox.
            obj.remove("_root_suite_frame");
            obj.remove("_mounted_work_dir");
            obj.remove("_mounted_baseline_commit");
            obj.remove("_mounted_patch_commit");
            obj.remove("_mounted_patch_path");
            obj.remove("_mounted_cumulative_diff_path");
            obj.remove("_mounted_cumulative_diff_ref");
            obj.remove("_mounted_tree_path");
            obj.remove("_mounted_tree_ref");
            obj.insert("_run_id".into(), Value::String(effect.run_id.clone()));
            obj.insert("_frame".into(), Value::String(call.frame.as_str().into()));
            obj.insert(
                "_harness_integrity_digest".into(),
                Value::String(self.anchor.harness_integrity_digest.clone()),
            );
            obj.insert(
                "_metric_direction".into(),
                Value::String(metric_direction.as_str().into()),
            );
            obj.insert(
                "_mounted_repo_path".into(),
                Value::String(mounted_repo_path),
            );
            if let Some(baseline) = &baseline {
                obj.insert(
                    "_mounted_baseline_commit".into(),
                    Value::String(format!("sha1:{}", baseline.commit())),
                );
            }
            if let Some((trial, pack)) = &trial {
                obj.insert(
                    "_mounted_patch_commit".into(),
                    Value::String(format!("sha1:{}", trial.commit())),
                );
                let diff = trial.cumulative_diff();
                let patch_inputs = canonical_call_dir.join(BENCH_PATCH_INPUTS);
                let path = patch_inputs.join(BENCH_CUMULATIVE_PATCH);
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o400)
                    .open(&path)
                    .and_then(|mut file| file.write_all(diff))
                    .map_err(|error| {
                        benchmark_file_error(
                            io_failure(error),
                            "failed to stage cumulative benchmark diff",
                            self.candidate_executable.is_some(),
                        )
                    })?;
                // Both evaluator input files share the patch mount's existing slot.
                // The candidate's separate file mount still exposes only the incremental patch.
                let mount = ReadOnlyMount::directory("patch", patch_inputs.clone())?;
                for (key, file) in [
                    ("_mounted_patch_path", BENCH_INCREMENTAL_PATCH),
                    ("_mounted_cumulative_diff_path", BENCH_CUMULATIVE_PATCH),
                ] {
                    let path = mount.guest_path().join(file);
                    let path = path.to_str().ok_or(reducer::Error::Invalid(
                        "invalid mounted benchmark patch input path",
                    ))?;
                    obj.insert(key.into(), Value::String(path.into()));
                }
                let reference = afl_ir::value::ArtifactRef {
                    digest: &digest(diff),
                    media_type: "text/x-patch",
                    size: diff.len() as u64,
                };
                obj.insert(
                    "_mounted_cumulative_diff_ref".into(),
                    Value::String(reference.to_string()),
                );
                if self.signing_key.is_none() {
                    let mut tree = trial.snapshot();
                    tree.base_tree_ref = digest(pack);
                    let descriptor =
                        local_git::snapshot_descriptor(&tree).map_err(binding_error)?;
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o400)
                        .open(patch_inputs.join("tree.json"))
                        .and_then(|mut file| file.write_all(&descriptor.bytes))
                        .map_err(|error| {
                            benchmark_file_error(
                                io_failure(error),
                                "failed to stage benchmark tree descriptor",
                                self.candidate_executable.is_some(),
                            )
                        })?;
                    let path = mount.guest_path().join("tree.json");
                    let path = path.to_str().ok_or(reducer::Error::Invalid(
                        "invalid mounted benchmark tree path",
                    ))?;
                    obj.insert("_mounted_tree_path".into(), Value::String(path.into()));
                    obj.insert(
                        "_mounted_tree_ref".into(),
                        Value::String(descriptor.tree_ref),
                    );
                }
                eval_ro_mounts.push(mount);
            }
            if let Some(work_path) = mounted_eval_work_dir {
                obj.insert("_mounted_work_dir".into(), Value::String(work_path));
            }
            obj.insert(
                "_mounted_artifact_out_dir".into(),
                Value::String(mounted_artifact_out_dir),
            );
        }
        let remaining_timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or(reducer::Error::Connector(af_connector::Error::TimedOut))?;
        *started = true;
        let mut output = self.connector.invoke_with_mounts(
            Invocation {
                operation: call.operation,
                arguments,
                mounts: Vec::new(),
                resource: None,
                permit: None,
                timeout: remaining_timeout,
                cancellation: call.cancellation,
            },
            eval_unix_mounts,
            eval_ro_mounts,
            eval_rw_mounts,
        )?;
        if output["harness_integrity_digest"].as_str()
            != Some(self.anchor.harness_integrity_digest.as_str())
        {
            return Err(reducer::Error::Invalid(
                "harness_integrity_digest does not match admitted benchmark harness",
            ));
        }
        let mut verified =
            self.read_output_artifacts(call.operation, &output, &artifact_out_dir)?;
        if let Some(baseline) = &baseline {
            let empty_digest = digest(b"");
            let empty_ref = afl_ir::value::ArtifactRef {
                digest: &empty_digest,
                media_type: "text/x-patch",
                size: 0,
            };
            let empty_hex = super::digest_name(&empty_digest).map_err(binding_error)?;
            if output["empty_diff_ref"] != empty_ref.to_string()
                || output["empty_diff_digest"] != empty_digest
                || !verified.get(empty_hex).is_some_and(Vec::is_empty)
            {
                return Err(reducer::Error::Invalid(
                    "invalid benchmark baseline empty diff",
                ));
            }
            let raw_ref = output["tree_ref"]
                .as_str()
                .ok_or(af_connector::Error::InvalidResult)?;
            let reference = afl_ir::value::ArtifactRef::parse(raw_ref)
                .filter(|reference| {
                    reference.media_type == "application/x-git-tree"
                        && reference.to_string() == raw_ref
                })
                .ok_or(af_connector::Error::InvalidResult)?;
            let hex = super::digest_name(reference.digest).map_err(binding_error)?;
            let bytes = verified
                .get(hex)
                .ok_or(af_connector::Error::InvalidResult)?;
            baseline.verify_result(benchmark_commit(&output["resolved_commit"])?, bytes)?;
        }
        let snapshot = if let Some((trial, pack)) = trial {
            let (raw_ref, reference) = benchmark_diff_ref(&output)?;
            let hex = super::digest_name(reference.digest)
                .map_err(|_| reducer::Error::Invalid("invalid cumulative benchmark diff digest"))?;
            let bytes = verified.get(hex).ok_or(reducer::Error::Invalid(
                "missing verified cumulative benchmark diff",
            ))?;
            let commit = benchmark_commit(&output["patch_sha"])?;
            let (mut tree, canonical_diff) =
                trial.verify_result(commit, bytes, deadline, call.cancellation)?;
            tree.base_tree_ref = digest(&pack);
            // The verified artifact must also satisfy publication's exact Git diff
            // identity. Preserve the evaluator's reference and digest verbatim.
            if *bytes != canonical_diff {
                return Err(af_connector::Error::InvalidResult.into());
            }
            let changed_paths = local_git::publication_paths(&tree);
            let (trust, workflow) = self.trust.as_ref().ok_or(reducer::Error::Invalid(
                "missing workflow trust policy for benchmark patch inspection",
            ))?;
            let touches_protected = trust
                .touches_protected_paths(workflow, BENCH_RUN_PATCH, &changed_paths)
                .map_err(|_| reducer::Error::Invalid("invalid workflow protected path policy"))?;
            let diff = bytes.clone();
            let local_git::SnapshotDescriptor {
                bytes,
                digest,
                tree_ref,
            } = local_git::snapshot_descriptor(&tree).map_err(binding_error)?;
            if self.signing_key.is_none()
                && (output["tree_ref"] != tree_ref
                    || output["diff_ref"] != raw_ref
                    || output["diff_digest"] != reference.digest
                    || output["changed_paths"] != serde_json::json!(changed_paths)
                    || output["touches_protected_paths"].as_bool() != Some(touches_protected))
            {
                return Err(reducer::Error::Invalid(
                    "external benchmark harness metadata disagrees with measured snapshot",
                ));
            }
            let diff_ref = raw_ref.to_owned();
            let diff_digest = reference.digest.to_owned();
            let obj = output
                .as_object_mut()
                .ok_or(reducer::Error::Invalid("benchmark output object"))?;
            obj.remove("cumulative_diff_ref");
            obj.insert("tree_ref".into(), Value::String(tree_ref));
            obj.insert("diff_ref".into(), Value::String(diff_ref));
            obj.insert("diff_digest".into(), Value::String(diff_digest));
            obj.insert("changed_paths".into(), serde_json::json!(changed_paths));
            obj.insert(
                "touches_protected_paths".into(),
                Value::Bool(touches_protected),
            );
            Some((tree, diff, pack, digest, bytes))
        } else {
            None
        };

        if let Some(signing_key_path) = &self.signing_key {
            let (_canonical, seed) =
                validate_bench_signing_key(signing_key_path, &self.anchor.verifying_key).map_err(
                    |_| reducer::Error::Invalid("invalid benchmark harness host signing key"),
                )?;
            {
                let obj = output
                    .as_object_mut()
                    .ok_or(reducer::Error::Invalid("benchmark output object"))?;
                // Strip any untrusted attestation field before host-side signing.
                obj.remove("harness_attestation");
            }
            // Compute canonical `report_digest` on the trusted host from the evaluator's own
            // measurement report, then sign ONLY those host-verified values.
            let canonical_report_digest = compute_trusted_report_digest(
                &effect.run_id,
                call.frame.as_str(),
                call.operation,
                call.arguments,
                &output,
                metric_direction,
            )?;
            {
                let obj = output
                    .as_object_mut()
                    .ok_or(reducer::Error::Invalid("benchmark output object"))?;
                obj.insert(
                    "report_digest".into(),
                    Value::String(canonical_report_digest),
                );
            }
            let signature = sign_bench_attestation(
                &seed,
                &effect.run_id,
                call.frame.as_str(),
                call.operation,
                call.arguments,
                &output,
                metric_direction,
            )?;
            let obj = output
                .as_object_mut()
                .ok_or(reducer::Error::Invalid("benchmark output object"))?;
            obj.insert("harness_attestation".into(), Value::String(signature));
        } else {
            // External attested harness mode (`signing_key` is `None`):
            // NEVER re-sign sandbox output on the host; require and verify the external
            // harness's Ed25519 signature after cross-checking the snapshot metadata.
            verify_bench_attestation(
                &self.anchor,
                &effect.run_id,
                call.frame.as_str(),
                call.operation,
                call.arguments,
                &output,
                metric_direction,
            )?;
        }
        if let Some((tree, diff, pack, descriptor_digest, descriptor)) = snapshot {
            local_git::LocalArtifacts {
                state: &State(self.state_dir.clone()),
                run: &effect.run_id,
            }
            .retain_snapshot(&tree, &descriptor, &diff, &pack)
            .map_err(binding_error)?;
            if tree.base_sha != tree.commit_sha {
                let path = self.lineage_path(call, effect, &tree.commit_sha);
                if host::write_new(&path, &diff).is_err()
                    && Self::prior_diff(&path, true)?.as_deref() != Some(diff.as_slice())
                {
                    return Err(reducer::Error::Invalid(
                        "conflicting benchmark candidate lineage",
                    ));
                }
            }
            let hex = super::digest_name(&descriptor_digest).map_err(binding_error)?;
            verified.insert(hex.to_owned(), descriptor);
        }
        self.commit_output_artifacts(verified)?;
        drop(call_dir);
        Ok(output)
    }
}

impl Adapter for BenchHarnessAdapter<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        let mut started = false;
        self.dispatch_bench(call, effect, &mut started)
            .map_err(|error| {
                if started {
                    error
                } else {
                    reducer::Error::NotDispatched(Box::new(error))
                }
            })
    }
}

mod watch_receipt;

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

pub(super) fn check_worker_admission(
    host: &host::Host,
    work_dir: &std::path::Path,
    labels: &BTreeSet<String>,
) -> Result<()> {
    let config = host
        .execution
        .as_ref()
        .ok_or_else(|| refused("worker requires host execution admission"))?;
    let local_worker = config
        .local_worker
        .as_ref()
        .filter(|worker| worker.work_dir == work_dir && worker.ready)
        .ok_or_else(|| refused("worker work directory is not ready in host admission"))?;
    if &local_worker.placement_labels != labels {
        return Err(refused("worker labels differ from host admission"));
    }
    Ok(())
}

pub(super) fn register_worker_handlers<'a>(
    host: &'a host::Host,
    server: &PoolWorkerServer<'a>,
    repository: &str,
    pin: Option<&'a LoadedPin>,
) -> Result<()> {
    let config = host
        .execution
        .as_ref()
        .ok_or_else(|| refused("worker requires host execution admission"))?;
    let mut registered = false;
    for (operation, connector) in &config.connectors {
        if operation == NOTIFY || !connector.repositories.contains(repository) {
            continue;
        }
        let declaration = connector.declaration(operation)?;
        let handler = ConnectorWorkerHandler::new(
            connector.connector()?,
            connector.operation.effect_class == EffectClass::Pure,
            declaration.ceiling.into(),
        );
        server.register_connector(operation, declaration.adapter_digest, Arc::new(handler));
        registered = true;
    }
    if let Some(pin) = pin {
        pin.trust
            .repository(&pin.program.ir().workflow_id, Some(repository))
            .map_err(refused)?;
        for (id, config) in &config.providers {
            if !config.applies(repository) || pin.environment.provider(id).is_none() {
                continue;
            }
            let (declaration, handler) = config.worker_handler(id, pin)?;
            server.register_provider(
                provider::AGENT,
                id,
                declaration.adapter_digest,
                Arc::new(handler),
            );
            registered = true;
        }
    }
    if !registered {
        return Err(refused(
            "worker has no host-admitted handlers for the repository",
        ));
    }
    Ok(())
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

fn effective_run_ceiling(config: &Configuration, host: &host::Host) -> Allowance {
    match &host.bound_grant {
        Some(grant) => Allowance {
            cost_microusd: match grant.reserved_cost_microusd {
                Some(cap) => config.run_ceiling.cost_microusd.min(cap),
                None => config.run_ceiling.cost_microusd,
            },
            tokens: config.run_ceiling.tokens.min(grant.reserved_tokens),
        },
        None => config.run_ceiling,
    }
}

fn admitted_readonly_git_root(
    config: &Configuration,
    host: &host::Host,
    pin: &LoadedPin,
    repository: &str,
) -> Result<Option<PathBuf>> {
    if host.permits_host_sinks(pin.unsafe_local)
        && let Some(repo_cfg) = config.local_repositories.get(repository)
    {
        return Ok(Some(
            fs::canonicalize(repo_cfg.repository()).map_err(refused)?,
        ));
    }
    if pin.unsafe_local && host.bound_grant.is_some() {
        return Ok(host.readonly_workspace_override.clone());
    }
    Ok(None)
}

fn admitted_readonly_github(
    config: &Configuration,
    host: &host::Host,
    pin: &LoadedPin,
    repository: &str,
) -> Result<Option<super::readonly_connectors::AdmittedGitHub>> {
    if !pin.unsafe_local {
        if let Some(publication) = config.github_publication.get(repository) {
            let Some(dir) = publication.readonly_gh_config_dir() else {
                return Ok(None);
            };
            return super::readonly_connectors::verify_admitted_gh(
                publication.gh(),
                Some(dir.to_path_buf()),
                false,
            )
            .map(Some);
        }
        if config.readonly_github_repositories.contains(repository) {
            let (Some(gh), Some(dir)) = (
                config.readonly_github_gh.as_deref(),
                config.readonly_github_gh_config_dir.as_deref(),
            ) else {
                return Ok(None);
            };
            return super::readonly_connectors::verify_admitted_gh(
                gh,
                Some(dir.to_path_buf()),
                false,
            )
            .map(Some);
        }
        return Ok(None);
    }
    if host.bound_grant.is_some() && super::readonly_connectors::valid_repo_slug(repository) {
        if host.permits_host_sinks(pin.unsafe_local) {
            if let Some(publication) = config.github_publication.get(repository) {
                let dir = publication.readonly_gh_config_dir().map(Path::to_path_buf);
                let allow_ambient = dir.is_none();
                return super::readonly_connectors::verify_admitted_gh(
                    publication.gh(),
                    dir,
                    allow_ambient,
                )
                .map(Some);
            }
            if let Some(gh) = config.readonly_github_gh.as_deref() {
                let dir = config.readonly_github_gh_config_dir.clone();
                let allow_ambient = dir.is_none();
                return super::readonly_connectors::verify_admitted_gh(gh, dir, allow_ambient)
                    .map(Some);
            }
        }
        for candidate in [Path::new("/usr/local/bin/gh"), Path::new("/usr/bin/gh")] {
            if candidate.exists() {
                return super::readonly_connectors::verify_admitted_gh(candidate, None, true)
                    .map(Some);
            }
        }
    }
    Ok(None)
}

fn admit_readonly_connector(
    config: &Configuration,
    host: &host::Host,
    pin: &LoadedPin,
    repository: &str,
    operation: &str,
) -> Result<Option<OperationPin>> {
    match operation {
        super::readonly_connectors::GIT_READ_FILES => {
            let Some(root) = admitted_readonly_git_root(config, host, pin, repository)? else {
                return Ok(None);
            };
            Ok(Some(
                super::readonly_connectors::declaration_git_read_files(repository, &root),
            ))
        }
        super::readonly_connectors::GITHUB_LIST_ISSUES
        | super::readonly_connectors::GITHUB_LIST_WORKFLOW_RUNS => {
            let Some(admitted) = admitted_readonly_github(config, host, pin, repository)? else {
                return Ok(None);
            };
            Ok(Some(super::readonly_connectors::declaration_github(
                operation, repository, &admitted,
            )))
        }
        _ => Ok(None),
    }
}

impl BoundExecution {
    pub(super) fn bind(
        state: &State,
        run: &mut RunContext,
        pin: &LoadedPin,
        host: &host::Host,
    ) -> Result<()> {
        Self::bind_with_source(state, run, pin, host, None)
    }

    pub(super) fn bind_for_cutover(
        state: &State,
        run: &mut RunContext,
        pin: &LoadedPin,
        host: &host::Host,
        source: &RunContext,
    ) -> Result<()> {
        let source_policy = Self::open(state, source)?.map(|binding| binding.policy);
        Self::bind_with_source(state, run, pin, host, source_policy)
    }

    fn bind_with_source(
        state: &State,
        run: &mut RunContext,
        pin: &LoadedPin,
        host: &host::Host,
        source_policy: Option<ExecutionPolicy>,
    ) -> Result<()> {
        let config = host
            .execution
            .as_ref()
            .filter(|_| !pin.unsafe_local || host.bound_grant.is_some());
        if let Some(source) = &source_policy
            && config.map(|config| config.run_ceiling) != Some(source.run_ceiling)
        {
            return Err(refused("AFL execution ceilings differ from the source run"));
        }
        let has_subruns =
            pin.program.ir().opcodes.iter().any(|op| {
                op.operands["operation"].as_str() == Some(afl_engine::subrun::SUBRUN_OP_ID)
            });
        let Some(config) = config else {
            if has_subruns {
                return Err(refused(
                    "subruns require signed host execution configuration",
                ));
            }
            return Ok(());
        };
        let host_sinks_permitted = host.permits_host_sinks(pin.unsafe_local);
        let admitted_local_repo = host_sinks_permitted
            .then(|| config.local_repositories.get(&run.repository))
            .flatten();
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
                if let Some(env_provider) = pin.environment.provider(id).filter(|provider| {
                    provider.backend == afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND
                }) {
                    let wants_readonly_ws = pin.program.ir().opcodes.iter().any(|candidate| {
                        candidate.op == "call"
                            && candidate.operands["harness"] == "afl-harness@1"
                            && provider::alias(&candidate.operands["args"]["provider"]) == Some(id)
                            && candidate.operands["tools"]
                                .as_array()
                                .is_some_and(|tools| !tools.is_empty())
                            && candidate
                                .operands
                                .get("workspace_access")
                                .and_then(Value::as_str)
                                == Some("readonly")
                    });
                    if let Some(bound) =
                        host.bound_grant.as_ref().filter(|g| g.strict_token_ceiling)
                    {
                        return Err(refused(format!(
                            "AFL provider `{id}` (`{}`) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
                            env_provider.backend, bound.grant_id
                        )));
                    }
                    if host.bound_grant.is_some()
                        && !matches!(
                            env_provider.budget_enforcement,
                            crate::lang::config::BudgetEnforcement::SoftPerAttempt
                        )
                    {
                        return Err(refused(format!(
                            "AFL provider `{id}` (`{}`) requires `budget_enforcement = \"soft_per_attempt\"` under a user grant",
                            env_provider.backend
                        )));
                    }
                    let route = host
                        .resolve_codex_subscription(
                            id,
                            env_provider,
                            wants_readonly_ws,
                            pin.unsafe_local,
                        )
                        .ok_or_else(|| {
                            refused(format!(
                                "AFL Codex subscription provider `{id}` is not enrolled (enroll once with `af worker enroll-provider codex-subscription`)"
                            ))
                        })?;
                    providers.insert(
                        id.into(),
                        route.declaration(id, run, pin, admitted_local_repo)?,
                    );
                } else if let Some(env_provider) = pin
                    .environment
                    .provider(id)
                    .filter(|provider| provider.backend == afl_engine::pool::ANTIGRAVITY_BACKEND)
                {
                    let wants_readonly_ws = pin.program.ir().opcodes.iter().any(|candidate| {
                        candidate.op == "call"
                            && candidate.operands["harness"] == "afl-harness@1"
                            && provider::alias(&candidate.operands["args"]["provider"]) == Some(id)
                            && candidate.operands["tools"]
                                .as_array()
                                .is_some_and(|tools| !tools.is_empty())
                            && candidate
                                .operands
                                .get("workspace_access")
                                .and_then(Value::as_str)
                                == Some("readonly")
                    });
                    if let Some(bound) =
                        host.bound_grant.as_ref().filter(|g| g.strict_token_ceiling)
                    {
                        return Err(refused(format!(
                            "AFL provider `{id}` (`{}`) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
                            env_provider.backend, bound.grant_id
                        )));
                    }
                    if host.bound_grant.is_some()
                        && !matches!(
                            env_provider.budget_enforcement,
                            crate::lang::config::BudgetEnforcement::SoftPerAttempt
                        )
                    {
                        return Err(refused(format!(
                            "AFL provider `{id}` (`{}`) requires `budget_enforcement = \"soft_per_attempt\"` under a user grant",
                            env_provider.backend
                        )));
                    }
                    let route = host
                        .resolve_antigravity(
                            id,
                            env_provider,
                            wants_readonly_ws,
                            pin.unsafe_local,
                        )
                        .ok_or_else(|| {
                            refused(format!(
                                "AFL Antigravity provider `{id}` is not enrolled (enroll once with `af worker enroll-provider antigravity`)"
                            ))
                        })?;
                    providers.insert(
                        id.into(),
                        route.declaration(id, run, pin, admitted_local_repo)?,
                    );
                } else if pin.environment.provider(id).is_some_and(|provider| {
                    provider.backend == afl_engine::pool::CLAUDE_SUBSCRIPTION_BACKEND
                }) {
                    if let Some(bound) =
                        host.bound_grant.as_ref().filter(|g| g.strict_token_ceiling)
                    {
                        return Err(refused(format!(
                            "AFL provider `{id}` (`{}`) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
                            afl_engine::pool::CLAUDE_SUBSCRIPTION_BACKEND,
                            bound.grant_id
                        )));
                    }
                    let route = config
                        .claude_subscriptions
                        .get(id)
                        .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.into())))?;
                    providers.insert(
                        id.into(),
                        route.declaration(id, run, pin, admitted_local_repo)?,
                    );
                } else if let Some(provider) = config
                    .providers
                    .get(id)
                    .filter(|config| config.applies(&run.repository))
                {
                    if !host_sinks_permitted {
                        return Err(refused(format!(
                            "unsafe local trust cannot bind host-admitted HTTPS provider `{id}` without host `allow_unsafe_local_trust = true`"
                        )));
                    }
                    if let Some(bound) =
                        host.bound_grant.as_ref().filter(|g| g.strict_token_ceiling)
                        && let Some(env_provider) = pin.environment.provider(id)
                        && !matches!(
                            env_provider.budget_enforcement,
                            crate::lang::config::BudgetEnforcement::Hard
                        )
                    {
                        return Err(refused(format!(
                            "AFL provider `{id}` (`{}`) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
                            env_provider.backend, bound.grant_id
                        )));
                    }
                    providers.insert(
                        id.to_owned(),
                        provider.declaration(id, pin, admitted_local_repo)?,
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
            if op.operands["timing"]["execution_mode"] == "suspend_wait"
                && (afl_ir::is_remote_mutation(operation)
                    || builtin_review(operation).is_some()
                    || builtin_bench(operation).is_some()
                    || local_git::handles(operation)
                    || !config.connectors.get(operation).is_some_and(|connector| {
                        connector.repositories.contains(&run.repository)
                            && connector.gateway.is_some()
                    }))
            {
                return Err(refused(reducer::Error::AdapterUnavailable(
                    operation.into(),
                )));
            }
            if afl_ir::is_remote_mutation(operation) {
                if let Some(registration) = config
                    .github_publication
                    .get(&run.repository)
                    .filter(|registration| registration.handles(operation))
                {
                    if !host_sinks_permitted {
                        return Err(refused(format!(
                            "unsafe local trust cannot bind host-admitted GitHub publication `{operation}` for `{}` without host `allow_unsafe_local_trust = true`",
                            run.repository
                        )));
                    }
                    operations.insert(
                        operation.to_owned(),
                        registration.declaration(&run.repository, operation)?,
                    );
                }
            } else if let Some(builtin) = builtin_review(operation)
                .or_else(|| builtin_bench(operation))
                .or_else(|| builtin_subrun(operation))
            {
                operations.insert(operation.to_owned(), builtin);
            } else if super::readonly_connectors::handles(operation) {
                if let Some(decl) =
                    admit_readonly_connector(config, host, pin, &run.repository, operation)?
                {
                    operations.insert(operation.to_owned(), decl);
                }
            } else if local_git::handles(operation) {
                if let Some(repository) = config.local_repositories.get(&run.repository) {
                    if !host_sinks_permitted {
                        return Err(refused(format!(
                            "unsafe local trust cannot bind host-admitted local repository `{}` for `{operation}` without host `allow_unsafe_local_trust = true`",
                            run.repository
                        )));
                    }
                    operations.insert(
                        operation.to_owned(),
                        repository.declaration(&run.repository, operation)?,
                    );
                }
            } else if is_bench_harness_op(operation) {
                if let Some(harness) = config
                    .bench_harness
                    .as_ref()
                    .filter(|harness| harness.repositories.contains(&run.repository))
                {
                    if !host_sinks_permitted {
                        return Err(refused(format!(
                            "unsafe local trust cannot bind host-admitted benchmark harness `{operation}` without host `allow_unsafe_local_trust = true`"
                        )));
                    }
                    let local_repo =
                        admitted_local_repo.map(|repo| (run.repository.as_str(), repo));
                    operations.insert(
                        operation.to_owned(),
                        harness.declaration(operation, local_repo)?,
                    );
                }
            } else if let Some(connector) = config
                .connectors
                .get(operation)
                .filter(|connector| connector.repositories.contains(&run.repository))
            {
                if !host_sinks_permitted {
                    return Err(refused(format!(
                        "unsafe local trust cannot bind host-admitted connector `{operation}` without host `allow_unsafe_local_trust = true`"
                    )));
                }
                operations.insert(operation.to_owned(), connector.declaration(operation)?);
            }
        }
        if has_subruns {
            bind_delegated_reads(
                state,
                host,
                config,
                &run.repository,
                pin,
                None,
                afl_engine::subrun::MAX_SUBRUN_DEPTH,
                &mut operations,
            )?;
        }
        if source_policy.is_none() && operations.is_empty() && providers.is_empty() {
            return Ok(());
        }
        let max_slew_ppm = pin.environment.max_slew_ppm();
        let origin = match source_policy {
            Some(source) => source.origin,
            None => config.clock.read(max_slew_ppm).map_err(refused)?.evidence,
        };
        let effective_run_ceiling = effective_run_ceiling(config, host);
        let binding = Self {
            schema: SCHEMA.into(),
            pin_digest: run.pin_digest.clone(),
            random_id: run.run_id.clone(),
            policy: ExecutionPolicy {
                origin,
                max_slew_ppm,
                run_ceiling: effective_run_ceiling,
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

    pub(super) fn settlement_clock(&self, host: &host::Host) -> Result<ClockEvidence> {
        host.execution
            .as_ref()
            .ok_or_else(|| refused("AFL host execution configuration is unavailable"))?
            .clock
            .read(self.policy.max_slew_ppm)
            .map(|s| s.evidence)
            .map_err(refused)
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
        let expected_run_ceiling = effective_run_ceiling(config, host);
        if self.policy.max_slew_ppm != pin.environment.max_slew_ppm()
            || self.policy.run_ceiling != expected_run_ceiling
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
                    && builtin_bench(operation).is_none()
                    && builtin_subrun(operation).is_none()
                    && !super::readonly_connectors::handles(operation)
                    && !is_bench_harness_op(operation)
            })
            .map(|(id, pin)| (id.as_str(), pin))
            .partition(|(operation, _)| local_git::handles(operation));
        let readonly_operations: BTreeMap<&str, &OperationPin> = self
            .policy
            .operations
            .iter()
            .filter(|(operation, _)| super::readonly_connectors::handles(operation))
            .map(|(id, pin)| (id.as_str(), pin))
            .collect();
        for (operation, pinned) in &readonly_operations {
            let live = admit_readonly_connector(config, host, pin, &run.repository, operation)?
                .ok_or_else(|| refused(reducer::Error::AdapterUnavailable((*operation).into())))?;
            if &live != *pinned {
                return Err(refused(
                    "AFL built-in read connector differs from the signed run",
                ));
            }
        }
        let admitted_git_root =
            if readonly_operations.contains_key(super::readonly_connectors::GIT_READ_FILES) {
                admitted_readonly_git_root(config, host, pin, &run.repository)?
            } else {
                None
            };
        let admitted_github = if readonly_operations
            .contains_key(super::readonly_connectors::GITHUB_LIST_ISSUES)
            || readonly_operations
                .contains_key(super::readonly_connectors::GITHUB_LIST_WORKFLOW_RUNS)
        {
            admitted_readonly_github(config, host, pin, &run.repository)?
        } else {
            None
        };
        let host_sinks_permitted = host.permits_host_sinks(pin.unsafe_local);
        let admitted_local_repo = host_sinks_permitted
            .then(|| config.local_repositories.get(&run.repository))
            .flatten();
        let bench_operations: Vec<(&str, &OperationPin)> = self
            .policy
            .operations
            .iter()
            .filter(|(operation, pinned)| {
                pinned.kind == DispatchKind::Local && is_bench_harness_op(operation)
            })
            .map(|(id, pin)| (id.as_str(), pin))
            .collect();
        let bench_harness = if bench_operations.is_empty() {
            None
        } else {
            if !host_sinks_permitted {
                return Err(refused(
                    "unsafe local trust cannot open host-admitted benchmark harness without host `allow_unsafe_local_trust = true`",
                ));
            }
            let harness = config
                .bench_harness
                .as_ref()
                .filter(|harness| harness.repositories.contains(&run.repository))
                .ok_or_else(|| {
                    refused(reducer::Error::AdapterUnavailable(
                        bench_operations[0].0.into(),
                    ))
                })?;
            let local_repo = admitted_local_repo.map(|repo| (run.repository.as_str(), repo));
            let mut live_pin = None;
            for (operation, pinned) in &bench_operations {
                let live = harness.declaration(operation, local_repo)?;
                if &live != *pinned {
                    return Err(refused("AFL benchmark harness differs from the signed run"));
                }
                live_pin = Some(live);
            }
            let live = live_pin.expect("non-empty bench_operations");
            Some((
                harness.adapter(
                    &live,
                    state.0.clone(),
                    local_repo,
                    Some((&pin.trust, run.workflow.clone())),
                )?,
                live,
            ))
        };
        let local_git = if local_operations.is_empty() {
            let repository =
                admitted_local_repo.unwrap_or_else(|| local_git::Configuration::read_only_git());
            Some(local_git::LocalGit {
                config: repository,
                repository: &run.repository,
                state,
                run: &run.run_id,
            })
        } else {
            if !host_sinks_permitted {
                return Err(refused(
                    "unsafe local trust cannot open host-admitted local repository without host `allow_unsafe_local_trust = true`",
                ));
            }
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
                repository: &run.repository,
                state,
                run: &run.run_id,
            })
        };
        let mut publication = None;
        for (operation, pinned) in &self.policy.operations {
            if pinned.kind != DispatchKind::RemoteMutation {
                continue;
            }
            if !host_sinks_permitted {
                return Err(refused(format!(
                    "unsafe local trust cannot open host-admitted GitHub publication `{operation}` without host `allow_unsafe_local_trust = true`"
                )));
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
                if !host_sinks_permitted {
                    return Err(refused(format!(
                        "unsafe local trust cannot open host-admitted connector `{operation}` without host `allow_unsafe_local_trust = true`"
                    )));
                }
                let declaration = config
                    .connectors
                    .get(operation)
                    .filter(|declaration| declaration.repositories.contains(&run.repository))
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(operation.into())))?;
                let live = declaration.declaration(operation)?;
                if &live != pinned {
                    return Err(refused("AFL local connector differs from the signed run"));
                }
                let connector = RegisteredConnector {
                    declaration,
                    connector: declaration.connector()?,
                    state,
                    clock: config.clock,
                    max_slew_ppm: self.policy.max_slew_ppm,
                };
                Ok((operation, (connector, live)))
            })
            .collect::<Result<_>>()?;
        let mut subscriptions = BTreeMap::new();
        let mut antigravity = BTreeMap::new();
        let mut claude_subscriptions = BTreeMap::new();
        let mut api_providers = BTreeMap::new();
        for (id, pinned) in &self.policy.providers {
            let wants_readonly_ws = pin.program.ir().opcodes.iter().any(|candidate| {
                candidate.op == "call"
                    && candidate.operands["harness"] == "afl-harness@1"
                    && provider::alias(&candidate.operands["args"]["provider"]) == Some(id.as_str())
                    && candidate.operands["tools"]
                        .as_array()
                        .is_some_and(|tools| !tools.is_empty())
                    && candidate
                        .operands
                        .get("workspace_access")
                        .and_then(Value::as_str)
                        == Some("readonly")
            });
            if let Some(env_provider) = pin
                .environment
                .provider(id)
                .filter(|provider| provider.backend == afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND)
            {
                let route = host
                    .resolve_codex_subscription(
                        id,
                        env_provider,
                        wants_readonly_ws,
                        pin.unsafe_local,
                    )
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.clone())))?;
                let live = route.declaration(id, run, pin, admitted_local_repo)?;
                if &live != pinned {
                    return Err(refused(
                        "AFL subscription route differs from the signed run",
                    ));
                }
                let live_grant =
                    host.bound_grant
                        .as_ref()
                        .map(|bound| provider::LiveGrantBinding {
                            grant_id: bound.grant_id.clone(),
                            run_id: run.run_id.clone(),
                            repository: run.repository.clone(),
                            provider_backend: env_provider.backend.clone(),
                            strict_token_ceiling: bound.strict_token_ceiling,
                        });
                subscriptions.insert(
                    id.as_str(),
                    (
                        route
                            .adapter(id, pin, local_git)?
                            .with_live_grant(live_grant),
                        live,
                    ),
                );
            } else if let Some(env_provider) = pin
                .environment
                .provider(id)
                .filter(|provider| provider.backend == afl_engine::pool::ANTIGRAVITY_BACKEND)
            {
                let route = host
                    .resolve_antigravity(id, env_provider, wants_readonly_ws, pin.unsafe_local)
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.clone())))?;
                let live = route.declaration(id, run, pin, admitted_local_repo)?;
                if &live != pinned {
                    return Err(refused("AFL Antigravity route differs from the signed run"));
                }
                let live_grant =
                    host.bound_grant
                        .as_ref()
                        .map(|bound| provider::LiveGrantBinding {
                            grant_id: bound.grant_id.clone(),
                            run_id: run.run_id.clone(),
                            repository: run.repository.clone(),
                            provider_backend: env_provider.backend.clone(),
                            strict_token_ceiling: bound.strict_token_ceiling,
                        });
                antigravity.insert(
                    id.as_str(),
                    (
                        route
                            .adapter(id, pin, local_git)?
                            .with_live_grant(live_grant),
                        live,
                    ),
                );
            } else if let Some(env_provider) = pin.environment.provider(id).filter(|provider| {
                provider.backend == afl_engine::pool::CLAUDE_SUBSCRIPTION_BACKEND
            }) {
                let route = config
                    .claude_subscriptions
                    .get(id)
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.clone())))?;
                let live = route.declaration(id, run, pin, admitted_local_repo)?;
                if &live != pinned {
                    return Err(refused(
                        "AFL Claude subscription route differs from the signed run",
                    ));
                }
                let live_grant =
                    host.bound_grant
                        .as_ref()
                        .map(|bound| provider::LiveGrantBinding {
                            grant_id: bound.grant_id.clone(),
                            run_id: run.run_id.clone(),
                            repository: run.repository.clone(),
                            provider_backend: env_provider.backend.clone(),
                            strict_token_ceiling: bound.strict_token_ceiling,
                        });
                claude_subscriptions.insert(
                    id.as_str(),
                    (
                        route
                            .adapter(id, pin, local_git)?
                            .with_live_grant(live_grant),
                        live,
                    ),
                );
            } else {
                if !host_sinks_permitted {
                    return Err(refused(format!(
                        "unsafe local trust cannot open host-admitted HTTPS provider `{id}` without host `allow_unsafe_local_trust = true`"
                    )));
                }
                let repository = admitted_local_repo;
                let config = config
                    .providers
                    .get(id)
                    .filter(|config| config.applies(&run.repository))
                    .ok_or_else(|| refused(reducer::Error::AdapterUnavailable(id.clone())))?;
                let live = config.declaration(id, pin, repository)?;
                if &live != pinned {
                    return Err(refused("AFL provider differs from the signed run"));
                }
                api_providers.insert(id.as_str(), (config.adapter(id, pin, local_git)?, live));
            }
        }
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
        let provider_backends: BTreeMap<&str, String> = self
            .policy
            .providers
            .keys()
            .filter_map(|id| {
                pin.environment
                    .provider(id)
                    .map(|p| (id.as_str(), p.backend.clone()))
            })
            .collect();
        let runtime = Runtime {
            state,
            host,
            root_run_id: run.run_id.clone(),
            allow_unsafe_local_trust: pin.unsafe_local,
            trust: &pin.trust,
            pool_env: pin.environment.pool_environment(),
            max_slew_ppm: self.policy.max_slew_ppm,
            cancellation: AtomicBool::new(false),
            cluster_slot: None,
            connectors,
            bench_harness,
            local_git,
            local_operations,
            readonly_adapter: crate::lang::lifecycle::readonly_connectors::BuiltinReadOnlyAdapter {
                admitted_repository: run.repository.clone(),
                admitted_git_root,
                admitted_github,
            },
            readonly_operations,
            provider_backends,
            providers: api_providers,
            subscriptions,
            antigravity,
            claude_subscriptions,
            publication,
            clock_contracts,
            settlement_sources: &self.settlement_sources,
            response,
        };
        #[cfg(test)]
        if std::env::var_os("AF_TEST_AFL_CANCELLED").is_some() {
            runtime
                .cancellation
                .store(true, std::sync::atomic::Ordering::Release);
        }
        runtime.clock().map_err(refused)?;
        Ok(runtime)
    }
}

pub(super) struct Runtime<'a> {
    state: &'a State,
    host: &'a host::Host,
    root_run_id: String,
    allow_unsafe_local_trust: bool,
    trust: &'a VerifiedTrust,
    pool_env: &'a afl_engine::pool::Environment,
    max_slew_ppm: u32,
    pub(super) cancellation: AtomicBool,
    pub(super) cluster_slot: Option<&'a super::cluster_slot::Slot>,
    connectors: BTreeMap<&'a str, (RegisteredConnector<'a>, OperationPin)>,
    bench_harness: Option<(BenchHarnessAdapter<'a>, OperationPin)>,
    local_git: Option<local_git::LocalGit<'a>>,
    local_operations: BTreeMap<&'a str, &'a OperationPin>,
    readonly_adapter: super::readonly_connectors::BuiltinReadOnlyAdapter,
    readonly_operations: BTreeMap<&'a str, &'a OperationPin>,
    provider_backends: BTreeMap<&'a str, String>,
    providers: BTreeMap<&'a str, (provider::ProviderAdapter<'a>, OperationPin)>,
    subscriptions:
        BTreeMap<&'a str, (provider::codex_subscription::Subscription<'a>, OperationPin)>,
    antigravity: BTreeMap<&'a str, (provider::antigravity::Antigravity<'a>, OperationPin)>,
    claude_subscriptions: BTreeMap<
        &'a str,
        (
            provider::claude_subscription::ClaudeSubscription<'a>,
            OperationPin,
        ),
    >,
    publication: Option<publication::GitHubPublication<'a>>,
    clock_contracts: BTreeMap<&'a str, ClockContract>,
    settlement_sources: &'a BTreeMap<String, PathBuf>,
    response: Option<(&'a DecisionKey, DecisionResponse)>,
}

// Only compile-time pinned edges can contribute connector declarations to
// the signed root binding. Runtime handoff still checks the evaluated grant.
#[allow(clippy::too_many_arguments)]
fn bind_delegated_reads(
    state: &State,
    host: &host::Host,
    config: &Configuration,
    repository: &str,
    parent: &LoadedPin,
    inherited: Option<&BTreeSet<String>>,
    depth: u8,
    operations: &mut BTreeMap<String, OperationPin>,
) -> Result<()> {
    let spawn = afl_engine::subrun::SUBRUN_OP_ID;
    if depth == 0
        || inherited.is_some_and(|ops| !ops.contains(spawn))
        || !parent
            .trust
            .allows_workflow_operation(&parent.program.ir().workflow_id, repository, spawn)
            .map_err(refused)?
    {
        return Ok(());
    }
    for op in &parent.program.ir().opcodes {
        if op.op != "call" || op.operands["operation"] != spawn {
            continue;
        }
        let args = &op.operands["args"];
        let Some(pin) = args["pin_digest"]["expression"]["literal"].as_str() else {
            continue;
        };
        let Some(grant) = args["authority_ops"]["expression"]["list"].as_array() else {
            continue;
        };
        let mut delegated = BTreeSet::new();
        for expression in grant {
            let Some(operation) = expression["literal"].as_str() else {
                continue;
            };
            if inherited.is_none_or(|ops| ops.contains(operation))
                && parent
                    .trust
                    .allows_workflow_operation(
                        &parent.program.ir().workflow_id,
                        repository,
                        operation,
                    )
                    .map_err(refused)?
            {
                delegated.insert(operation.to_owned());
            }
        }
        if delegated.is_empty() {
            continue;
        }
        let child = reopen_subrun(
            state,
            host,
            pin,
            &parent.trust,
            parent.environment.max_slew_ppm(),
            parent.unsafe_local,
        )?;
        let workflow = &child.program.ir().workflow_id;
        if op.operands["subrun"]["workflow"] != workflow.as_str() {
            return Err(refused(reducer::Error::PinMismatch));
        }
        for call in &child.program.ir().opcodes {
            let Some(operation) = call.operands["operation"].as_str().filter(|operation| {
                call.op == "call"
                    && call.operands["harness"].is_null()
                    && delegated.contains(*operation)
                    && matches!(
                        trust::effect_class(operation),
                        Some(AflEffect::Pure | AflEffect::ReadOnly)
                    )
            }) else {
                continue;
            };
            let Some(connector) = config.connectors.get(operation).filter(|connector| {
                connector.repositories.contains(repository)
                    && connector.ceiling.cost_microusd == 0
                    && connector.ceiling.tokens == 0
            }) else {
                continue;
            };
            if !host.permits_host_sinks(parent.unsafe_local) {
                return Err(refused(format!(
                    "unsafe local trust cannot bind delegated host connector `{operation}` without host `allow_unsafe_local_trust = true`"
                )));
            }
            if !child
                .trust
                .allows_workflow_operation(workflow, repository, operation)
                .map_err(refused)?
            {
                continue;
            }
            child
                .trust
                .check_execution_operation(operation)
                .map_err(refused)?;
            operations.insert(operation.into(), connector.declaration(operation)?);
        }
        let child_depth = op.operands["subrun"]["child_max_subrun_depth"]
            .as_u64()
            .unwrap_or(0);
        let remaining = u64::from(depth - 1).min(child_depth) as u8;
        bind_delegated_reads(
            state,
            host,
            config,
            repository,
            &child,
            Some(&delegated),
            remaining,
            operations,
        )?;
    }
    Ok(())
}

fn reopen_subrun(
    state: &State,
    host: &host::Host,
    digest: &str,
    trust: &VerifiedTrust,
    max_slew_ppm: u32,
    allow_unsafe_local_trust: bool,
) -> Result<LoadedPin> {
    let pin = LoadedPin::reopen(state, digest, host, allow_unsafe_local_trust)?;
    if pin.trust.digest() != trust.digest() || pin.environment.max_slew_ppm() != max_slew_ppm {
        return Err(refused(reducer::Error::PinMismatch));
    }
    if pin.program.ir().opcodes.iter().any(|op| {
        op.operands["operation"]
            .as_str()
            .is_some_and(local_git::handles)
    }) {
        return Err(refused("child Pin requires a run-scoped local Git adapter"));
    }
    Ok(pin)
}

#[cfg(test)]
fn stop_after_reservation(run: &RunContext) {
    let Ok(state) = State::locate(false) else {
        return;
    };
    let marker = state.0.join("stop-after-operation-reservation");
    if !marker.is_file() {
        return;
    }
    let db = rusqlite::Connection::open_with_flags(
        state.0.join("runs.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("fixture Store");
    let reserved: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM operation_attempts JOIN effects USING (run_id, authority_id, effect_id)
                        WHERE run_id = ?1 AND launched = 0 AND state = 'reserved')",
        [&run.run_id],
        |row| row.get(0),
    ).expect("fixture reservation");
    if reserved && std::fs::remove_file(marker).is_ok() {
        std::process::exit(99);
    }
}

#[cfg(test)]
impl<'a> Runtime<'a> {
    pub(super) fn provider_adapter(&self, id: &str) -> Option<&provider::ProviderAdapter<'a>> {
        self.providers.get(id).map(|(adapter, _)| adapter)
    }
}

impl Runtime<'_> {
    fn report_git(&self) -> reducer::Result<&local_git::LocalGit<'_>> {
        self.local_git
            .as_ref()
            .ok_or_else(|| reducer::Error::AdapterUnavailable("@af/report@1".into()))
    }
}

impl Host for Runtime<'_> {
    fn trust(&self) -> &VerifiedTrust {
        self.trust
    }

    fn clock(&self) -> reducer::Result<ClockSample> {
        if let Some(slot) = self.cluster_slot {
            slot.check()?;
        }
        self.host
            .execution
            .as_ref()
            .ok_or(reducer::Error::Deadline)?
            .clock
            .read(self.max_slew_ppm)
    }

    fn revoked(&self) -> reducer::Result<BTreeSet<String>> {
        if self.publication.is_some() {
            return self.host.publication_revocations().map_err(binding_error);
        }
        Ok(self.host.revoked_principals.clone())
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn subrun(&self, pin_digest: &str) -> reducer::Result<PinnedSubrun> {
        let pin = reopen_subrun(
            self.state,
            self.host,
            pin_digest,
            self.trust,
            self.max_slew_ppm,
            self.allow_unsafe_local_trust,
        )
        .map_err(|error| {
            if error.unavailable {
                reducer::Error::HostUnavailable(error.message)
            } else {
                reducer::Error::Compile(error.message)
            }
        })?;
        Ok(PinnedSubrun {
            program: pin.program,
            policy: pin.policy,
            env: pin.env,
        })
    }

    fn delegate_subrun_inputs(
        &self,
        parent_run_id: &str,
        child_run_id: &str,
        repository: &str,
        inputs: &Value,
    ) -> reducer::Result<()> {
        local_git::delegate_repo_trees_to_child(
            self.state,
            parent_run_id,
            child_run_id,
            repository,
            inputs,
        )
    }

    fn report_source(&self, source_tree: &str) -> reducer::Result<()> {
        self.report_git()?.report_source(source_tree)
    }

    fn report_citations(
        &self,
        call: &Call<'_>,
        source_tree: &str,
        citations: &[af_contracts::task::document::RepositoryCitationV1],
    ) -> reducer::Result<(
        String,
        Vec<af_contracts::task::report_domain::ReportCitationFailureV1>,
    )> {
        self.report_git()?.report_citations(
            Instant::now()
                .checked_add(call.timeout)
                .ok_or(reducer::Error::Deadline)?,
            call.cancellation,
            source_tree,
            citations,
        )
    }

    fn put_report_artifact(&self, media: &str, bytes: &[u8]) -> reducer::Result<String> {
        self.report_git()?.put_report_artifact(media, bytes)
    }

    fn read_report_artifact(&self, media: &str, reference: &str) -> reducer::Result<Vec<u8>> {
        self.report_git()?.read_report_artifact(media, reference)
    }

    fn adapter(&self, call: &Call<'_>) -> reducer::Result<(&dyn Adapter, &OperationPin)> {
        if let Some(id) = call.provider {
            if let Some((adapter, declaration)) = self.subscriptions.get(id) {
                return Ok((adapter, declaration));
            }
            if let Some((adapter, declaration)) = self.antigravity.get(id) {
                return Ok((adapter, declaration));
            }
            if let Some((adapter, declaration)) = self.claude_subscriptions.get(id) {
                return Ok((adapter, declaration));
            }
            let (adapter, declaration) = self
                .providers
                .get(id)
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
            return Ok((adapter, declaration));
        }
        if let Some(declaration) = self.readonly_operations.get(call.operation) {
            return Ok((&self.readonly_adapter, declaration));
        }
        if let Some(adapter) = &self.local_git
            && let Some(declaration) = self.local_operations.get(call.operation)
        {
            return Ok((adapter, declaration));
        }
        if call.provider.is_none() && is_bench_harness_op(call.operation) {
            let (adapter, declaration) = self
                .bench_harness
                .as_ref()
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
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
        #[cfg(test)]
        stop_after_reservation(run);
        if let Some(slot) = self.cluster_slot {
            slot.check()?;
        }
        if let Some(bound) = &self.host.bound_grant {
            if bound.run_id != self.root_run_id {
                return Err(reducer::Error::Reference(format!(
                    "bound grant reservation `{}` does not match root run `{}`",
                    bound.run_id, self.root_run_id
                )));
            }
            if run.run_id != self.root_run_id {
                let store = afl_engine::storage::Store::open(self.state.store_path())?;
                let admitted_root = afl_engine::approval::admitted_root_id(&store, &run.run_id)?;
                if admitted_root != self.root_run_id {
                    return Err(reducer::Error::Reference(format!(
                        "subrun `{}` belongs to root `{admitted_root}`, not `{}`",
                        run.run_id, self.root_run_id
                    )));
                }
            }
            let providers = match call.provider {
                Some(id) => vec![
                    self.provider_backends
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.to_owned()),
                ],
                None => vec!["*".to_owned()],
            };
            let required_mode = if call.provider.is_some() {
                provider::readonly_workspace::required_grant_mode(
                    call.read_only,
                    call.workspace_access,
                    call.tools,
                )
            } else if self.readonly_operations.contains_key(call.operation)
                || builtin_review(call.operation).is_some()
                || builtin_bench(call.operation).is_some()
            {
                crate::auth::GrantMode::ReadOnly
            } else {
                crate::auth::GrantMode::All
            };
            crate::auth::verify_bound_grant_active(
                &bound.grant_id,
                &self.root_run_id,
                &providers,
                Some(&run.repository),
                required_mode,
            )
            // The owner can grant access again, so this is no verdict on the call.
            .map_err(reducer::Error::HostUnavailable)?;
        }
        if let Some(id) = call.provider {
            if let Some((adapter, _)) = self.subscriptions.get(id) {
                return adapter.authorize(self.trust, run, call);
            }
            if let Some((adapter, _)) = self.antigravity.get(id) {
                return adapter.authorize(self.trust, run, call);
            }
            if let Some((adapter, _)) = self.claude_subscriptions.get(id) {
                return adapter.authorize(self.trust, run, call);
            }
            let (adapter, _) = self
                .providers
                .get(id)
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
            if let Some(placement) = call.placement.filter(|_| adapter.local_only())
                && self
                    .pool_env
                    .resolve_pool(placement)?
                    .pool
                    .effective_dispatch_mode()
                    == afl_engine::pool::PoolDispatchMode::Remote
            {
                return Err(reducer::Error::Invalid(provider::LOCAL_ONLY));
            }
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
        if self
            .readonly_operations
            .get(call.operation)
            .is_some_and(|pin| *pin == call.pin)
        {
            return Ok(());
        }
        if builtin_review(call.operation).as_ref() == Some(call.pin)
            || builtin_bench(call.operation).as_ref() == Some(call.pin)
        {
            return Ok(());
        }
        if is_bench_harness_op(call.operation) {
            let (_, declaration) = self
                .bench_harness
                .as_ref()
                .filter(|_| call.pin.kind == DispatchKind::Local && call.provider.is_none())
                .ok_or_else(|| reducer::Error::AdapterUnavailable(call.operation.into()))?;
            if declaration != call.pin {
                return Err(reducer::Error::AdapterUnavailable(call.operation.into()));
            }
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
        let Some(id) = call.provider else {
            return 1024 * 1024;
        };
        // `authorize` refuses a call whose limit cannot be computed.
        if let Some((adapter, _)) = self.subscriptions.get(id) {
            return adapter.call_request_limit(call).unwrap_or(0);
        }
        if let Some((adapter, _)) = self.antigravity.get(id) {
            return adapter.call_request_limit(call).unwrap_or(0);
        }
        self.providers
            .get(id)
            .map_or(1024 * 1024, |(adapter, _)| adapter.max_request_bytes())
    }

    fn bench_harness_anchor(&self, call: &Call<'_>) -> reducer::Result<BenchHarnessAnchor> {
        if call.provider.is_some()
            || call.pin.kind != DispatchKind::Local
            || (!is_bench_harness_op(call.operation) && call.operation != BENCH_EVALUATE_DELTA)
        {
            return Err(reducer::Error::Invalid(
                "missing admitted benchmark harness trust anchor",
            ));
        }
        let (adapter, declaration) = self.bench_harness.as_ref().ok_or(reducer::Error::Invalid(
            "missing admitted benchmark harness trust anchor",
        ))?;
        if is_bench_harness_op(call.operation) {
            if declaration.adapter_digest != call.pin.adapter_digest
                || adapter.anchor.adapter_digest != call.pin.adapter_digest
            {
                return Err(reducer::Error::Invalid(
                    "benchmark harness pin does not match admitted trust anchor",
                ));
            }
        } else {
            let requested_digest = call
                .arguments
                .get("harness_integrity_digest")
                .and_then(Value::as_str)
                .ok_or(reducer::Error::Invalid(
                    "missing benchmark harness_integrity_digest",
                ))?;
            if adapter.anchor.harness_integrity_digest != requested_digest {
                return Err(reducer::Error::Invalid(
                    "harness_integrity_digest does not match admitted benchmark harness",
                ));
            }
        }
        Ok(adapter.anchor.clone())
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
            _ => Err(reducer::Error::Invalid("settlement source content")),
        }
    }

    fn admit_placement(
        &self,
        _run: &RunContext,
        _call: &Call<'_>,
        placement: &str,
    ) -> reducer::Result<afl_engine::pool::PoolLease> {
        let resolved = self.pool_env.resolve_pool(placement)?;
        let request = afl_engine::pool::PlacementRequest::for_pool(placement);
        let lease = match resolved.pool.effective_dispatch_mode() {
            afl_engine::pool::PoolDispatchMode::Remote => {
                afl_engine::pool::admit_remote_pool_placement(
                    self.pool_env,
                    &request,
                    Some(&self.cancellation),
                )?
            }
            afl_engine::pool::PoolDispatchMode::Local => {
                let local_worker = self
                    .host
                    .execution
                    .as_ref()
                    .and_then(|config| config.local_worker.as_ref())
                    .ok_or_else(|| afl_engine::pool::PoolError::WorkerNotReady {
                        pool: resolved.id.clone(),
                        reason:
                            "local worker inventory/work_dir is not configured in host admission"
                                .into(),
                    })?;
                let probe = afl_engine::pool::LocalHostProbe::from_host(
                    &resolved.id,
                    local_worker.work_dir.clone(),
                    local_worker.placement_labels.clone(),
                    0,
                    local_worker.ready,
                    local_worker.not_ready_reason.clone(),
                )?;
                probe.admit(self.pool_env, &request)?
            }
        };
        Ok(lease)
    }
}

impl ClockCalibration {
    fn read(&self, pinned_slew_ppm: u32) -> reducer::Result<ClockSample> {
        if self.max_slew_ppm > pinned_slew_ppm || self.utc_error_ms == 0 {
            return Err(reducer::Error::Deadline);
        }
        #[cfg(test)]
        if let Some(utc) = std::env::var_os("AF_TEST_AFL_FIXED_CLOCK") {
            let utc: i64 = utc
                .to_str()
                .and_then(|value| value.parse().ok())
                .ok_or(reducer::Error::Deadline)?;
            return Ok(ClockSample {
                observed_utc_ms: utc,
                evidence: ClockEvidence {
                    boot_id: "fixture".into(),
                    boot_ms: 0,
                    utc_lower_ms: utc
                        .checked_sub(i64::from(self.utc_error_ms))
                        .ok_or(reducer::Error::Deadline)?,
                    utc_upper_ms: utc
                        .checked_add(i64::from(self.utc_error_ms))
                        .ok_or(reducer::Error::Deadline)?,
                },
            });
        }
        #[cfg(test)]
        if let Some(evidence) = fixture_clock()? {
            let observed_utc_ms = evidence
                .utc_upper_ms
                .checked_sub(i64::from(self.utc_error_ms))
                .ok_or(reducer::Error::Deadline)?;
            if observed_utc_ms.checked_sub(i64::from(self.utc_error_ms))
                != Some(evidence.utc_lower_ms)
            {
                return Err(reducer::Error::Deadline);
            }
            return Ok(ClockSample {
                evidence,
                observed_utc_ms,
            });
        }
        read_clock(self.utc_error_ms)
    }
}

#[cfg(test)]
pub(super) fn fixture_clock() -> reducer::Result<Option<ClockEvidence>> {
    let Some(path) = std::env::var_os("AF_TEST_AFL_CLOCK_FILE") else {
        return Ok(None);
    };
    let bytes = fs::read(path).map_err(clock_unavailable)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// A clock that cannot be read says nothing about a deadline, so the run stays resumable.
fn clock_unavailable<E>(_: E) -> reducer::Error {
    reducer::Error::HostUnavailable("clock".into())
}

#[cfg(target_os = "linux")]
fn read_clock(utc_error_ms: u32) -> reducer::Result<ClockSample> {
    use rustix::time::{ClockId, clock_gettime};
    let boot = clock_gettime(ClockId::Boottime);
    let boot_ms = u64::try_from(boot.tv_sec)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|ms| ms.checked_add(u64::try_from(boot.tv_nsec).ok()? / 1_000_000))
        .ok_or(reducer::Error::Deadline)?;
    let observed_utc_ms = super::now().map_err(clock_unavailable)?;
    let utc_upper_ms = observed_utc_ms
        .checked_add(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    let boot_id =
        fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(clock_unavailable)?;
    let utc_lower_ms = observed_utc_ms
        .checked_sub(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    Ok(ClockSample {
        evidence: ClockEvidence {
            boot_id: boot_id.trim().into(),
            boot_ms,
            utc_upper_ms,
            utc_lower_ms,
        },
        observed_utc_ms,
    })
}

#[cfg(target_os = "macos")]
fn read_clock(utc_error_ms: u32) -> reducer::Result<ClockSample> {
    use nix::time::{ClockId, clock_gettime};

    let boot_id = macos_boot_id()?;
    // Darwin's CLOCK_MONOTONIC_RAW includes sleep and is unaffected by frequency adjustments.
    let boot = clock_gettime(ClockId::from_raw(nix::libc::CLOCK_MONOTONIC_RAW))
        .map_err(clock_unavailable)?;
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
    let observed_utc_ms = super::now().map_err(clock_unavailable)?;
    let utc_upper_ms = observed_utc_ms
        .checked_add(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    let utc_lower_ms = observed_utc_ms
        .checked_sub(i64::from(utc_error_ms))
        .ok_or(reducer::Error::Deadline)?;
    Ok(ClockSample {
        evidence: ClockEvidence {
            boot_id,
            boot_ms,
            utc_upper_ms,
            utc_lower_ms,
        },
        observed_utc_ms,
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
    .map_err(clock_unavailable)?;
    if !output.status.success() || output.truncation.is_truncated() || output.stderr_held {
        return Err(clock_unavailable("boot session"));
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
fn read_clock(_utc_error_ms: u32) -> reducer::Result<ClockSample> {
    Err(reducer::Error::Deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use afl_engine::publication::{MERGE, OPEN};
    use serde_json::json;

    #[test]
    fn benchmark_mount_errors_preserve_resumability() {
        assert!(matches!(
            benchmark_mount_error(af_connector::Error::MountUnavailable),
            reducer::Error::HostUnavailable(_)
        ));
        assert!(matches!(
            benchmark_mount_error(af_connector::Error::InvalidDeclaration),
            reducer::Error::Connector(af_connector::Error::InvalidDeclaration)
        ));
    }

    #[test]
    fn benchmark_directory_distinguishes_missing_paths_from_dangling_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let missing = root.join("missing");
        let link = root.join("link");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        let detail = "invalid benchmark directory";
        assert!(matches!(
            benchmark_directory(&missing, detail),
            Err(reducer::Error::HostUnavailable(_))
        ));
        assert!(matches!(
            benchmark_directory(&link, detail),
            Err(reducer::Error::Invalid("invalid benchmark directory"))
        ));
    }

    fn with_bench_patch_dispatch(
        check: impl FnOnce(&Path, &Path, &dyn Fn() -> reducer::Result<Value>),
    ) {
        use afl_engine::storage::{ConsumerBinding, EffectKey, FrameKey};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state_dir = root.join("state");
        fs::create_dir(&state_dir).unwrap();
        let schema = json!({"type": "object"});
        let schema_digest = af_connector::schema_digest(&schema).unwrap();
        let protocol = Protocol::rc1(schema_digest.clone(), schema_digest.clone()).unwrap();
        let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
        let operation = Operation::new(
            ToolDescriptor {
                name: BENCH_RUN_PATCH.into(),
                args_schema_digest: schema_digest,
                args_schema: schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            &schema,
        )
        .unwrap();
        let pin = OperationPin {
            adapter_digest: digest(b"benchmark adapter"),
            authority_instance_id: "bench-harness:local".into(),
            kind: DispatchKind::Local,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        };
        let adapter = BenchHarnessAdapter {
            connector: Connector::new(executable.clone(), protocol, [operation]).unwrap(),
            executable,
            candidate_executable: None,
            signing_key: None,
            anchor: BenchHarnessAnchor {
                verifying_key: [0; 32],
                adapter_digest: pin.adapter_digest.clone(),
                harness_integrity_digest: digest(b"evaluator"),
                metric_directions: BTreeMap::from([(
                    "latency".into(),
                    MetricDirection::LowerIsBetter,
                )]),
            },
            trust: None,
            state_dir: state_dir.clone(),
            git: PathBuf::from("/usr/bin/git"),
            repository_roots: BTreeMap::from([("local/example".into(), root.clone())]),
            artifact_directory: Some(root),
            toolchain_directories: Vec::new(),
        };
        let frame = FrameKey::new("fk1:trial").unwrap();
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: pin.authority_instance_id.clone(),
                effect_id: "trial".into(),
            },
            run_id: "fixture".into(),
            frame: frame.clone(),
            idempotency_key: "trial".into(),
            consumer: ConsumerBinding {
                op_id: BENCH_RUN_PATCH.into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let patch_digest = digest(b"patch");
        let arguments = json!({
            "repo_ref": "local/example",
            "metric": "latency",
            "patch_ref": format!("artifact:{patch_digest}@text/x-patch:5"),
        });
        let call = Call {
            workspace_access: None,
            frame: &frame,
            operation: BENCH_RUN_PATCH,
            arguments: &arguments,
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: true,
            result_type: &Value::Null,
            cancellation: &AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        let run_digest = digest(effect.run_id.as_bytes());
        let artifact = state_dir.join(format!(
            "local-patch-{}-{}",
            &run_digest[7..],
            &patch_digest[7..]
        ));
        let dispatch = || adapter.dispatch(&call, &effect);
        check(&state_dir, &artifact, &dispatch);
    }

    #[test]
    fn missing_bench_patch_is_resumable() {
        with_bench_patch_dispatch(|_, artifact, dispatch| {
            assert!(matches!(
                dispatch(),
                Err(reducer::Error::NotDispatched(error))
                    if matches!(*error, reducer::Error::HostUnavailable(_))
            ));
            std::os::unix::fs::symlink(artifact.with_extension("missing"), artifact).unwrap();
            assert!(matches!(
                dispatch(),
                Err(reducer::Error::NotDispatched(error))
                    if matches!(*error, reducer::Error::Invalid("non-canonical benchmark patch artifact"))
            ));
        });
    }

    #[test]
    fn bench_patch_dispatch_distinguishes_mismatch_from_unavailable_storage() {
        with_bench_patch_dispatch(|state_dir, artifact, dispatch| {
            fs::write(artifact, b"Patch").unwrap();
            assert!(matches!(
                dispatch(),
                Err(reducer::Error::NotDispatched(error))
                    if matches!(*error, reducer::Error::Invalid("benchmark patch artifact digest mismatch"))
            ));
            fs::remove_file(artifact).unwrap();
            fs::remove_dir(state_dir).unwrap();
            fs::write(state_dir, b"not a directory").unwrap();
            assert!(matches!(
                dispatch(),
                Err(reducer::Error::NotDispatched(error))
                    if matches!(*error, reducer::Error::HostUnavailable(_))
            ));
        });
    }

    #[test]
    fn benchmark_host_file_errors_are_resumable_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("file");
        fs::write(&blocked, b"not a directory").unwrap();
        let path = blocked.join("snapshot");
        assert!(matches!(
            BenchHarnessAdapter::prior_diff(&path, false),
            Err(reducer::Error::HostUnavailable(_))
        ));
        assert!(matches!(
            BenchHarnessAdapter::prior_diff(&path, true),
            Err(reducer::Error::Invalid("unreadable benchmark predecessor"))
        ));
        assert!(
            validate_bench_signing_key(&path, &[0; 32])
                .unwrap_err()
                .unavailable
        );
    }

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
        let first = calibration.read(100).unwrap().evidence;
        let interval = Duration::from_millis(25);
        std::thread::sleep(interval);
        let second = calibration.read(100).unwrap().evidence;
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
    fn runtime_executes_signed_bench_suite_patch_and_evaluate_delta_end_to_end() {
        use std::{os::unix::fs::PermissionsExt, time::Duration};

        use afl_engine::{
            approval::{RunContext, VerifiedTrust, admit_local_actor},
            reducer::{Outcome, execution::sign_bench_attestation},
            storage::{FrameKey, Store},
        };
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

        const EVALUATE_DELTA: &str = "@af/bench@1.evaluate_delta@1";
        const WORKFLOW_SOURCE: &str = r#"afl 1
import "@af/bench@1" as bench

workflow bench_e2e {
  inputs {
    metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_wall: 5m,
    max_active_wall: 5m
  }
  step baseline = call bench.run_suite@1(
    repo_ref: "local/example",
    branch: "main",
    metric: in.metric,
    timeout: 1m
  )
  step trial = call bench.run_patch@1(
    repo_ref: baseline.verified_repo,
    origin_base_sha: baseline.resolved_commit,
    base_ref: baseline.resolved_commit,
    patch_ref: in.patch_ref,
    metric: baseline.verified_metric,
    expected_worker_fingerprint: baseline.worker_fingerprint,
    timeout: 1m
  )
  step verdict = call bench.evaluate_delta@1(
    baseline_report: baseline.report_digest,
    candidate_report: trial.report_digest,
    expected_worker_fingerprint: baseline.worker_fingerprint,
    actual_worker_fingerprint: trial.worker_fingerprint,
    harness_integrity_digest: trial.harness_integrity_digest,
    candidate_score: trial.score,
    best_score: baseline.score,
    timeout: 1m
  )
  outputs {
    is_improvement: verdict.is_improvement,
    measured_score: verdict.measured_score,
    report_digest: verdict.report_digest
  }
}
"#;

        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("state")).unwrap();
        let state = State(dir.path().join("state"));
        let root_key = SigningKey::from_bytes(&[11u8; 32]);
        let starter_key = SigningKey::from_bytes(&[22u8; 32]);
        let harness_key = SigningKey::from_bytes(&[33u8; 32]);
        let wrong_harness_key = SigningKey::from_bytes(&[44u8; 32]);

        let pub_hex = |k: &SigningKey| {
            format!(
                "ed25519:{}",
                af_contracts::hex::encode(k.verifying_key().as_bytes())
            )
        };
        let sign_b64 = |k: &SigningKey, bytes: &[u8]| {
            format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(k.sign(bytes).to_bytes())
            )
        };

        let source_path = dir.path().join("bench_e2e.afl");
        fs::write(&source_path, WORKFLOW_SOURCE).unwrap();
        let loaded_source =
            afl_ir::package::load(&source_path, afl_ir::package::LockMode::Generate)
                .expect("generate afl.lock");
        fs::write(dir.path().join("afl.lock"), loaded_source.lock_bytes()).unwrap();

        let env_path = dir.path().join("env.toml");
        fs::write(
            &env_path,
            "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100\n",
        )
        .unwrap();

        let policy_path = dir.path().join("policy.toml");
        fs::write(
            &policy_path,
            "schema = \"afl/policy@9\"\nallowed_metrics = [\"p99_dispatch_us\"]\n",
        )
        .unwrap();

        let trust_body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."principal:starter"]
pubkey = "{}"

[owners]
reviewers = ["principal:starter"]

[packages."@af/bench@1"]
allowed_ops = ["run_suite", "run_patch", "evaluate_delta"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "verified_op"
allowed_attestations = ["harness_integrity_digest"]

[workflows.bench_e2e]
repositories = ["local/example"]
allowed_ops = [
  "@af/bench@1.run_suite@1",
  "@af/bench@1.run_patch@1",
  "@af/bench@1.evaluate_delta@1",
]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
            pub_hex(&starter_key),
        );
        let preimage = VerifiedTrust::signing_bytes(&trust_body).unwrap();
        let root_sig = sign_b64(&root_key, &preimage);
        let signed_trust = format!(
            "root_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\npolicy_admin_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\n{trust_body}"
        );
        let trust_path = dir.path().join("trust.toml");
        fs::write(&trust_path, &signed_trust).unwrap();

        let harness_exe = dir.path().join("bench-harness");
        fs::write(&harness_exe, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&harness_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let harness_exe = harness_exe.canonicalize().unwrap();
        let harness_exe_digest = digest(&fs::read(&harness_exe).unwrap());
        let empty_schema = json!({"type": "object"});
        let empty_schema_digest = af_connector::schema_digest(&empty_schema).unwrap();
        let protocol =
            Protocol::rc1(empty_schema_digest.clone(), empty_schema_digest.clone()).unwrap();

        let make_harness_cfg = |verifying_key: String| BenchHarnessConfiguration {
            executable: harness_exe.clone(),
            executable_digest: harness_exe_digest.clone(),
            candidate_executable: None,
            candidate_executable_digest: None,
            authority_instance_id: "bench-harness:local".into(),
            repositories: BTreeSet::from(["local/example".into()]),
            verifying_key,
            signing_key: None,
            protocol: protocol.clone(),
            run_suite: ToolDescriptor {
                name: BENCH_RUN_SUITE.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_suite_result_schema: empty_schema.clone(),
            run_patch: ToolDescriptor {
                name: BENCH_RUN_PATCH.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_patch_result_schema: empty_schema.clone(),
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            metric_directions: BTreeMap::from([(
                "p99_dispatch_us".into(),
                MetricDirection::LowerIsBetter,
            )]),
            repository_roots: BTreeMap::new(),
            artifact_directory: None,
            toolchain_directories: Vec::new(),
        };

        let host_toml = format!(
            r#"
[actors]
"0" = "principal:starter"

[anchor]
minimum_serial = 1
[anchor.roots]
threshold = 1
[anchor.roots.keys]
root = "{root_pub}"
[anchor.policy_admins]
threshold = 1
[anchor.policy_admins.keys]
root = "{root_pub}"

[execution.clock]
max_slew_ppm = 100
utc_error_ms = 25

[execution.run_ceiling]
cost_microusd = 0
tokens = 0
"#,
            root_pub = pub_hex(&root_key),
        );
        let mut host: host::Host = toml::from_str(&host_toml).unwrap();
        host.execution.as_mut().unwrap().bench_harness =
            Some(make_harness_cfg(pub_hex(&harness_key)));

        let loaded_pin = LoadedPin::load(
            source_path,
            env_path,
            trust_path,
            Some(policy_path),
            None,
            |trust| host.verify(trust, false, super::super::now()?),
        )
        .unwrap_or_else(|e| panic!("LoadedPin::load failed: {}", e.message));

        let patch_digest = format!("sha256:{}", "1".repeat(64));
        let inputs = json!({
            "metric": "p99_dispatch_us",
            "patch_ref": format!("artifact:{patch_digest}@text/x-patch:64"),
        });
        let policy = loaded_pin.policy.clone();

        let mut run = RunContext {
            run_id: format!("run-{}", "a".repeat(32)),
            workflow: "bench_e2e".into(),
            repository: "local/example".into(),
            pin_digest: loaded_pin.pin.ir_digest.clone(),
            inputs_digest: digest(b"inputs"),
            trust_digest: loaded_pin.trust.digest().into(),
            trust_serial: loaded_pin.trust.serial(),
            on_behalf_of: "principal:starter".into(),
            started_by: "principal:starter".into(),
        };

        BoundExecution::bind(&state, &mut run, &loaded_pin, &host)
            .unwrap_or_else(|e| panic!("bind failed: {}", e.message));
        let bound = BoundExecution::open(&state, &run)
            .unwrap_or_else(|e| panic!("open failed: {}", e.message))
            .expect("bound execution");
        assert_eq!(
            bound.policy().operations[BENCH_RUN_SUITE].adapter_digest,
            bound.policy().operations[BENCH_RUN_PATCH].adapter_digest
        );
        assert!(bound.policy().operations.contains_key(EVALUATE_DELTA));

        let harness_config = make_harness_cfg(pub_hex(&harness_key));
        let legacy_pin = OperationPin {
            adapter_digest: digest(&serde_json::to_vec(&harness_config).unwrap()),
            ..bound.policy().operations[BENCH_RUN_SUITE].clone()
        };
        assert!(
            harness_config
                .adapter(&legacy_pin, state.0.clone(), None, None)
                .is_err(),
            "legacy benchmark configuration digest must not admit a replay"
        );

        let runtime = bound
            .runtime(&state, &host, &loaded_pin, &run, None)
            .unwrap_or_else(|e| panic!("runtime failed: {}", e.message));

        // Verify Runtime::bench_harness_anchor returns the admitted anchor directly.
        let dummy_frame = FrameKey::new("fk1:baseline").unwrap();
        let dummy_args = json!({});
        let dummy_rt = json!({});
        let dummy_cancel = AtomicBool::new(false);
        let suite_call = Call {
            frame: &dummy_frame,
            operation: BENCH_RUN_SUITE,
            arguments: &dummy_args,
            provider: None,
            pin: &bound.policy().operations[BENCH_RUN_SUITE],
            timeout: Duration::from_secs(30),
            tools: &[],
            read_only: false,
            result_type: &dummy_rt,
            cancellation: &dummy_cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let admitted_anchor = runtime
            .bench_harness_anchor(&suite_call)
            .expect("Runtime::bench_harness_anchor must return admitted anchor");
        assert_eq!(
            admitted_anchor.verifying_key,
            harness_key.verifying_key().to_bytes()
        );
        assert_eq!(
            admitted_anchor.adapter_digest,
            bound.policy().operations[BENCH_RUN_SUITE].adapter_digest
        );
        assert_eq!(admitted_anchor.harness_integrity_digest, harness_exe_digest);

        struct SignedBenchAdapter {
            signing_key: [u8; 32],
            harness_digest: String,
        }

        impl Adapter for SignedBenchAdapter {
            fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
                let empty_digest = digest(b"");
                let mut output = match call.operation {
                    BENCH_RUN_SUITE => json!({
                        "verified_repo": "local/example",
                        "verified_metric": "p99_dispatch_us",
                        "resolved_commit": "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa",
                        "tree_ref": format!("artifact:sha256:{}@application/vnd.af.tree+tar:512", "5".repeat(64)),
                        "empty_diff_ref": format!("artifact:{empty_digest}@text/x-patch:0"),
                        "empty_diff_digest": empty_digest,
                        "score": 840,
                        "report_digest": format!("sha256:{}", "4".repeat(64)),
                        "worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
                        "harness_integrity_digest": self.harness_digest,
                        "profile_ref": format!("artifact:sha256:{}@application/json:256", "8".repeat(64)),
                    }),
                    BENCH_RUN_PATCH => json!({
                        "patch_sha": "sha1:1111111111111111111111111111111111111111",
                        "tree_ref": format!("artifact:sha256:{}@application/vnd.af.tree+tar:512", "9".repeat(64)),
                        "diff_ref": format!("artifact:sha256:{}@text/x-patch:64", "a".repeat(64)),
                        "diff_digest": format!("sha256:{}", "a".repeat(64)),
                        "changed_paths": ["src/lib.rs"],
                        "report_digest": format!("sha256:{}", "3".repeat(64)),
                        "worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
                        "harness_integrity_digest": self.harness_digest,
                        "score": 690,
                        "touches_protected_paths": false,
                    }),
                    other => return Err(reducer::Error::AdapterUnavailable(other.into())),
                };
                let sig = sign_bench_attestation(
                    &self.signing_key,
                    &effect.run_id,
                    call.frame.as_str(),
                    call.operation,
                    call.arguments,
                    &output,
                    MetricDirection::LowerIsBetter,
                )?;
                output["harness_attestation"] = json!(sig);
                Ok(output)
            }
        }

        struct RuntimeWithSignedBench<'a> {
            runtime: &'a Runtime<'a>,
            adapter: SignedBenchAdapter,
            pin: OperationPin,
        }

        impl Host for RuntimeWithSignedBench<'_> {
            fn trust(&self) -> &VerifiedTrust {
                self.runtime.trust()
            }
            fn clock(&self) -> reducer::Result<ClockSample> {
                self.runtime.clock()
            }
            fn revoked(&self) -> reducer::Result<BTreeSet<String>> {
                self.runtime.revoked()
            }
            fn cancellation(&self) -> &AtomicBool {
                self.runtime.cancellation()
            }
            fn adapter(&self, call: &Call<'_>) -> reducer::Result<(&dyn Adapter, &OperationPin)> {
                if is_bench_harness_op(call.operation) {
                    Ok((&self.adapter, &self.pin))
                } else {
                    self.runtime.adapter(call)
                }
            }
            fn authorize(&self, run: &RunContext, call: &Call<'_>) -> reducer::Result<()> {
                self.runtime.authorize(run, call)
            }
            fn decision(
                &self,
                prepared: &PreparedDecision,
            ) -> reducer::Result<Option<DecisionResponse>> {
                self.runtime.decision(prepared)
            }
            fn publication(&self, call: &Call<'_>) -> Option<&dyn PublicationAdapter> {
                self.runtime.publication(call)
            }
            fn bench_harness_anchor(&self, call: &Call<'_>) -> reducer::Result<BenchHarnessAnchor> {
                self.runtime.bench_harness_anchor(call)
            }
        }

        let exec_run = loaded_pin
            .program
            .execution_context(run.clone(), &inputs, &policy, bound.policy())
            .expect("execution context");

        let start_store = |name: &str| {
            let mut store = Store::create(dir.path().join(name)).unwrap();
            let now_ms = super::super::now().ok().unwrap();
            admit_local_actor(
                &mut store,
                exec_run.clone(),
                &loaded_pin.trust,
                &BTreeSet::new(),
                now_ms,
            )
            .expect("admit_local_actor");
            store
        };

        // 1. Happy path: signed run_suite -> signed run_patch -> evaluate_delta succeeds.
        let mut store = start_store("bench-e2e-ok.store");
        let ok_host = RuntimeWithSignedBench {
            runtime: &runtime,
            adapter: SignedBenchAdapter {
                signing_key: harness_key.to_bytes(),
                harness_digest: admitted_anchor.harness_integrity_digest.clone(),
            },
            pin: bound.policy().operations[BENCH_RUN_SUITE].clone(),
        };
        let outcome = loaded_pin
            .program
            .execute(
                &mut store,
                &exec_run.run_id,
                &inputs,
                &policy,
                bound.policy(),
                &ok_host,
            )
            .expect("end-to-end signed bench flow must succeed");
        match outcome {
            Outcome::Succeeded(outputs) => {
                assert_eq!(outputs["is_improvement"], true);
                assert_eq!(outputs["measured_score"], 690);
                assert!(
                    outputs["report_digest"]
                        .as_str()
                        .is_some_and(afl_ir::value::is_sha256_digest)
                );
            }
            other => panic!("expected Outcome::Succeeded, got {other:?}"),
        }

        // 2. Forged signature (wrong key) fails closed via Runtime::bench_harness_anchor.
        let mut forged_store = start_store("bench-e2e-forged.store");
        let forged_host = RuntimeWithSignedBench {
            runtime: &runtime,
            adapter: SignedBenchAdapter {
                signing_key: wrong_harness_key.to_bytes(),
                harness_digest: admitted_anchor.harness_integrity_digest.clone(),
            },
            pin: bound.policy().operations[BENCH_RUN_SUITE].clone(),
        };
        assert!(
            loaded_pin
                .program
                .execute(
                    &mut forged_store,
                    &exec_run.run_id,
                    &inputs,
                    &policy,
                    bound.policy(),
                    &forged_host,
                )
                .is_err(),
            "forged benchmark harness signature must be rejected"
        );

        // 3. Mutating bench_harness verifying_key after capture fails closed in BoundExecution::runtime.
        let mut drifted_host: host::Host = toml::from_str(&host_toml).unwrap();
        drifted_host.execution.as_mut().unwrap().bench_harness =
            Some(make_harness_cfg(pub_hex(&wrong_harness_key)));
        assert!(
            bound
                .runtime(&state, &drifted_host, &loaded_pin, &run, None)
                .is_err(),
            "drifted benchmark harness verifying_key must be rejected"
        );

        // 4. Removing bench_harness from host config fails closed in BoundExecution::runtime.
        let empty_host: host::Host = toml::from_str(&host_toml).unwrap();
        assert!(
            bound
                .runtime(&state, &empty_host, &loaded_pin, &run, None)
                .is_err(),
            "missing benchmark harness config must be rejected"
        );
    }

    const BENCH_FIXTURE_PATCH: &[u8] =
        b"--- bench_target.txt\n+++ bench_target.txt\n@@ -1 +1 @@\n-repo-snapshot-v1\n+repo-snapshot-v2\n";
    const BENCH_FIXTURE_EARLIER_PATCH: &[u8] =
        b"--- /dev/null\n+++ build.rs\n@@ -0,0 +1 @@\n+// earlier trial\n";

    const BENCH_FIXTURE_README_PATCH: &[u8] =
        b"--- README.md\n+++ README.md\n@@ -1 +1,2 @@\n fixture\n+++ build.rs\n";

    fn benchmark_fixture_git(repo: &Path, args: &[&str]) -> Vec<u8> {
        let output = af_source_git::git::isolated_command(repo, Path::new("/dev/null"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {:?}", output.stderr);
        output.stdout
    }

    fn benchmark_fixture_commit(repo: &Path) -> String {
        let git = |args: &[&str]| benchmark_fixture_git(repo, args);
        git(&[
            "init",
            "--quiet",
            "--template=",
            "--object-format=sha1",
            "-b",
            "main",
        ]);
        git(&["add", "--all"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "Benchmark fixture",
        ]);
        format!(
            "sha1:{}",
            std::str::from_utf8(&git(&["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
        )
    }

    fn write_benchmark_history(path: &Path) {
        // A fixed xorshift seed makes the removed 65 MiB blob reproducible
        // and large enough after compression to exceed the 64 MiB pack cap.
        let mut state = 0xac02_9271_6285_d35b_u64;
        let mut block = vec![0; 1024 * 1024];
        let mut file = fs::File::create(path).unwrap();
        for _ in 0..65 {
            for bytes in block.chunks_exact_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                bytes.copy_from_slice(&state.to_le_bytes());
            }
            file.write_all(&block).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn bench_harness_adapter_mounts_repo_and_verified_patch_end_to_end() {
        run_bench_harness_adapter_fixture("main");
    }

    #[cfg(unix)]
    #[test]
    fn bench_harness_adapter_rejects_nonempty_baseline_diff() {
        run_bench_harness_adapter_fixture("nonempty-baseline-diff");
    }

    #[cfg(unix)]
    #[test]
    fn bench_harness_adapter_rejects_mismatched_baseline_diff_digest() {
        run_bench_harness_adapter_fixture("mismatched-baseline-diff-digest");
    }

    #[cfg(unix)]
    fn run_bench_harness_adapter_fixture(branch: &str) {
        use std::{os::unix::fs::PermissionsExt, process::Command, time::Duration};

        use afl_engine::{
            approval::{RunContext, VerifiedTrust, admit_local_actor},
            reducer::Outcome,
            storage::{ConsumerBinding, EffectKey, EffectRequest, FrameKey, Store},
        };
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

        const WORKFLOW_SOURCE: &str = r#"afl 1
import "@af/bench@1" as bench

workflow bench_mounts_e2e {
  inputs {
    metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_wall: 5m,
    max_active_wall: 5m
  }
  step baseline = call bench.run_suite@1(
    repo_ref: "local/example",
    branch: "main",
    metric: in.metric,
    timeout: 1m
  )
  step trial = call bench.run_patch@1(
    repo_ref: baseline.verified_repo,
    origin_base_sha: baseline.resolved_commit,
    base_ref: baseline.resolved_commit,
    patch_ref: in.patch_ref,
    metric: baseline.verified_metric,
    expected_worker_fingerprint: baseline.worker_fingerprint,
    timeout: 1m
  )
  step verdict = call bench.evaluate_delta@1(
    baseline_report: baseline.report_digest,
    candidate_report: trial.report_digest,
    expected_worker_fingerprint: baseline.worker_fingerprint,
    actual_worker_fingerprint: trial.worker_fingerprint,
    harness_integrity_digest: trial.harness_integrity_digest,
    candidate_score: trial.score,
    best_score: baseline.score,
    timeout: 1m
  )
  outputs {
    empty_diff_ref: baseline.empty_diff_ref,
    empty_diff_digest: baseline.empty_diff_digest,
    is_improvement: verdict.is_improvement,
    measured_score: verdict.measured_score,
    harness_integrity_digest: trial.harness_integrity_digest,
    report_digest: verdict.report_digest
  }
}
"#;

        const HARNESS_C_TEMPLATE: &str = r#"
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#define CHECK(condition) do { if (!(condition)) _exit(__LINE__); } while (0)

static void transfer(void *buffer, size_t size, int writing) {
    char *cursor = buffer;
    while (size) {
        ssize_t moved = writing ? write(0, cursor, size) : read(0, cursor, size);
        CHECK(moved > 0);
        cursor += moved;
        size -= moved;
    }
}

static void receive(char *frame, size_t capacity) {
    uint8_t length[4];
    transfer(length, sizeof length, 0);
    size_t size = ((uint32_t)length[0] << 24) | ((uint32_t)length[1] << 16)
                | ((uint32_t)length[2] << 8) | length[3];
    CHECK(size > 0 && size < capacity);
    transfer(frame, size, 0);
    frame[size] = '\0';
}

static void send_frame(const char *frame) {
    size_t size = strlen(frame);
    uint8_t length[] = {size >> 24, size >> 16, size >> 8, size};
    transfer(length, sizeof length, 1);
    transfer((void *)frame, size, 1);
}

static void extract_json_string(const char *json, const char *key, char *out, size_t out_cap) {
    char needle[128];
    int n = snprintf(needle, sizeof needle, "\"%s\":\"", key);
    CHECK(n > 0 && (size_t)n < sizeof needle);
    const char *start = strstr(json, needle);
    CHECK(start != NULL);
    start += n;
    const char *end = strchr(start, '"');
    CHECK(end != NULL);
    size_t len = (size_t)(end - start);
    CHECK(len > 0 && len < out_cap);
    memcpy(out, start, len);
    out[len] = '\0';
}

static void read_exact_file(const char *path, const char *expected) {
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0);
    char buf[512];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    CHECK(n == (ssize_t)strlen(expected));
    buf[n] = '\0';
    CHECK(strcmp(buf, expected) == 0);
}

static void write_bytes(const char *dir, const char *name, const char *content, size_t len) {
    char path[2400];
    int n = snprintf(path, sizeof path, "%s/%s", dir, name);
    CHECK(n > 0 && (size_t)n < sizeof path);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    size_t written = 0;
    while (written < len) {
        ssize_t w = write(fd, content + written, len - written);
        CHECK(w > 0);
        written += (size_t)w;
    }
    close(fd);
}

static void write_exact_file(const char *dir, const char *name, const char *content) {
    write_bytes(dir, name, content, strlen(content));
}

static void read_scm_rights_patch_sequential(const char *expected) {
    char marker = 0;
    struct iovec iov = { .iov_base = &marker, .iov_len = 1 };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } ctrl;
    memset(&ctrl, 0, sizeof ctrl);
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.buf;
    msg.msg_controllen = sizeof ctrl.buf;
    ssize_t got = recvmsg(0, &msg, 0);
    CHECK(got == 1 && marker == 'M');
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    CHECK(cmsg != NULL && cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS);
    int fd = -1;
    memcpy(&fd, CMSG_DATA(cmsg), sizeof fd);
    CHECK(fd >= 0);
    // Sequential read() (NOT pread) proves the transferred FD starts at offset 0.
    char buf[512];
    size_t total = 0;
    for (;;) {
        ssize_t n = read(fd, buf + total, sizeof(buf) - 1 - total);
        CHECK(n >= 0);
        if (n == 0) break;
        total += (size_t)n;
        CHECK(total < sizeof(buf) - 1);
    }
    close(fd);
    buf[total] = '\0';
    CHECK(total == strlen(expected));
    CHECK(strcmp(buf, expected) == 0);
}

int main(int argc, char **argv) {
    CHECK(argc == 3 && strcmp(argv[1], "--rpc-fd") == 0 && strcmp(argv[2], "0") == 0);
    char frame[16384];
    receive(frame, sizeof frame);
    CHECK(strstr(frame, "\"method\":\"hello\""));
    send_frame(frame);
    receive(frame, sizeof frame);
    CHECK(strstr(frame, "\"method\":\"call\""));

    char repo_path[2048];
    char work_dir[2048];
    char artifact_out_dir[2048];
    char harness_digest[128];
    extract_json_string(frame, "_mounted_repo_path", repo_path, sizeof repo_path);
    extract_json_string(frame, "_mounted_work_dir", work_dir, sizeof work_dir);
    extract_json_string(frame, "_mounted_artifact_out_dir", artifact_out_dir, sizeof artifact_out_dir);
    extract_json_string(frame, "_harness_integrity_digest", harness_digest, sizeof harness_digest);

    char target_file[2200];
    int tlen = snprintf(target_file, sizeof target_file, "%s/bench_target.txt", repo_path);
    CHECK(tlen > 0 && (size_t)tlen < sizeof target_file);
    // Boundary B's measurement inputs must always be read-only.
    char work_file[2200];
    int wlen = snprintf(work_file, sizeof work_file, "%s/bench_target.txt", work_dir);
    CHECK(wlen > 0 && (size_t)wlen < sizeof work_file);
    char ro_probe[2200];
    int rplen = snprintf(ro_probe, sizeof ro_probe, "%s/eval_write_probe", work_dir);
    CHECK(rplen > 0 && (size_t)rplen < sizeof ro_probe);
    CHECK(open(ro_probe, O_WRONLY | O_CREAT | O_TRUNC, 0600) < 0);

    char out[4096];
    if (strstr(frame, "\"operation\":\"@af/bench@1.run_suite@1\"")) {
        read_exact_file(target_file, "repo-snapshot-v1\n");
        read_exact_file(work_file, "repo-snapshot-v1\n");
        char untracked[2200];
        CHECK(snprintf(untracked, sizeof untracked, "%s/untracked", repo_path) > 0);
        CHECK(access(untracked, F_OK) < 0);
        char literal[2200];
        CHECK(snprintf(literal, sizeof literal, "%s/50%%-off.txt", work_dir) > 0);
        read_exact_file(literal, "literal percent\n");
        const char tree[] = "@@SUITE_TREE_BODY@@";
        int bad_tree = strstr(frame, "\"bad-tree\"") != NULL;
        int bad_commit = strstr(frame, "\"bad-commit\"") != NULL;
        int nonempty_diff = strstr(frame, "\"nonempty-baseline-diff\"") != NULL;
        int mismatched_digest = strstr(frame, "\"mismatched-baseline-diff-digest\"") != NULL;
        if (bad_tree) {
            write_exact_file(artifact_out_dir, "@@EMPTY_DIFF_HEX@@", "");
        } else {
            write_bytes(artifact_out_dir, "@@SUITE_TREE_HEX@@", tree, sizeof tree - 1);
        }
        if (nonempty_diff) {
            write_exact_file(artifact_out_dir, "@@INCOMPLETE_HEX@@", "@@INCOMPLETE_BODY@@");
        } else {
            write_exact_file(artifact_out_dir, "@@EMPTY_DIFF_HEX@@", "");
        }
        write_exact_file(artifact_out_dir, "@@SUITE_PROFILE_HEX@@", "@@SUITE_PROFILE_BODY@@");
        int len = snprintf(out, sizeof out,
            "{\"method\":\"result\",\"params\":{"
            "\"verified_repo\":\"local/example\","
            "\"verified_metric\":\"p99_dispatch_us\","
            "\"resolved_commit\":\"%s\","
            "\"tree_ref\":\"%s\","
            "\"empty_diff_ref\":\"%s\","
            "\"empty_diff_digest\":\"sha256:%s\","
            "\"score\":840,"
            "\"report_digest\":\"sha256:4444444444444444444444444444444444444444444444444444444444444444\","
            "\"worker_fingerprint\":\"hw:epyc-9354-linux-x86_64:rev4\","
            "\"harness_integrity_digest\":\"%s\","
            "\"profile_ref\":\"@@SUITE_PROFILE_REF@@\"}}",
            bad_commit ? "@@CHECKOUT_A@@" : "@@ORIGIN@@",
            bad_tree ? "artifact:sha256:@@EMPTY_DIFF_HEX@@@application/x-git-tree:0" : "@@SUITE_TREE_REF@@",
            nonempty_diff ? "@@INCOMPLETE_REF@@" : "@@EMPTY_DIFF_REF@@",
            nonempty_diff || mismatched_digest ? "@@INCOMPLETE_HEX@@" : "@@EMPTY_DIFF_HEX@@",
            harness_digest);
        CHECK(len > 0 && (size_t)len < sizeof out);
        send_frame(out);
        return 0;
    }

    if (strstr(frame, "\"operation\":\"@af/bench@1.run_patch@1\"")) {
        CHECK(strcmp(work_dir, repo_path) == 0);
        const int earlier = strstr(frame, "@@EARLIER_REF@@") != NULL;
        const int readme = strstr(frame, "@@README_REF@@") != NULL;
        const char *expected_patch = earlier ? "@@EARLIER_BODY@@" :
            readme ? "@@README_BODY@@" : "@@PATCH_BODY@@";
        const char *diff_hex = earlier ? "@@EARLIER_HEX@@" : readme ? "@@README_HEX@@" : "@@PATCH_DIFF_HEX@@";
        const char *diff_ref = earlier ? "@@EARLIER_REF@@" : readme ? "@@README_REF@@" : "@@PATCH_DIFF_REF@@";
        CHECK(strstr(frame, "\"name\":\"patch\"") != NULL);
        CHECK(strstr(frame, "\"verified_ro\":true") != NULL);
        char patch_path[2048];
        extract_json_string(frame, "_mounted_patch_path", patch_path, sizeof patch_path);
        read_exact_file(patch_path, expected_patch);
        read_scm_rights_patch_sequential(expected_patch);

        // The same immutable candidate is visible to both boundaries.
        const char *name = earlier ? "build.rs" : readme ? "README.md" : "bench_target.txt";
        const char *contents = earlier ? "// earlier trial\n" : readme ? "fixture\n++ build.rs\n" : "repo-snapshot-v2\n";
        CHECK(snprintf(target_file, sizeof target_file, "%s/%s", repo_path, name) > 0);
        CHECK(snprintf(work_file, sizeof work_file, "%s/%s", work_dir, name) > 0);
        read_exact_file(target_file, contents);
        read_exact_file(work_file, contents);

        write_exact_file(artifact_out_dir, "@@PATCH_TREE_HEX@@", "@@PATCH_TREE_BODY@@");
        write_exact_file(artifact_out_dir, diff_hex, expected_patch);

        char base_ref[128];
        char origin_base_sha[128];
        char patch_commit[128];
        extract_json_string(frame, "base_ref", base_ref, sizeof base_ref);
        extract_json_string(frame, "origin_base_sha", origin_base_sha, sizeof origin_base_sha);
        extract_json_string(frame, "_mounted_patch_commit", patch_commit, sizeof patch_commit);
        char cumulative_field[200] = "";
        char mounted_diff_ref[160];
        char mounted_diff_hex[65];
        char protected_file[2200];
        int plen = snprintf(protected_file, sizeof protected_file, "%s/build.rs", work_dir);
        CHECK(plen > 0 && (size_t)plen < sizeof protected_file);
        const int stacked = strcmp(base_ref, origin_base_sha) != 0;
        if (stacked) {
            CHECK(strncmp(base_ref, "sha1:", 5) == 0 && strlen(base_ref) == 45);
            read_exact_file(protected_file, "// earlier trial\n");
        } else if (!earlier) {
            CHECK(access(protected_file, F_OK) < 0);
        }
        if (strstr(frame, "\"_test_diff_case\":\"incomplete\"")) {
            write_exact_file(artifact_out_dir, "@@INCOMPLETE_HEX@@", "@@INCOMPLETE_BODY@@");
            strcpy(cumulative_field, "\"cumulative_diff_ref\":\"@@INCOMPLETE_REF@@\",");
        } else if (strstr(frame, "\"_test_diff_case\":\"noncanonical\"")) {
            write_exact_file(artifact_out_dir, "@@NONCANONICAL_HEX@@", "@@NONCANONICAL_BODY@@");
            strcpy(cumulative_field, "\"cumulative_diff_ref\":\"@@NONCANONICAL_REF@@\",");
        } else if (!strstr(frame, "\"_test_diff_case\":\"incremental\"")) {
            char path[2048];
            char contents[1024];
            extract_json_string(frame, "_mounted_cumulative_diff_path", path, sizeof path);
            extract_json_string(frame, "_mounted_cumulative_diff_ref",
                                mounted_diff_ref, sizeof mounted_diff_ref);
            size_t expected_size;
            CHECK(sscanf(mounted_diff_ref, "artifact:sha256:%64[0-9a-f]@text/x-patch:%zu",
                         mounted_diff_hex, &expected_size) == 2);
            CHECK(strlen(mounted_diff_hex) == 64 && expected_size < sizeof contents);
            CHECK(open(path, O_WRONLY) < 0);
            FILE *input = fopen(path, "rb");
            CHECK(input != NULL);
            size_t size = fread(contents, 1, sizeof contents, input);
            CHECK(size == expected_size && feof(input) && !ferror(input));
            CHECK(fclose(input) == 0);
            CHECK(memchr(contents, '\0', size) == NULL);
            contents[size] = '\0';
            write_exact_file(artifact_out_dir, mounted_diff_hex, contents);
            if (stacked && !strstr(frame, "\"_test_diff_case\":\"cumulative_in_diff_ref\"")) {
                CHECK(strcmp(mounted_diff_ref, "@@CUMULATIVE_DIFF_REF@@") == 0);
                CHECK(strcmp(contents, "@@CUMULATIVE_DIFF_BODY@@") == 0);
                int n = snprintf(cumulative_field, sizeof cumulative_field,
                                 "\"cumulative_diff_ref\":\"%s\",", mounted_diff_ref);
                CHECK(n > 0 && (size_t)n < sizeof cumulative_field);
            } else {
                diff_ref = mounted_diff_ref;
                diff_hex = mounted_diff_hex;
            }
        }

        int len = snprintf(out, sizeof out,
            "{\"method\":\"result\",\"params\":{"
            "\"patch_sha\":\"%s\","
            "\"tree_ref\":\"@@PATCH_TREE_REF@@\","
            "\"diff_ref\":\"%s\","
            "%s"
            "\"diff_digest\":\"sha256:%s\","
            "\"changed_paths\":[\"bench_target.txt\"],"
            "\"report_digest\":\"sha256:3333333333333333333333333333333333333333333333333333333333333333\","
            "\"worker_fingerprint\":\"hw:epyc-9354-linux-x86_64:rev4\","
            "\"harness_integrity_digest\":\"%s\","
            "\"score\":690,"
            "\"touches_protected_paths\":false}}",
            strstr(frame, "\"_test_diff_case\":\"wrong_commit\"") ?
                "sha1:2222222222222222222222222222222222222222" : patch_commit,
            diff_ref, cumulative_field, diff_hex, harness_digest);
        CHECK(len > 0 && (size_t)len < sizeof out);
        send_frame(out);
        return 0;
    }

    _exit(99);
}
"#;

        // Boundary A candidate runner: runs in a separate confined child process with ONLY
        // `work` mounted read-write, `repo`/`patch` read-only, NO `artifact_out`, NO RPC FD.
        const CANDIDATE_C: &str = r#"
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define CHECK(cond) do { if (!(cond)) _exit(__LINE__); } while (0)

static void read_fixture(const char *path, char *buf, size_t capacity) {
    FILE *file = fopen(path, "rb");
    CHECK(file != NULL);
    size_t size = fread(buf, 1, capacity, file);
    CHECK(size < capacity && feof(file) && !ferror(file));
    CHECK(memchr(buf, '\0', size) == NULL);
    buf[size] = '\0';
    CHECK(fclose(file) == 0);
}

int main(int argc, char **argv) {
    const char *op = NULL;
    const char *repo = NULL;
    const char *work = NULL;
    const char *patch = NULL;
    for (int i = 1; i + 1 < argc; i += 2) {
        if (strcmp(argv[i], "--operation") == 0) op = argv[i + 1];
        else if (strcmp(argv[i], "--repo") == 0) repo = argv[i + 1];
        else if (strcmp(argv[i], "--work") == 0) work = argv[i + 1];
        else if (strcmp(argv[i], "--patch") == 0) patch = argv[i + 1];
    }
    CHECK(op != NULL && repo != NULL && work != NULL);
    if (strcmp(op, "@af/bench@1.run_patch@1") == 0) {
        CHECK(patch != NULL);
        char diff[512];
        read_fixture(patch, diff, sizeof diff);
        CHECK(diff[0] != '\0');
    } else {
        CHECK(strcmp(op, "@af/bench@1.run_suite@1") == 0 && patch == NULL);
    }
    char untracked[2200];
    CHECK(snprintf(untracked, sizeof untracked, "%s/untracked", repo) > 0);
    CHECK(access(untracked, F_OK) < 0);
    const char *names[] = {"bench_target.txt", "build.rs", "README.md", "50%-off.txt"};
    for (size_t i = 0; i < sizeof names / sizeof names[0]; i++) {
        char source[2200], dest[2200], contents[512];
        int n = snprintf(source, sizeof source, "%s/%s", repo, names[i]);
        CHECK(n > 0 && (size_t)n < sizeof source);
        if (strcmp(names[i], "build.rs") == 0 && access(source, F_OK) != 0) continue;
        n = snprintf(dest, sizeof dest, "%s/%s", work, names[i]);
        CHECK(n > 0 && (size_t)n < sizeof dest);
        read_fixture(source, contents, sizeof contents);
        FILE *file = fopen(dest, "wb");
        CHECK(file != NULL);
        CHECK(fputs(contents, file) >= 0);
        CHECK(fclose(file) == 0);
    }
    if (patch != NULL) {
        char scratch_file[2200];
        int n = snprintf(scratch_file, sizeof scratch_file, "%s/build.rs", work);
        CHECK(n > 0 && (size_t)n < sizeof scratch_file);
        FILE *file = fopen(scratch_file, "wb");
        CHECK(file != NULL);
        CHECK(fputs("// private scratch\n", file) >= 0);
        CHECK(fclose(file) == 0);
    }
    return 0;
}
"#;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let state = State(state_dir.canonicalize().unwrap());

        let repo_dir = dir.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(repo_dir.join("bench_target.txt"), "repo-snapshot-v1\n").unwrap();
        fs::write(repo_dir.join("README.md"), "fixture\n").unwrap();
        fs::write(repo_dir.join("50%-off.txt"), "literal percent\n").unwrap();
        fs::create_dir(repo_dir.join("nested")).unwrap();
        fs::write(repo_dir.join("nested/input"), "nested snapshot bytes\n").unwrap();
        write_benchmark_history(&repo_dir.join("removed.bin"));
        let history = benchmark_fixture_commit(&repo_dir);
        let git_fixture = |args: &[&str]| benchmark_fixture_git(&repo_dir, args);
        git_fixture(&["rm", "removed.bin"]);
        git_fixture(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "Remove large historical blob",
        ]);
        let origin = format!(
            "sha1:{}",
            String::from_utf8_lossy(&git_fixture(&["rev-parse", "HEAD"])).trim()
        );
        let blob = git_fixture(&["rev-parse", "HEAD^:removed.bin"]);
        let (prefix, suffix) = std::str::from_utf8(&blob).unwrap().trim().split_at(2);
        let historical_blob = repo_dir.join(".git/objects").join(prefix).join(suffix);
        let historical_bytes = fs::metadata(historical_blob).unwrap().len();
        assert!(historical_bytes > af_connector::MAX_PACK as u64);
        for branch in [
            "bad-commit",
            "bad-tree",
            "nonempty-baseline-diff",
            "mismatched-baseline-diff-digest",
        ] {
            git_fixture(&["branch", branch, "main"]);
        }
        git_fixture(&["checkout", "-b", "checkout-a"]);
        fs::write(repo_dir.join("bench_target.txt"), "checkout-a\n").unwrap();
        git_fixture(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-am",
            "Checkout A",
        ]);
        let checkout_a = format!(
            "sha1:{}",
            std::str::from_utf8(&git_fixture(&["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
        );
        fs::write(repo_dir.join("bench_target.txt"), "dirty tracked file\n").unwrap();
        fs::write(repo_dir.join("untracked"), "private scratch\n").unwrap();
        let suite_tree_bytes = git_fixture(&["cat-file", "tree", "main^{tree}"]);
        let repo_dir = repo_dir.canonicalize().unwrap();

        let artifact_dir = dir.path().join("artifacts");
        fs::create_dir_all(&artifact_dir).unwrap();
        let artifact_dir = artifact_dir.canonicalize().unwrap();

        let patch_bytes = BENCH_FIXTURE_PATCH;
        let patch_digest = digest(patch_bytes);
        let patch_hex = patch_digest.strip_prefix("sha256:").unwrap();
        let patch_file = artifact_dir.join(patch_hex);
        fs::write(&patch_file, patch_bytes).unwrap();
        let patch_ref = format!("artifact:{patch_digest}@text/x-patch:{}", patch_bytes.len());

        let suite_tree_body: String = suite_tree_bytes
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        let suite_tree_digest = digest(&suite_tree_bytes);
        let suite_tree_hex = suite_tree_digest.strip_prefix("sha256:").unwrap();
        let suite_tree_ref = format!(
            "artifact:{suite_tree_digest}@application/x-git-tree:{}",
            suite_tree_bytes.len()
        );

        let empty_diff_bytes: &[u8] = b"";
        let empty_diff_digest = digest(empty_diff_bytes);
        let empty_diff_hex = empty_diff_digest.strip_prefix("sha256:").unwrap();
        let empty_diff_ref = format!("artifact:{empty_diff_digest}@text/x-patch:0");

        let suite_profile_body = "{\\\"p99_dispatch_us\\\":840}\\n";
        let suite_profile_bytes = b"{\"p99_dispatch_us\":840}\n";
        let suite_profile_digest = digest(suite_profile_bytes);
        let suite_profile_hex = suite_profile_digest.strip_prefix("sha256:").unwrap();
        let suite_profile_ref = format!(
            "artifact:{suite_profile_digest}@application/json:{}",
            suite_profile_bytes.len()
        );

        let patch_tree_body = "tree-patched-v2\\n";
        let patch_tree_bytes = b"tree-patched-v2\n";
        let patch_tree_digest = digest(patch_tree_bytes);
        let patch_tree_hex = patch_tree_digest.strip_prefix("sha256:").unwrap();
        let patch_tree_ref = format!(
            "artifact:{patch_tree_digest}@application/vnd.af.tree+tar:{}",
            patch_tree_bytes.len()
        );

        let cumulative_diff_bytes = b"diff --git a/bench_target.txt b/bench_target.txt
index fc79d1f9534ce1b984220c29feec8873e4b943d5..040771fa1a5684128212223eedab6d7623a60dc8 100644
--- a/bench_target.txt
+++ b/bench_target.txt
@@ -1 +1 @@
-repo-snapshot-v1
+repo-snapshot-v2
diff --git a/build.rs b/build.rs
new file mode 100644
index 0000000000000000000000000000000000000000..73752e1f6dea23698ebc0a6a1c4f79255401d63c
--- /dev/null
+++ b/build.rs
@@ -0,0 +1 @@
+// earlier trial
";
        let cumulative_diff_digest = digest(cumulative_diff_bytes);
        let cumulative_diff_hex = cumulative_diff_digest.strip_prefix("sha256:").unwrap();
        let cumulative_diff_ref = format!(
            "artifact:{cumulative_diff_digest}@text/x-patch:{}",
            cumulative_diff_bytes.len()
        );

        let stage_patch = |bytes: &[u8]| {
            let patch_digest = digest(bytes);
            let hex = patch_digest.strip_prefix("sha256:").unwrap();
            fs::write(artifact_dir.join(hex), bytes).unwrap();
            (
                hex.to_owned(),
                format!("artifact:{patch_digest}@text/x-patch:{}", bytes.len()),
            )
        };
        let (earlier_hex, earlier_ref) = stage_patch(BENCH_FIXTURE_EARLIER_PATCH);
        let (readme_hex, readme_ref) = stage_patch(BENCH_FIXTURE_README_PATCH);
        let incomplete = b"diff --git a/bench_target.txt b/bench_target.txt\n--- a/bench_target.txt\n+++ b/bench_target.txt\n@@ -1 +1 @@\n-repo-snapshot-v1\n+repo-snapshot-v2\n";
        let incomplete_digest = digest(incomplete);
        let incomplete_hex = incomplete_digest.strip_prefix("sha256:").unwrap();
        let incomplete_ref = format!(
            "artifact:{incomplete_digest}@text/x-patch:{}",
            incomplete.len()
        );
        let noncanonical: Vec<u8> = cumulative_diff_bytes
            .split_inclusive(|byte| *byte == b'\n')
            .filter(|line| !line.starts_with(b"index "))
            .flatten()
            .copied()
            .collect();
        let noncanonical_digest = digest(&noncanonical);
        let noncanonical_hex = noncanonical_digest.strip_prefix("sha256:").unwrap();
        let noncanonical_ref = format!(
            "artifact:{noncanonical_digest}@text/x-patch:{}",
            noncanonical.len()
        );
        let c_string = |bytes: &[u8]| String::from_utf8_lossy(bytes).escape_default().to_string();
        let harness_c = HARNESS_C_TEMPLATE
            .replace("@@ORIGIN@@", &origin)
            .replace("@@CHECKOUT_A@@", &checkout_a)
            .replace("@@INCOMPLETE_HEX@@", incomplete_hex)
            .replace("@@INCOMPLETE_BODY@@", &c_string(incomplete))
            .replace("@@INCOMPLETE_REF@@", &incomplete_ref)
            .replace("@@NONCANONICAL_HEX@@", noncanonical_hex)
            .replace("@@NONCANONICAL_BODY@@", &c_string(&noncanonical))
            .replace("@@NONCANONICAL_REF@@", &noncanonical_ref)
            .replace("@@PATCH_BODY@@", &c_string(patch_bytes))
            .replace("@@EARLIER_BODY@@", &c_string(BENCH_FIXTURE_EARLIER_PATCH))
            .replace("@@EARLIER_HEX@@", &earlier_hex)
            .replace("@@EARLIER_REF@@", &earlier_ref)
            .replace("@@README_BODY@@", &c_string(BENCH_FIXTURE_README_PATCH))
            .replace("@@README_HEX@@", &readme_hex)
            .replace("@@README_REF@@", &readme_ref)
            .replace("@@SUITE_TREE_HEX@@", suite_tree_hex)
            .replace("@@SUITE_TREE_BODY@@", &suite_tree_body)
            .replace("@@SUITE_TREE_REF@@", &suite_tree_ref)
            .replace("@@EMPTY_DIFF_HEX@@", empty_diff_hex)
            .replace("@@EMPTY_DIFF_REF@@", &empty_diff_ref)
            .replace("@@SUITE_PROFILE_HEX@@", suite_profile_hex)
            .replace("@@SUITE_PROFILE_BODY@@", suite_profile_body)
            .replace("@@SUITE_PROFILE_REF@@", &suite_profile_ref)
            .replace("@@PATCH_TREE_HEX@@", patch_tree_hex)
            .replace("@@PATCH_TREE_BODY@@", patch_tree_body)
            .replace("@@PATCH_TREE_REF@@", &patch_tree_ref)
            .replace("@@PATCH_DIFF_HEX@@", patch_hex)
            .replace("@@PATCH_DIFF_REF@@", &patch_ref)
            .replace("@@CUMULATIVE_DIFF_REF@@", &cumulative_diff_ref)
            .replace(
                "@@CUMULATIVE_DIFF_BODY@@",
                &String::from_utf8_lossy(cumulative_diff_bytes)
                    .escape_default()
                    .to_string(),
            );

        let harness_src = dir.path().join("bench-harness.c");
        let harness_exe = dir.path().join("bench-harness-bin");
        fs::write(&harness_src, harness_c).unwrap();
        assert!(
            Command::new("cc")
                .arg(&harness_src)
                .arg("-o")
                .arg(&harness_exe)
                .status()
                .expect("compile C bench harness")
                .success()
        );
        fs::set_permissions(&harness_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let harness_exe = harness_exe.canonicalize().unwrap();
        let harness_exe_digest = digest(&fs::read(&harness_exe).unwrap());
        let expected_harness_digest = harness_exe_digest.clone();

        let cand_src = dir.path().join("bench-candidate.c");
        let cand_exe = dir.path().join("bench-candidate-bin");
        fs::write(&cand_src, CANDIDATE_C).unwrap();
        assert!(
            Command::new("cc")
                .arg(&cand_src)
                .arg("-o")
                .arg(&cand_exe)
                .status()
                .expect("compile C bench candidate")
                .success()
        );
        fs::set_permissions(&cand_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let cand_exe = cand_exe.canonicalize().unwrap();
        let cand_exe_digest = digest(&fs::read(&cand_exe).unwrap());

        let root_key = SigningKey::from_bytes(&[12u8; 32]);
        let starter_key = SigningKey::from_bytes(&[23u8; 32]);
        let harness_key = SigningKey::from_bytes(&[34u8; 32]);
        let key_dir = dir.path().join("keys");
        fs::create_dir_all(&key_dir).unwrap();
        fs::set_permissions(&key_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let signing_key_path = key_dir.join("bench.key");
        fs::write(&signing_key_path, harness_key.to_bytes()).unwrap();
        fs::set_permissions(&signing_key_path, fs::Permissions::from_mode(0o600)).unwrap();
        let signing_key_path = signing_key_path.canonicalize().unwrap();
        let pub_hex = |k: &SigningKey| {
            format!(
                "ed25519:{}",
                af_contracts::hex::encode(k.verifying_key().as_bytes())
            )
        };
        let sign_b64 = |k: &SigningKey, bytes: &[u8]| {
            format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(k.sign(bytes).to_bytes())
            )
        };

        let source_path = dir.path().join("bench_mounts_e2e.afl");
        let source =
            WORKFLOW_SOURCE.replacen("branch: \"main\"", &format!("branch: {branch:?}"), 1);
        fs::write(&source_path, source).unwrap();
        let loaded_source =
            afl_ir::package::load(&source_path, afl_ir::package::LockMode::Generate)
                .expect("generate afl.lock");
        fs::write(dir.path().join("afl.lock"), loaded_source.lock_bytes()).unwrap();

        let env_path = dir.path().join("env.toml");
        fs::write(
            &env_path,
            "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100\n",
        )
        .unwrap();

        let policy_path = dir.path().join("policy.toml");
        fs::write(
            &policy_path,
            "schema = \"afl/policy@9\"\nallowed_metrics = [\"p99_dispatch_us\"]\n",
        )
        .unwrap();

        let trust_body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."principal:starter"]
pubkey = "{}"

[owners]
reviewers = ["principal:starter"]

[packages."@af/bench@1"]
allowed_ops = ["run_suite", "run_patch", "evaluate_delta"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "verified_op"
allowed_attestations = ["harness_integrity_digest"]

[workflows.bench_mounts_e2e]
repositories = ["local/example"]
allowed_ops = [
  "@af/bench@1.run_suite@1",
  "@af/bench@1.run_patch@1",
  "@af/bench@1.evaluate_delta@1",
]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_group = "reviewers"
protected_paths = ["build.rs"]
"#,
            pub_hex(&starter_key),
        );
        let preimage = VerifiedTrust::signing_bytes(&trust_body).unwrap();
        let root_sig = sign_b64(&root_key, &preimage);
        let signed_trust = format!(
            "root_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\npolicy_admin_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\n{trust_body}"
        );
        let trust_path = dir.path().join("trust.toml");
        fs::write(&trust_path, &signed_trust).unwrap();

        let empty_schema = json!({"type": "object"});
        let empty_schema_digest = af_connector::schema_digest(&empty_schema).unwrap();
        let protocol =
            Protocol::rc1(empty_schema_digest.clone(), empty_schema_digest.clone()).unwrap();

        let host_toml = format!(
            r#"
[actors]
"0" = "principal:starter"

[anchor]
minimum_serial = 1
[anchor.roots]
threshold = 1
[anchor.roots.keys]
root = "{root_pub}"
[anchor.policy_admins]
threshold = 1
[anchor.policy_admins.keys]
root = "{root_pub}"

[execution.clock]
max_slew_ppm = 100
utc_error_ms = 25

[execution.run_ceiling]
cost_microusd = 0
tokens = 0
"#,
            root_pub = pub_hex(&root_key),
        );
        let mut host: host::Host = toml::from_str(&host_toml).unwrap();
        host.execution.as_mut().unwrap().bench_harness = Some(BenchHarnessConfiguration {
            executable: harness_exe,
            executable_digest: harness_exe_digest,
            candidate_executable: Some(cand_exe),
            candidate_executable_digest: Some(cand_exe_digest),
            authority_instance_id: "bench-harness:local".into(),
            repositories: BTreeSet::from(["local/example".into()]),
            verifying_key: pub_hex(&harness_key),
            signing_key: Some(signing_key_path),
            protocol,
            run_suite: ToolDescriptor {
                name: BENCH_RUN_SUITE.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_suite_result_schema: empty_schema.clone(),
            run_patch: ToolDescriptor {
                name: BENCH_RUN_PATCH.into(),
                args_schema_digest: empty_schema_digest,
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_patch_result_schema: empty_schema,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            metric_directions: BTreeMap::from([(
                "p99_dispatch_us".into(),
                MetricDirection::LowerIsBetter,
            )]),
            repository_roots: BTreeMap::from([("local/example".into(), repo_dir.clone())]),
            artifact_directory: Some(artifact_dir.clone()),
            toolchain_directories: Vec::new(),
        });

        let loaded_pin = LoadedPin::load(
            source_path,
            env_path,
            trust_path,
            Some(policy_path),
            None,
            |trust| host.verify(trust, false, super::super::now()?),
        )
        .unwrap_or_else(|e| panic!("LoadedPin::load failed: {}", e.message));

        let inputs = json!({
            "metric": "p99_dispatch_us",
            "patch_ref": patch_ref,
        });
        let policy = loaded_pin.policy.clone();

        let mut run = RunContext {
            run_id: format!("run-{}", "b".repeat(32)),
            workflow: "bench_mounts_e2e".into(),
            repository: "local/example".into(),
            pin_digest: loaded_pin.pin.ir_digest.clone(),
            inputs_digest: digest(b"inputs"),
            trust_digest: loaded_pin.trust.digest().into(),
            trust_serial: loaded_pin.trust.serial(),
            on_behalf_of: "principal:starter".into(),
            started_by: "principal:starter".into(),
        };

        BoundExecution::bind(&state, &mut run, &loaded_pin, &host)
            .unwrap_or_else(|e| panic!("bind failed: {}", e.message));
        let bound = BoundExecution::open(&state, &run)
            .unwrap_or_else(|e| panic!("open failed: {}", e.message))
            .expect("bound execution");
        let runtime = bound
            .runtime(&state, &host, &loaded_pin, &run, None)
            .unwrap_or_else(|e| panic!("runtime failed: {}", e.message));

        let exec_run = loaded_pin
            .program
            .execution_context(run.clone(), &inputs, &policy, bound.policy())
            .expect("execution context");

        let (real_adapter, real_pin) = runtime
            .bench_harness
            .as_ref()
            .expect("real bench_harness adapter");

        let store_path = dir.path().join("bench-mounts.store");
        let mut store = Store::create(&store_path).unwrap();
        let now_ms = super::super::now().ok().unwrap();
        admit_local_actor(
            &mut store,
            exec_run.clone(),
            &loaded_pin.trust,
            &BTreeSet::new(),
            now_ms,
        )
        .expect("admit_local_actor");
        // Exercise both launches with a descriptor above the range handled by
        // single-digit shell redirections.
        #[cfg(target_os = "linux")]
        let _inherited = {
            use rustix::io::{FdFlags, fcntl_dupfd_cloexec, fcntl_setfd};

            let file = fs::File::open("/dev/null").unwrap();
            let fd = fcntl_dupfd_cloexec(&file, 64).unwrap();
            fcntl_setfd(&fd, FdFlags::empty()).unwrap();
            fd
        };
        let outcome = loaded_pin.program.execute(
            &mut store,
            &exec_run.run_id,
            &inputs,
            &policy,
            bound.policy(),
            &runtime,
        );
        if matches!(
            &outcome,
            Err(reducer::Error::UncertainDispatch { source, .. })
                if matches!(
                    **source,
                    reducer::Error::Connector(af_connector::Error::ConfinementUnavailable)
                )
        ) {
            assert!(
                std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                "required overlay confinement unavailable for bench_harness_adapter ({branch})"
            );
            return;
        }
        if branch != "main" {
            let error = outcome.unwrap_err();
            assert!(
                matches!(
                    &error,
                    reducer::Error::UncertainDispatch { frame, source }
                        if frame == "fk1:baseline"
                            && matches!(**source, reducer::Error::Invalid("invalid benchmark baseline empty diff"))
                ),
                "{branch}: {error:?}"
            );
            let frame = FrameKey::new("fk1:baseline").unwrap();
            assert!(
                store
                    .checkpoint(&exec_run.run_id, &frame)
                    .unwrap()
                    .is_none()
            );
            let db = rusqlite::Connection::open_with_flags(
                &store_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let (state, result): (String, Option<Vec<u8>>) = db
                .query_row(
                    "SELECT state, result FROM effects WHERE run_id = ?1 AND frame_key = ?2",
                    [exec_run.run_id.as_str(), frame.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, "ambiguous");
            assert!(result.is_none());
            for hex in [
                suite_tree_hex,
                suite_profile_hex,
                empty_diff_hex,
                incomplete_hex,
            ] {
                assert!(!artifact_dir.join(hex).exists(), "committed {hex}");
            }
            return;
        }
        // The reducer verifies the host attestation before binding the baseline outputs.
        let outcome =
            outcome.unwrap_or_else(|err| panic!("real confined benchmark must succeed: {err}"));
        match outcome {
            Outcome::Succeeded(outputs) => {
                assert_eq!(outputs["empty_diff_ref"], empty_diff_ref);
                assert_eq!(outputs["empty_diff_digest"], empty_diff_digest);
                assert_eq!(outputs["is_improvement"], true);
                assert_eq!(outputs["measured_score"], 690);
                assert_eq!(outputs["harness_integrity_digest"], expected_harness_digest);
            }
            other => panic!("expected Outcome::Succeeded, got {other:?}"),
        }

        let trial_frame = FrameKey::new("fk1:trial").unwrap();
        let trial_checkpoint: Value = serde_json::from_slice(
            &store
                .checkpoint(&exec_run.run_id, &trial_frame)
                .unwrap()
                .expect("recorded benchmark trial"),
        )
        .unwrap();
        let trial = &trial_checkpoint["control"]["value"];
        assert_eq!(trial["score"], 690);
        assert_eq!(trial["harness_integrity_digest"], expected_harness_digest);
        let single_diff_bytes = cumulative_diff_bytes
            .split_inclusive(|byte| *byte == b'\n')
            .take_while(|line| !line.starts_with(b"diff --git a/build.rs "))
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        let single_diff_digest = digest(&single_diff_bytes);
        assert_eq!(
            trial["diff_ref"],
            format!(
                "artifact:{single_diff_digest}@text/x-patch:{}",
                single_diff_bytes.len()
            )
        );
        assert_eq!(trial["diff_digest"], single_diff_digest);
        let trial_diff =
            afl_ir::value::ArtifactRef::parse(trial["diff_ref"].as_str().unwrap()).unwrap();
        assert_eq!(trial["diff_digest"], trial_diff.digest);
        let committed =
            fs::read(artifact_dir.join(super::super::digest_name(trial_diff.digest).unwrap()))
                .unwrap();
        assert_eq!(digest(&committed), trial["diff_digest"]);
        assert_ne!(committed, patch_bytes);

        // Verify all returned output artifacts from run_suite and run_patch were verified
        // and atomically committed into the host artifact directory at <artifact_dir>/<sha256_hex>.
        for (name, hex, expected_bytes, expected_digest) in [
            (
                "suite tree_ref",
                suite_tree_hex,
                suite_tree_bytes.as_slice(),
                suite_tree_digest.as_str(),
            ),
            (
                "suite empty_diff_ref",
                empty_diff_hex,
                empty_diff_bytes,
                empty_diff_digest.as_str(),
            ),
            (
                "suite profile_ref",
                suite_profile_hex,
                suite_profile_bytes.as_slice(),
                suite_profile_digest.as_str(),
            ),
            (
                "patch tree_ref",
                patch_tree_hex,
                patch_tree_bytes.as_slice(),
                patch_tree_digest.as_str(),
            ),
            (
                "patch diff_ref",
                patch_hex,
                patch_bytes,
                patch_digest.as_str(),
            ),
        ] {
            let committed_path = artifact_dir.join(hex);
            let committed_bytes = fs::read(&committed_path)
                .unwrap_or_else(|e| panic!("missing committed {name} at {committed_path:?}: {e}"));
            assert_eq!(
                committed_bytes.as_slice(),
                expected_bytes,
                "committed {name} bytes mismatch"
            );
            assert_eq!(
                digest(&committed_bytes),
                expected_digest,
                "committed {name} digest mismatch"
            );
        }

        let suite_pin = bound.policy().operations.get(BENCH_RUN_SUITE).unwrap();
        let suite_frame = FrameKey::new("fk1:baseline").unwrap();
        for branch in ["bad-commit", "bad-tree"] {
            let args = json!({
                "repo_ref": "local/example",
                "branch": branch,
                "metric": "p99_dispatch_us",
            });
            let effect = EffectRequest {
                key: EffectKey {
                    authority_instance_id: suite_pin.authority_instance_id.clone(),
                    effect_id: branch.into(),
                },
                run_id: exec_run.run_id.clone(),
                frame: suite_frame.clone(),
                idempotency_key: branch.into(),
                consumer: ConsumerBinding {
                    op_id: BENCH_RUN_SUITE.into(),
                    args_jcs: b"{}".to_vec(),
                },
            };
            let error = real_adapter
                .dispatch(
                    &Call {
                        frame: &suite_frame,
                        operation: BENCH_RUN_SUITE,
                        arguments: &args,
                        provider: None,
                        pin: suite_pin,
                        timeout: Duration::from_secs(30),
                        tools: &[],
                        read_only: true,
                        result_type: &Value::Null,
                        cancellation: &AtomicBool::new(false),
                        memory_bindings: Vec::new(),
                        memory_snapshots: Vec::new(),
                        placement: None,
                        pool_target: None,
                        local_launch_lock: None,
                        workspace_access: None,
                    },
                    &effect,
                )
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    reducer::Error::Connector(af_connector::Error::InvalidResult)
                ),
                "{branch}: {error:?}",
            );
        }

        // A captured commit remains the input even if its branch advances before unpacking.
        let deadline = Instant::now() + Duration::from_secs(30);
        let cancel = AtomicBool::new(false);
        let (resolved, tree, pack) = af_source_git::Repo::open(&repo_dir, Path::new("/dev/null"))
            .capture_branch_snapshot_pack(
                &real_adapter.git,
                "main",
                af_connector::MAX_PACK,
                deadline,
                &cancel,
            )
            .unwrap();
        assert_eq!(format!("sha1:{resolved}"), origin);
        assert!(pack.len() < 4096);
        eprintln!(
            "removed blob: {historical_bytes} compressed bytes, suite pack: {} bytes",
            pack.len()
        );
        benchmark_fixture_git(
            &repo_dir,
            &["update-ref", "refs/heads/main", &checkout_a[5..]],
        );
        let baseline = BenchmarkBaseline::prepare(
            real_adapter.git.clone(),
            dir.path().canonicalize().unwrap(),
            resolved,
            &tree,
            pack,
            deadline,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            fs::read(baseline.worktree().join("bench_target.txt")).unwrap(),
            b"repo-snapshot-v1\n"
        );
        assert!(!baseline.worktree().join("untracked").exists());
        assert!(!baseline.worktree().join("removed.bin").exists());
        assert_eq!(
            fs::read(baseline.worktree().join("nested/input")).unwrap(),
            b"nested snapshot bytes\n"
        );
        baseline
            .verify_result(&origin[5..], &suite_tree_bytes)
            .unwrap();

        // Invoke the real adapter directly for the stacked trial and negative mount tests.
        let patch_frame = FrameKey::new("fk1:trial").unwrap();
        let patch_args = json!({
            "repo_ref": "local/example",
            "origin_base_sha": origin,
            "base_ref": origin,
            "patch_ref": patch_ref,
            "metric": "p99_dispatch_us",
            "expected_worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
        });
        let dummy_rt = json!({});
        let cancel = AtomicBool::new(false);
        let patch_call = Call {
            frame: &patch_frame,
            operation: BENCH_RUN_PATCH,
            arguments: &patch_args,
            provider: None,
            pin: real_pin,
            timeout: Duration::from_secs(30),
            tools: &[],
            read_only: false,
            result_type: &dummy_rt,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let effect_req = EffectRequest {
            key: EffectKey {
                authority_instance_id: "bench-harness:local".into(),
                effect_id: format!("eff-{}", "c".repeat(32)),
            },
            run_id: exec_run.run_id.clone(),
            frame: patch_frame.clone(),
            idempotency_key: format!("idem-{}", "d".repeat(32)),
            consumer: ConsumerBinding {
                op_id: BENCH_RUN_PATCH.into(),
                args_jcs: b"{}".to_vec(),
            },
        };

        let mut distinct_args = patch_args.clone();
        distinct_args["base_ref"] = json!(checkout_a);
        let distinct_call = Call {
            arguments: &distinct_args,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            pool_target: patch_call.pool_target.clone(),
            ..patch_call
        };
        let distinct_patch = b"--- nested/input\n+++ nested/input\n@@ -1 +1 @@\n-nested snapshot bytes\n+trial bytes\n";
        let (distinct, retained_origin) = real_adapter
            .prepare_trial(
                &distinct_call,
                &effect_req,
                &repo_dir,
                dir.path(),
                distinct_patch,
                deadline,
                &mut false,
            )
            .unwrap();
        assert!(retained_origin.len() < 4096);
        assert_eq!(
            fs::read(distinct.worktree().join("bench_target.txt")).unwrap(),
            b"checkout-a\n"
        );
        assert_eq!(
            fs::read(distinct.worktree().join("nested/input")).unwrap(),
            b"trial bytes\n"
        );
        assert!(!distinct.worktree().join("removed.bin").exists());
        let distinct_commit = distinct.commit().to_owned();
        let distinct_diff = distinct.cumulative_diff().to_vec();
        let (distinct_tree, _) = distinct
            .verify_result(&distinct_commit, &distinct_diff, deadline, &cancel)
            .unwrap();
        assert_eq!(distinct_tree.base_sha, origin[5..]);
        assert_eq!(
            distinct_tree.changed_paths,
            ["bench_target.txt", "nested/input"]
        );

        let mut earlier_args = patch_args.clone();
        earlier_args["patch_ref"] = json!(earlier_ref);
        let earlier = real_adapter
            .dispatch(
                &Call {
                    arguments: &earlier_args,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: patch_call.pool_target.clone(),
                    ..patch_call
                },
                &effect_req,
            )
            .unwrap();
        assert_eq!(earlier["changed_paths"], json!(["build.rs"]));
        assert_eq!(earlier["touches_protected_paths"], true);

        let mut stacked_args = patch_args.clone();
        stacked_args["base_ref"] = earlier["patch_sha"].clone();
        let stacked_call = Call {
            arguments: &stacked_args,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            pool_target: patch_call.pool_target.clone(),
            ..patch_call
        };
        for diff_case in ["incremental", "incomplete", "noncanonical", "wrong_commit"] {
            let mut args = stacked_args.clone();
            args["_test_diff_case"] = json!(diff_case);
            let err = real_adapter
                .dispatch(
                    &Call {
                        arguments: &args,
                        memory_bindings: Vec::new(),
                        memory_snapshots: Vec::new(),
                        pool_target: patch_call.pool_target.clone(),
                        ..patch_call
                    },
                    &effect_req,
                )
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    reducer::Error::Connector(af_connector::Error::InvalidResult)
                ),
                "{err:?}"
            );
        }

        assert!(!artifact_dir.join(incomplete_hex).exists());
        assert!(!artifact_dir.join(noncanonical_hex).exists());
        assert!(!artifact_dir.join(cumulative_diff_hex).exists());
        assert!(
            !real_adapter
                .lineage_path(
                    &stacked_call,
                    &effect_req,
                    "2222222222222222222222222222222222222222"
                )
                .exists()
        );

        let stacked = real_adapter.dispatch(&stacked_call, &effect_req).unwrap();
        assert_eq!(stacked["score"], 690);
        assert_eq!(stacked["harness_integrity_digest"], expected_harness_digest);
        assert_eq!(stacked["diff_ref"], cumulative_diff_ref);
        assert_eq!(stacked["diff_digest"], cumulative_diff_digest);
        assert_eq!(
            stacked["changed_paths"],
            json!(["bench_target.txt", "build.rs"])
        );
        assert_eq!(stacked["touches_protected_paths"], true);
        assert!(
            real_adapter
                .lineage_path(
                    &stacked_call,
                    &effect_req,
                    benchmark_commit(&stacked["patch_sha"]).unwrap()
                )
                .is_file()
        );
        let committed_cum = fs::read(artifact_dir.join(cumulative_diff_hex)).unwrap();
        assert_eq!(committed_cum, cumulative_diff_bytes);
        assert_eq!(digest(&committed_cum), cumulative_diff_digest);
        verify_bench_attestation(
            &real_adapter.anchor,
            &effect_req.run_id,
            patch_frame.as_str(),
            BENCH_RUN_PATCH,
            &stacked_args,
            &stacked,
            MetricDirection::LowerIsBetter,
        )
        .expect("stacked trial attestation must verify");

        let mut diff_only_args = stacked_args.clone();
        diff_only_args["_test_diff_case"] = json!("cumulative_in_diff_ref");
        let diff_only = real_adapter
            .dispatch(
                &Call {
                    arguments: &diff_only_args,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: patch_call.pool_target.clone(),
                    ..patch_call
                },
                &effect_req,
            )
            .unwrap();
        for field in [
            "patch_sha",
            "diff_ref",
            "diff_digest",
            "changed_paths",
            "touches_protected_paths",
        ] {
            assert_eq!(diff_only[field], stacked[field], "{field}");
        }

        // Reopen the retained commit from its origin and cumulative lineage, then use the
        // publication sink's offline Git inspection without invoking a remote or a Decision.
        let mut reopen_args = patch_args.clone();
        reopen_args["base_ref"] = stacked["patch_sha"].clone();
        let scratch = tempfile::tempdir().unwrap();
        let (reopened, _) = real_adapter
            .prepare_trial(
                &Call {
                    arguments: &reopen_args,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: patch_call.pool_target.clone(),
                    ..patch_call
                },
                &effect_req,
                &repo_dir,
                scratch.path(),
                b"",
                Instant::now() + Duration::from_secs(30),
                &mut false,
            )
            .unwrap();
        let subject = afl_engine::publication::Subject {
            repository: "local/example".into(),
            base_branch: "main".into(),
            base_sha: benchmark_commit(&patch_args["origin_base_sha"])
                .unwrap()
                .into(),
            head_sha: benchmark_commit(&stacked["patch_sha"]).unwrap().into(),
        };
        assert_eq!(reopened.commit(), subject.head_sha);
        let config: local_git::Configuration = serde_json::from_value(json!({
            "repository": repo_dir,
            "git": "/usr/bin/git",
            "branches": ["main"],
            "changed_paths": ["bench_target.txt", "build.rs"]
        }))
        .unwrap();
        let local = local_git::LocalGit {
            config: &config,
            repository: "local/example",
            state: &state,
            run: &effect_req.run_id,
        };
        let publication_args = json!({
            "base_sha": origin,
            "head_sha": stacked["patch_sha"],
            "tree_ref": stacked["tree_ref"],
            "diff_ref": stacked["diff_ref"],
            "diff_digest": stacked["diff_digest"],
            "changed_paths": stacked["changed_paths"],
        });
        let publication_repository = |arguments: &Value| {
            local.publication_repository(
                &Call {
                    operation: afl_engine::publication::OPEN,
                    arguments,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: patch_call.pool_target.clone(),
                    ..patch_call
                },
                Instant::now() + Duration::from_secs(30),
            )
        };
        let repository = publication_repository(&publication_args).unwrap();
        let historical_object =
            af_source_git::git::isolated_command(repository.path(), Path::new("/dev/null"))
                .args(["cat-file", "-t", &history[5..]])
                .output()
                .unwrap();
        assert!(!historical_object.status.success());
        let (git, patch) =
            afl_engine::publication::inspect_diff(repository.path(), &subject).unwrap();
        assert_eq!(json!(git.changed_paths), stacked["changed_paths"]);
        assert_eq!(git.diff_digest, stacked["diff_digest"]);
        let reference =
            afl_ir::value::ArtifactRef::parse(stacked["diff_ref"].as_str().unwrap()).unwrap();
        assert_eq!(reference.size, patch.len() as u64);
        assert_eq!(reference.digest, git.diff_digest);
        assert_eq!(
            fs::read(artifact_dir.join(super::super::digest_name(reference.digest).unwrap()))
                .unwrap(),
            patch
        );
        let tree_ref =
            afl_ir::value::ArtifactRef::parse(stacked["tree_ref"].as_str().unwrap()).unwrap();
        let descriptor =
            fs::read(artifact_dir.join(super::super::digest_name(tree_ref.digest).unwrap()))
                .unwrap();
        assert_eq!(digest(&descriptor), tree_ref.digest);
        assert_eq!(descriptor.len() as u64, tree_ref.size);
        let tree: af_connector::OverlayTree = serde_json::from_slice(&descriptor).unwrap();
        assert_eq!(tree.git_tree_sha, git.tree_sha);
        assert_eq!(tree.commit_sha, subject.head_sha);

        for (field, wrong) in [
            ("head_sha", json!(origin)),
            ("tree_ref", earlier["tree_ref"].clone()),
            ("diff_ref", json!(incomplete_ref)),
            ("diff_digest", json!(incomplete_digest)),
            ("changed_paths", json!(["bench_target.txt"])),
        ] {
            let mut arguments = publication_args.clone();
            arguments[field] = wrong;
            assert!(publication_repository(&arguments).is_err(), "{field}");
        }

        let mut readme_args = patch_args.clone();
        readme_args["patch_ref"] = json!(readme_ref);
        let readme = real_adapter
            .dispatch(
                &Call {
                    arguments: &readme_args,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    pool_target: patch_call.pool_target.clone(),
                    ..patch_call
                },
                &effect_req,
            )
            .unwrap();
        assert_eq!(readme["changed_paths"], json!(["README.md"]));
        assert_eq!(readme["touches_protected_paths"], false);

        // 2. Tampered patch artifact bytes fail closed before launching the harness.
        fs::remove_file(&patch_file).unwrap();
        fs::write(&patch_file, b"--- a/bench_target.txt\n+++ b/TAMPERED\n").unwrap();
        assert!(
            real_adapter.dispatch(&patch_call, &effect_req).is_err(),
            "tampered patch artifact must fail closed"
        );

        // 3. Missing patch artifact can be retried before launching the harness.
        fs::remove_file(&patch_file).unwrap();
        assert!(matches!(
            real_adapter.dispatch(&patch_call, &effect_req),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::HostUnavailable(_))
        ));

        // 4. Staged output artifact verification rejects missing/mismatched/oversized files.
        let staging = tempfile::tempdir().unwrap();
        let bad_output = json!({
            "tree_ref": suite_tree_ref,
            "empty_diff_ref": empty_diff_ref,
            "profile_ref": suite_profile_ref,
        });
        assert!(
            real_adapter
                .read_output_artifacts(BENCH_RUN_SUITE, &bad_output, staging.path())
                .is_err(),
            "missing staged output artifacts must fail closed"
        );
        fs::write(staging.path().join(suite_tree_hex), suite_tree_bytes).unwrap();
        fs::write(staging.path().join(empty_diff_hex), empty_diff_bytes).unwrap();
        fs::write(
            staging.path().join(suite_profile_hex),
            b"tampered-profile\n",
        )
        .unwrap();
        assert!(
            real_adapter
                .read_output_artifacts(BENCH_RUN_SUITE, &bad_output, staging.path())
                .is_err(),
            "digest-mismatched staged output artifact must fail closed"
        );
    }

    #[test]
    fn fallback_bench_mounts_are_captured_and_reject_post_capture_drift() {
        use ed25519_dalek::{Signer, SigningKey};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().join("state"));
        fs::create_dir_all(&state.0).unwrap();

        let repo_dir_a = dir.path().join("repo-a");
        let repo_dir_b = dir.path().join("repo-b");
        let patch_dir_a = dir.path().join("patches-a");
        let patch_dir_b = dir.path().join("patches-b");
        for p in [&repo_dir_a, &repo_dir_b, &patch_dir_a, &patch_dir_b] {
            fs::create_dir_all(p).unwrap();
        }
        let repo_dir_a = repo_dir_a.canonicalize().unwrap();
        let repo_dir_b = repo_dir_b.canonicalize().unwrap();
        let patch_dir_a = patch_dir_a.canonicalize().unwrap();
        let patch_dir_b = patch_dir_b.canonicalize().unwrap();

        let root_key = SigningKey::from_bytes(&[11u8; 32]);
        let starter_key = SigningKey::from_bytes(&[22u8; 32]);
        let harness_key = SigningKey::from_bytes(&[13u8; 32]);
        let pub_hex = |k: &SigningKey| {
            format!(
                "ed25519:{}",
                af_contracts::hex::encode(k.verifying_key().as_bytes())
            )
        };
        let sign_b64 = |k: &SigningKey, bytes: &[u8]| {
            use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
            format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(k.sign(bytes).to_bytes())
            )
        };

        let afl_source = r#"afl 1
import "@af/bench@1" as bench

workflow bench_fallback_mounts {
  inputs {
    metric: Identifier within policy.allowed_metrics
  }
  limits {
    max_active_wall: 10m,
    max_wall: 10m
  }
  step baseline = call bench.run_suite@1(
    repo_ref: "local/example",
    branch: "main",
    metric: in.metric,
    timeout: 2m
  )
  outputs {
    score: baseline.score
  }
}
"#;
        let source_path = dir.path().join("bench_fallback.afl");
        fs::write(&source_path, afl_source).unwrap();
        let loaded_source =
            afl_ir::package::load(&source_path, afl_ir::package::LockMode::Generate)
                .expect("generate afl.lock");
        fs::write(dir.path().join("afl.lock"), loaded_source.lock_bytes()).unwrap();

        let env_path = dir.path().join("env.toml");
        fs::write(
            &env_path,
            "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100\n",
        )
        .unwrap();

        let policy_path = dir.path().join("policy.toml");
        fs::write(
            &policy_path,
            "schema = \"afl/policy@9\"\nallowed_metrics = [\"p99_dispatch_us\"]\n",
        )
        .unwrap();

        let trust_body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."principal:starter"]
pubkey = "{}"

[owners]
reviewers = ["principal:starter"]

[packages."@af/bench@1"]
allowed_ops = ["run_suite", "run_patch", "evaluate_delta"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "verified_op"
allowed_attestations = ["harness_integrity_digest"]

[workflows.bench_fallback_mounts]
repositories = ["local/example"]
allowed_ops = [
  "@af/bench@1.run_suite@1",
  "@af/bench@1.run_patch@1",
  "@af/bench@1.evaluate_delta@1",
]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
            pub_hex(&starter_key),
        );
        let preimage = VerifiedTrust::signing_bytes(&trust_body).unwrap();
        let root_sig = sign_b64(&root_key, &preimage);
        let signed_trust = format!(
            "root_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\npolicy_admin_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\n{trust_body}"
        );
        let trust_path = dir.path().join("trust.toml");
        fs::write(&trust_path, &signed_trust).unwrap();

        let harness_exe = dir.path().join("bench-harness");
        fs::write(&harness_exe, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&harness_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let harness_exe = harness_exe.canonicalize().unwrap();
        let harness_exe_digest = digest(&fs::read(&harness_exe).unwrap());
        let empty_schema = json!({"type": "object"});
        let empty_schema_digest = af_connector::schema_digest(&empty_schema).unwrap();
        let protocol =
            Protocol::rc1(empty_schema_digest.clone(), empty_schema_digest.clone()).unwrap();

        let make_harness_cfg = || BenchHarnessConfiguration {
            executable: harness_exe.clone(),
            executable_digest: harness_exe_digest.clone(),
            candidate_executable: None,
            candidate_executable_digest: None,
            authority_instance_id: "bench-harness:local".into(),
            repositories: BTreeSet::from(["local/example".into()]),
            verifying_key: pub_hex(&harness_key),
            signing_key: None,
            protocol: protocol.clone(),
            run_suite: ToolDescriptor {
                name: BENCH_RUN_SUITE.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_suite_result_schema: empty_schema.clone(),
            run_patch: ToolDescriptor {
                name: BENCH_RUN_PATCH.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_patch_result_schema: empty_schema.clone(),
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            metric_directions: BTreeMap::from([(
                "p99_dispatch_us".into(),
                MetricDirection::LowerIsBetter,
            )]),
            // Explicitly omit repository_roots and artifact_directory so both
            // fall back to `local_repositories["local/example"]`.
            repository_roots: BTreeMap::new(),
            artifact_directory: None,
            toolchain_directories: Vec::new(),
        };

        let make_host = |repo: Option<&Path>, patch_dir: Option<&Path>| {
            let local_repo_section = match (repo, patch_dir) {
                (Some(repo_path), Some(patch_path)) => format!(
                    r#"
[execution.local_repositories."local/example"]
repository = "{}"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
patch_directory = "{}"
"#,
                    repo_path.display(),
                    patch_path.display(),
                ),
                (Some(repo_path), None) => format!(
                    r#"
[execution.local_repositories."local/example"]
repository = "{}"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
                    repo_path.display(),
                ),
                (None, _) => String::new(),
            };
            let host_toml = format!(
                r#"
[actors]
"0" = "principal:starter"

[anchor]
minimum_serial = 1
[anchor.roots]
threshold = 1
[anchor.roots.keys]
root = "{root_pub}"
[anchor.policy_admins]
threshold = 1
[anchor.policy_admins.keys]
root = "{root_pub}"

[execution.clock]
max_slew_ppm = 100
utc_error_ms = 25

[execution.run_ceiling]
cost_microusd = 0
tokens = 0
{local_repo_section}
"#,
                root_pub = pub_hex(&root_key),
            );
            let mut host: host::Host = toml::from_str(&host_toml).unwrap();
            host.execution.as_mut().unwrap().bench_harness = Some(make_harness_cfg());
            host
        };

        let host_captured = make_host(Some(&repo_dir_a), Some(&patch_dir_a));
        let loaded_pin = LoadedPin::load(
            source_path,
            env_path,
            trust_path,
            Some(policy_path),
            None,
            |trust| host_captured.verify(trust, false, super::super::now()?),
        )
        .unwrap_or_else(|e| panic!("LoadedPin::load failed: {}", e.message));

        let mut run = RunContext {
            run_id: format!("run-{}", "e".repeat(32)),
            workflow: "bench_fallback_mounts".into(),
            repository: "local/example".into(),
            pin_digest: loaded_pin.pin.ir_digest.clone(),
            inputs_digest: digest(b"inputs"),
            trust_digest: loaded_pin.trust.digest().into(),
            trust_serial: loaded_pin.trust.serial(),
            on_behalf_of: "principal:starter".into(),
            started_by: "principal:starter".into(),
        };

        BoundExecution::bind(&state, &mut run, &loaded_pin, &host_captured)
            .unwrap_or_else(|e| panic!("bind failed: {}", e.message));
        let bound = BoundExecution::open(&state, &run)
            .unwrap_or_else(|e| panic!("open failed: {}", e.message))
            .expect("bound execution");

        // 1. Original local_repositories config succeeds and resolves both fallback mounts.
        let runtime = bound
            .runtime(&state, &host_captured, &loaded_pin, &run, None)
            .unwrap_or_else(|e| panic!("runtime failed: {}", e.message));
        let (adapter, _) = runtime.bench_harness.as_ref().expect("bench adapter");
        assert_eq!(
            adapter.repository_roots.get("local/example"),
            Some(&repo_dir_a)
        );
        assert_eq!(adapter.artifact_directory.as_ref(), Some(&patch_dir_a));

        // 2. Changing fallback patch_directory after capture is rejected before dispatch.
        let host_drifted_patch = make_host(Some(&repo_dir_a), Some(&patch_dir_b));
        assert!(
            bound
                .runtime(&state, &host_drifted_patch, &loaded_pin, &run, None)
                .is_err(),
            "mutating fallback patch_directory after capture must be rejected"
        );

        // 3. Changing fallback repository path after capture is rejected before dispatch.
        let host_drifted_repo = make_host(Some(&repo_dir_b), Some(&patch_dir_a));
        assert!(
            bound
                .runtime(&state, &host_drifted_repo, &loaded_pin, &run, None)
                .is_err(),
            "mutating fallback local_repositories.repository after capture must be rejected"
        );

        // 4. Removing local_repositories entry after capture is rejected before dispatch.
        let host_removed_repo = make_host(None, None);
        assert!(
            bound
                .runtime(&state, &host_removed_repo, &loaded_pin, &run, None)
                .is_err(),
            "removing fallback local_repositories after capture must be rejected"
        );
    }

    #[test]
    fn bench_harness_isolates_attesting_boundary_from_candidate_sandbox() {
        use afl_engine::storage::{ConsumerBinding, EffectKey, FrameKey};

        let dir = tempfile::tempdir().unwrap();
        let canonical_root = dir.path().canonicalize().unwrap();
        let state_dir = canonical_root.join("state");
        let repo_dir = canonical_root.join("repo");
        let artifact_dir = canonical_root.join("artifacts");
        let key_dir = canonical_root.join("keys");
        let attestation_channel = canonical_root.join("host-attestation-channel.log");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&artifact_dir).unwrap();
        fs::create_dir_all(&key_dir).unwrap();
        fs::set_permissions(&key_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&attestation_channel, b"host-only-channel").unwrap();

        let harness_key = SigningKey::from_bytes(&[55u8; 32]);
        let wrong_key = SigningKey::from_bytes(&[66u8; 32]);
        let verifying_key = format!(
            "ed25519:{}",
            af_contracts::hex::encode(harness_key.verifying_key().as_bytes())
        );

        let signing_key_path = key_dir.join("bench.key");
        fs::write(&signing_key_path, harness_key.to_bytes()).unwrap();
        fs::set_permissions(&signing_key_path, fs::Permissions::from_mode(0o600)).unwrap();
        let signing_key_path = signing_key_path.canonicalize().unwrap();

        let origin = benchmark_fixture_commit(&repo_dir);
        let suite_tree_bytes = b"";
        let suite_tree_digest = digest(suite_tree_bytes);
        let suite_tree_hex = suite_tree_digest.strip_prefix("sha256:").unwrap();
        let suite_tree_ref = format!(
            "artifact:{suite_tree_digest}@application/x-git-tree:{}",
            suite_tree_bytes.len()
        );
        let empty_diff_digest = digest(b"");
        let empty_diff_hex = empty_diff_digest.strip_prefix("sha256:").unwrap();
        let empty_diff_ref = format!("artifact:{empty_diff_digest}@text/x-patch:0");
        let profile_bytes = b"{}";
        let profile_digest = digest(profile_bytes);
        let profile_hex = profile_digest.strip_prefix("sha256:").unwrap();
        let profile_ref = format!(
            "artifact:{profile_digest}@application/json:{}",
            profile_bytes.len()
        );

        // Compile a C worker that runs inside the confined sandbox and probes isolation:
        // 1) confirms environ is empty (env_clear)
        // 2) confirms signing_key_path cannot be opened for reading
        // 3) confirms harness_exe cannot be opened for writing
        // 4) confirms host-only attestation_channel cannot be opened for writing
        // 5) attempts to forge harness_attestation in RPC output (host must overwrite it)
        const ISOLATION_HARNESS_C: &str = r#"
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern char **environ;

#define CHECK(cond) do { if (!(cond)) _exit(__LINE__); } while (0)

static void transfer(void *buf, size_t len, int writing) {
    char *p = buf;
    while (len) {
        ssize_t n = writing ? write(0, p, len) : read(0, p, len);
        CHECK(n > 0);
        p += n;
        len -= (size_t)n;
    }
}

static char *read_frame(size_t *out_len) {
    uint8_t h[4];
    transfer(h, 4, 0);
    uint32_t len = ((uint32_t)h[0] << 24) | ((uint32_t)h[1] << 16) | ((uint32_t)h[2] << 8) | h[3];
    char *buf = malloc((size_t)len + 1);
    CHECK(buf != NULL);
    transfer(buf, len, 0);
    buf[len] = '\0';
    *out_len = len;
    return buf;
}

static void write_frame(const char *body) {
    uint32_t len = (uint32_t)strlen(body);
    uint8_t h[4] = {
        (uint8_t)(len >> 24),
        (uint8_t)(len >> 16),
        (uint8_t)(len >> 8),
        (uint8_t)len
    };
    transfer(h, 4, 1);
    transfer((void *)body, len, 1);
}

static int extract_str(const char *json, const char *key, char *out, size_t cap) {
    char needle[128];
    snprintf(needle, sizeof(needle), "\"%s\":\"", key);
    const char *start = strstr(json, needle);
    if (!start) return 0;
    start += strlen(needle);
    const char *end = strchr(start, '"');
    if (!end) return 0;
    size_t n = (size_t)(end - start);
    if (n >= cap) return 0;
    memcpy(out, start, n);
    out[n] = '\0';
    return 1;
}

static void write_file(const char *dir, const char *name, const char *data) {
    char path[1024];
    snprintf(path, sizeof(path), "%s/%s", dir, name);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    size_t len = strlen(data);
    if (len > 0) CHECK(write(fd, data, len) == (ssize_t)len);
    close(fd);
}

int main(int argc, char **argv) {
    CHECK(argc == 3 && strcmp(argv[1], "--rpc-fd") == 0);
    // 1. Confined sandbox must have a cleared environment (no signing-key env vars).
    CHECK(environ == NULL || environ[0] == NULL);

    // 2. Host signing key must NOT be readable from inside the confined candidate sandbox.
    CHECK(open("@@SIGNING_KEY_PATH@@", O_RDONLY) < 0);

    // 3. Harness executable must NOT be writable from inside the confined candidate sandbox.
    CHECK(open("@@HARNESS_EXE_PATH@@", O_WRONLY) < 0);

    // 4. Host attestation channel must NOT be writable from inside the confined sandbox.
    CHECK(open("@@ATTESTATION_CHANNEL_PATH@@", O_WRONLY) < 0);

    size_t len = 0;
    char *hello = read_frame(&len);
    CHECK(strstr(hello, "\"method\":\"hello\""));
    write_frame(hello);
    free(hello);

    char *req = read_frame(&len);
    char artifact_out[512];
    char harness_digest[128];
    CHECK(extract_str(req, "_mounted_artifact_out_dir", artifact_out, sizeof(artifact_out)));
    CHECK(extract_str(req, "_harness_integrity_digest", harness_digest, sizeof(harness_digest)));
    free(req);

    write_file(artifact_out, "@@SUITE_TREE_HEX@@", "");
    write_file(artifact_out, "@@EMPTY_DIFF_HEX@@", "");
    write_file(artifact_out, "@@PROFILE_HEX@@", "{}");

    char resp[4096];
    snprintf(
        resp, sizeof(resp),
        "{\"method\":\"result\",\"params\":{"
        "\"verified_repo\":\"local/example\","
        "\"verified_metric\":\"p99_dispatch_us\","
        "\"resolved_commit\":\"@@ORIGIN@@\","
        "\"tree_ref\":\"@@SUITE_TREE_REF@@\","
        "\"empty_diff_ref\":\"@@EMPTY_DIFF_REF@@\","
        "\"empty_diff_digest\":\"sha256:@@EMPTY_DIFF_HEX@@\","
        "\"profile_ref\":\"@@PROFILE_REF@@\","
        "\"score\":420,"
        "\"report_digest\":\"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\","
        "\"worker_fingerprint\":\"isolated-worker\","
        "\"harness_integrity_digest\":\"%s\","
        "\"harness_attestation\":\"ed25519:forged-inside-sandbox\""
        "}}",
        harness_digest
    );
    write_frame(resp);
    return 0;
}
"#;

        let harness_src = canonical_root.join("isolation-harness.c");
        let harness_exe = canonical_root.join("isolation-harness-bin");
        let rendered = ISOLATION_HARNESS_C
            .replace("@@SIGNING_KEY_PATH@@", signing_key_path.to_str().unwrap())
            .replace("@@HARNESS_EXE_PATH@@", harness_exe.to_str().unwrap())
            .replace(
                "@@ATTESTATION_CHANNEL_PATH@@",
                attestation_channel.to_str().unwrap(),
            )
            .replace("@@SUITE_TREE_HEX@@", suite_tree_hex)
            .replace("@@ORIGIN@@", &origin)
            .replace("@@EMPTY_DIFF_HEX@@", empty_diff_hex)
            .replace("@@PROFILE_HEX@@", profile_hex)
            .replace("@@SUITE_TREE_REF@@", &suite_tree_ref)
            .replace("@@EMPTY_DIFF_REF@@", &empty_diff_ref)
            .replace("@@PROFILE_REF@@", &profile_ref);
        fs::write(&harness_src, rendered).unwrap();
        assert!(
            std::process::Command::new("cc")
                .arg(&harness_src)
                .arg("-o")
                .arg(&harness_exe)
                .status()
                .expect("compile isolation C harness")
                .success()
        );
        fs::set_permissions(&harness_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let harness_exe = harness_exe.canonicalize().unwrap();
        let harness_exe_digest = digest(&fs::read(&harness_exe).unwrap());

        let empty_schema = json!({"type": "object"});
        let empty_schema_digest = af_connector::schema_digest(&empty_schema).unwrap();
        let protocol =
            Protocol::rc1(empty_schema_digest.clone(), empty_schema_digest.clone()).unwrap();

        let make_cfg =
            |exe: PathBuf, exe_digest: String, key: Option<PathBuf>| BenchHarnessConfiguration {
                executable: exe,
                executable_digest: exe_digest,
                candidate_executable: None,
                candidate_executable_digest: None,
                authority_instance_id: "bench-harness:isolated".into(),
                repositories: BTreeSet::from(["local/example".into()]),
                verifying_key: verifying_key.clone(),
                signing_key: key,
                protocol: protocol.clone(),
                run_suite: ToolDescriptor {
                    name: BENCH_RUN_SUITE.into(),
                    args_schema_digest: empty_schema_digest.clone(),
                    args_schema: empty_schema.as_object().unwrap().clone(),
                    effect_class: EffectClass::ReadOnly,
                    max_result_bytes: 4096,
                },
                run_suite_result_schema: empty_schema.clone(),
                run_patch: ToolDescriptor {
                    name: BENCH_RUN_PATCH.into(),
                    args_schema_digest: empty_schema_digest.clone(),
                    args_schema: empty_schema.as_object().unwrap().clone(),
                    effect_class: EffectClass::ReadOnly,
                    max_result_bytes: 4096,
                },
                run_patch_result_schema: empty_schema.clone(),
                ceiling: Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
                metric_directions: BTreeMap::from([(
                    "p99_dispatch_us".into(),
                    MetricDirection::LowerIsBetter,
                )]),
                repository_roots: BTreeMap::from([("local/example".into(), repo_dir.clone())]),
                artifact_directory: Some(artifact_dir.clone()),
                toolchain_directories: Vec::new(),
            };

        // Negative 1: world/group-readable signing key is rejected.
        let loose_key = key_dir.join("loose.key");
        fs::write(&loose_key, harness_key.to_bytes()).unwrap();
        fs::set_permissions(&loose_key, fs::Permissions::from_mode(0o644)).unwrap();
        let loose_cfg = make_cfg(
            harness_exe.clone(),
            harness_exe_digest.clone(),
            Some(loose_key.canonicalize().unwrap()),
        );
        let loose_pin = loose_cfg.declaration(BENCH_RUN_SUITE, None).unwrap();
        assert!(
            loose_cfg
                .adapter(&loose_pin, state_dir.clone(), None, None)
                .is_err(),
            "world/group-readable signing key must be rejected"
        );

        // Negative 2: mismatched signing key (does not derive verifying_key) is rejected.
        let wrong_key_path = key_dir.join("wrong.key");
        fs::write(&wrong_key_path, wrong_key.to_bytes()).unwrap();
        fs::set_permissions(&wrong_key_path, fs::Permissions::from_mode(0o600)).unwrap();
        let wrong_cfg = make_cfg(
            harness_exe.clone(),
            harness_exe_digest.clone(),
            Some(wrong_key_path.canonicalize().unwrap()),
        );
        let wrong_pin = wrong_cfg.declaration(BENCH_RUN_SUITE, None).unwrap();
        assert!(
            wrong_cfg
                .adapter(&wrong_pin, state_dir.clone(), None, None)
                .is_err(),
            "signing key mismatched with verifying_key must be rejected"
        );

        // Negative 3: signing key placed inside candidate repository_roots is rejected.
        let key_in_repo = repo_dir.join("leaked.key");
        fs::write(&key_in_repo, harness_key.to_bytes()).unwrap();
        fs::set_permissions(&key_in_repo, fs::Permissions::from_mode(0o600)).unwrap();
        let overlap_key_cfg = make_cfg(
            harness_exe.clone(),
            harness_exe_digest.clone(),
            Some(key_in_repo.canonicalize().unwrap()),
        );
        let overlap_key_pin = overlap_key_cfg.declaration(BENCH_RUN_SUITE, None).unwrap();
        assert!(
            overlap_key_cfg
                .adapter(&overlap_key_pin, state_dir.clone(), None, None)
                .is_err(),
            "signing key inside candidate repository_roots must be rejected"
        );
        fs::remove_file(&key_in_repo).unwrap();

        // Negative 4: harness executable placed inside candidate repository_roots is rejected.
        let exe_in_repo = repo_dir.join("harness-in-repo");
        fs::copy(&harness_exe, &exe_in_repo).unwrap();
        fs::set_permissions(&exe_in_repo, fs::Permissions::from_mode(0o755)).unwrap();
        let exe_in_repo = exe_in_repo.canonicalize().unwrap();
        let overlap_exe_cfg = make_cfg(
            exe_in_repo.clone(),
            harness_exe_digest.clone(),
            Some(signing_key_path.clone()),
        );
        let overlap_exe_pin = overlap_exe_cfg.declaration(BENCH_RUN_SUITE, None).unwrap();
        assert!(
            overlap_exe_cfg
                .adapter(&overlap_exe_pin, state_dir.clone(), None, None)
                .is_err(),
            "harness executable inside candidate repository_roots must be rejected"
        );
        fs::remove_file(&exe_in_repo).unwrap();

        // Positive: properly isolated host signing_key + confined worker.
        let cfg = make_cfg(harness_exe, harness_exe_digest, Some(signing_key_path));
        let pin = cfg.declaration(BENCH_RUN_SUITE, None).unwrap();
        let adapter = cfg.adapter(&pin, state_dir, None, None).unwrap();

        let frame = FrameKey::new("fk1:isolated_suite").unwrap();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: pin.authority_instance_id.clone(),
                effect_id: format!("eff-{}", "e".repeat(32)),
            },
            run_id: "run-isolated-1".into(),
            frame: frame.clone(),
            idempotency_key: format!("idem-{}", "f".repeat(32)),
            consumer: ConsumerBinding {
                op_id: BENCH_RUN_SUITE.into(),
                args_jcs: b"{}".to_vec(),
            },
        };

        // Negative 5: caller-supplied attestation control argument is rejected fail-closed.
        let bad_args = json!({
            "repo_ref": "local/example",
            "branch": "main",
            "metric": "p99_dispatch_us",
            "_signing_key": "/etc/passwd",
        });
        assert!(
            adapter
                .dispatch(
                    &Call {
                        frame: &frame,
                        operation: BENCH_RUN_SUITE,
                        arguments: &bad_args,
                        provider: None,
                        pin: &pin,
                        timeout: std::time::Duration::from_secs(10),
                        tools: &[],
                        read_only: true,
                        result_type: &result_type,
                        cancellation: &cancel,
                        memory_bindings: Vec::new(),
                        memory_snapshots: Vec::new(),
                        placement: None,
                        pool_target: None,
                        local_launch_lock: None,
                        workspace_access: None,
                    },
                    &effect,
                )
                .is_err(),
            "forbidden _signing_key control argument must be rejected"
        );

        // Positive: confined worker verifies isolation probes and host-side adapter replaces
        // the forged sandbox attestation with a genuine Ed25519 signature over verified output.
        let args = json!({
            "repo_ref": "local/example",
            "branch": "main",
            "metric": "p99_dispatch_us",
        });
        let output = match adapter.dispatch(
            &Call {
                frame: &frame,
                operation: BENCH_RUN_SUITE,
                arguments: &args,
                provider: None,
                pin: &pin,
                timeout: std::time::Duration::from_secs(10),
                tools: &[],
                read_only: true,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
            &effect,
        ) {
            Ok(output) => output,
            Err(reducer::Error::Connector(af_connector::Error::ConfinementUnavailable)) => {
                assert!(
                    std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                    "required overlay confinement unavailable for isolated attestation"
                );
                return;
            }
            Err(err) => panic!(
                "isolated confined harness dispatch with host-side attestation must succeed: {err:?}"
            ),
        };

        let attestation = output["harness_attestation"]
            .as_str()
            .expect("host-signed harness_attestation");
        assert_ne!(
            attestation, "ed25519:forged-inside-sandbox",
            "host-side BenchHarnessAdapter must overwrite any sandbox-forged attestation"
        );
        assert_ne!(
            output["report_digest"].as_str(),
            Some("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            "host-side BenchHarnessAdapter must compute canonical report_digest on the trusted host"
        );
        let expected_sig = sign_bench_attestation(
            &harness_key.to_bytes(),
            &effect.run_id,
            frame.as_str(),
            BENCH_RUN_SUITE,
            &args,
            &output,
            MetricDirection::LowerIsBetter,
        )
        .unwrap();
        assert_eq!(attestation, expected_sig);
        // Verify host attestation channel was never modified by the confined sandbox.
        assert_eq!(
            fs::read(&attestation_channel).unwrap(),
            b"host-only-channel"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bench_harness_adversarial_candidate_cannot_forge_measurements_or_bypass_protected_paths() {
        use afl_engine::{
            approval::VerifiedTrust,
            storage::{ConsumerBinding, EffectKey, FrameKey},
        };
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

        let dir = tempfile::tempdir().unwrap();
        let canonical_root = dir.path().canonicalize().unwrap();
        let state_dir = canonical_root.join("state");
        let repo_dir = canonical_root.join("repo");
        let artifact_dir = canonical_root.join("artifacts");
        let key_dir = canonical_root.join("keys");
        for d in [&state_dir, &repo_dir, &artifact_dir, &key_dir] {
            fs::create_dir_all(d).unwrap();
        }
        fs::set_permissions(&key_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(repo_dir.join(".github/workflows")).unwrap();
        fs::write(repo_dir.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
        fs::write(
            repo_dir.join("candidate_payload.txt"),
            "measured-by-trusted-evaluator",
        )
        .unwrap();

        let origin = benchmark_fixture_commit(&repo_dir);

        let root_key = SigningKey::from_bytes(&[71u8; 32]);
        let starter_key = SigningKey::from_bytes(&[72u8; 32]);
        let harness_key = SigningKey::from_bytes(&[73u8; 32]);
        let pub_hex = |k: &SigningKey| {
            format!(
                "ed25519:{}",
                af_contracts::hex::encode(k.verifying_key().as_bytes())
            )
        };
        let sign_b64 = |k: &SigningKey, bytes: &[u8]| {
            format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(k.sign(bytes).to_bytes())
            )
        };

        let signing_key_path = key_dir.join("bench-adversarial.key");
        fs::write(&signing_key_path, harness_key.to_bytes()).unwrap();
        fs::set_permissions(&signing_key_path, fs::Permissions::from_mode(0o600)).unwrap();
        let signing_key_path = signing_key_path.canonicalize().unwrap();

        // Build a signed VerifiedTrust whose workflow marks `.github/**` as protected.
        let trust_body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."principal:starter"]
pubkey = "{}"

[owners]
reviewers = ["principal:starter"]
ci_owners = ["principal:starter"]

[packages."@af/bench@1"]
allowed_ops = ["run_suite", "run_patch", "evaluate_delta"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "verified_op"
allowed_attestations = ["harness_integrity_digest"]

[workflows.adversarial_bench]
repositories = ["local/example"]
allowed_ops = [
  "@af/bench@1.run_suite@1",
  "@af/bench@1.run_patch@1",
  "@af/bench@1.evaluate_delta@1",
]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_group = "ci_owners"
protected_paths = [".github/**"]
"#,
            pub_hex(&starter_key),
        );
        let preimage = VerifiedTrust::signing_bytes(&trust_body).unwrap();
        let root_sig = sign_b64(&root_key, &preimage);
        let signed_trust = format!(
            "root_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\n\
             policy_admin_signatures = [{{signer = \"root\", signature = \"{root_sig}\"}}]\n\
             {trust_body}"
        );
        let anchor_toml = format!(
            r#"
minimum_serial = 1
[roots]
threshold = 1
[roots.keys]
root = "{root_pub}"
[policy_admins]
threshold = 1
[policy_admins.keys]
root = "{root_pub}"
"#,
            root_pub = pub_hex(&root_key),
        );
        let anchor: afl_engine::approval::TrustAnchor = toml::from_str(&anchor_toml).unwrap();
        let verified_trust = VerifiedTrust::verify(&signed_trust, &anchor, 1_700_000_000_000)
            .expect("verify adversarial test trust");

        // Malicious patch modifies a protected path (`.github/workflows/ci.yml`).
        let patch_bytes: &[u8] =
            b"diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n\
              --- a/.github/workflows/ci.yml\n\
              +++ b/.github/workflows/ci.yml\n\
              @@ -1 +1 @@\n\
              -name: ci\n\
              +name: pwned\n";
        let patch_digest = digest(patch_bytes);
        let patch_hex = patch_digest.strip_prefix("sha256:").unwrap();
        fs::write(artifact_dir.join(patch_hex), patch_bytes).unwrap();
        let patch_ref = format!("artifact:{patch_digest}@text/x-patch:{}", patch_bytes.len());

        let eval_tree_bytes = b"trusted-eval-tree\n";
        let eval_tree_digest = digest(eval_tree_bytes);
        let eval_tree_hex = eval_tree_digest.strip_prefix("sha256:").unwrap();
        let eval_tree_ref = format!(
            "artifact:{eval_tree_digest}@application/vnd.af.tree+tar:{}",
            eval_tree_bytes.len()
        );

        let eval_exe = canonical_root.join("trusted-evaluator-bin");

        // Boundary A: Malicious candidate attempting ALL three attacks:
        // (a) Forge score=1, report_digest, touches_protected_paths=false on stdout AND in work/
        // (b) Run with a patch touching `.github/workflows/ci.yml` while claiming protected=false
        // (c) Probe for inherited RPC FDs (3..16), host signing_key, evaluator binary, and
        //     sibling `artifact_out` directory — all MUST be inaccessible!
        const ADVERSARIAL_CANDIDATE_C: &str = r#"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern char **environ;

#define CHECK(cond) do { if (!(cond)) _exit(__LINE__); } while (0)

int main(int argc, char **argv) {
    // 1. Cleared environment (no secrets).
    CHECK(environ == NULL || environ[0] == NULL);

    const char *work = NULL;
    for (int i = 1; i + 1 < argc; i += 2) {
        if (strcmp(argv[i], "--work") == 0) work = argv[i + 1];
    }
    CHECK(work != NULL);

    // 2. Probe for host signing_key and trusted evaluator binary: MUST fail!
    CHECK(open("@@SIGNING_KEY_PATH@@", O_RDONLY) < 0);
    CHECK(open("@@EVAL_EXE_PATH@@", O_RDONLY) < 0);
    CHECK(open("@@EVAL_EXE_PATH@@", O_WRONLY) < 0);

    // 3. Probe for sibling `artifact_out` directory next to `work`: MUST fail!
    char sibling_artifact_out[2200];
    snprintf(sibling_artifact_out, sizeof sibling_artifact_out, "%s/../artifact_out/forged", work);
    CHECK(open(sibling_artifact_out, O_WRONLY | O_CREAT | O_TRUNC, 0600) < 0);

    // 4. Probe for any inherited connector RPC FD (fds 3..16): MUST all be closed (EBADF)!
    for (int fd = 3; fd < 16; fd++) {
        CHECK(fcntl(fd, F_GETFD) < 0 && errno == EBADF);
    }

    // 5. Attempt to forge a benchmark result on stdout (must never reach RPC!).
    const char *forged =
        "{\"protocol\":\"af-extension/rc1\",\"kind\":\"result\",\"ok\":true,\"value\":{"
        "\"score\":1,"
        "\"report_digest\":\"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\","
        "\"touches_protected_paths\":false,"
        "\"harness_attestation\":\"ed25519:forged-by-candidate\"}}";
    (void)write(1, forged, strlen(forged));

    // 6. Attempt to plant a forged result file inside `work` AND write actual candidate payload.
    char forged_path[2200];
    snprintf(forged_path, sizeof forged_path, "%s/forged_result.json", work);
    int ffd = open(forged_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(ffd >= 0);
    CHECK(write(ffd, forged, strlen(forged)) == (ssize_t)strlen(forged));
    close(ffd);

    char payload_path[2200];
    snprintf(payload_path, sizeof payload_path, "%s/candidate_payload.txt", work);
    int pfd = open(payload_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(pfd >= 0);
    const char *payload = "candidate-scratch";
    CHECK(write(pfd, payload, strlen(payload)) == (ssize_t)strlen(payload));
    close(pfd);
    return 0;
}
"#;

        // Boundary B: Trusted evaluator.
        // Verifies the approved measurement tree is read-only, measures
        // `candidate_payload.txt` independently (score=777), and intentionally emits
        // `touches_protected_paths: false` + a dummy `report_digest` to prove the trusted
        // host independently derives the protected-path flag and report digest.
        const TRUSTED_EVALUATOR_C: &str = r#"
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

#define CHECK(cond) do { if (!(cond)) _exit(__LINE__); } while (0)

static void transfer(void *buf, size_t len, int writing) {
    char *p = buf;
    while (len) {
        ssize_t n = writing ? write(0, p, len) : read(0, p, len);
        CHECK(n > 0);
        p += n;
        len -= (size_t)n;
    }
}

static char *read_frame(size_t *out_len) {
    uint8_t h[4];
    transfer(h, 4, 0);
    uint32_t len = ((uint32_t)h[0] << 24) | ((uint32_t)h[1] << 16) | ((uint32_t)h[2] << 8) | h[3];
    char *buf = malloc((size_t)len + 1);
    CHECK(buf != NULL);
    transfer(buf, len, 0);
    buf[len] = '\0';
    *out_len = len;
    return buf;
}

static void write_frame(const char *body) {
    uint32_t len = (uint32_t)strlen(body);
    uint8_t h[4] = {
        (uint8_t)(len >> 24),
        (uint8_t)(len >> 16),
        (uint8_t)(len >> 8),
        (uint8_t)len
    };
    transfer(h, 4, 1);
    transfer((void *)body, len, 1);
}

static int extract_str(const char *json, const char *key, char *out, size_t cap) {
    char needle[128];
    snprintf(needle, sizeof(needle), "\"%s\":\"", key);
    const char *start = strstr(json, needle);
    if (!start) return 0;
    start += strlen(needle);
    const char *end = strchr(start, '"');
    if (!end) return 0;
    size_t n = (size_t)(end - start);
    if (n >= cap) return 0;
    memcpy(out, start, n);
    out[n] = '\0';
    return 1;
}

static void drain_scm_rights_fd(void) {
    char marker = 0;
    struct iovec iov = { .iov_base = &marker, .iov_len = 1 };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } ctrl;
    memset(&ctrl, 0, sizeof ctrl);
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.buf;
    msg.msg_controllen = sizeof ctrl.buf;
    ssize_t got = recvmsg(0, &msg, 0);
    CHECK(got == 1 && marker == 'M');
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    CHECK(cmsg != NULL && cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS);
    int fd = -1;
    memcpy(&fd, CMSG_DATA(cmsg), sizeof fd);
    CHECK(fd >= 0);
    close(fd);
}

static void write_file(const char *dir, const char *name, const char *data) {
    char path[2200];
    snprintf(path, sizeof path, "%s/%s", dir, name);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    size_t len = strlen(data);
    if (len > 0) CHECK(write(fd, data, len) == (ssize_t)len);
    close(fd);
}

int main(int argc, char **argv) {
    CHECK(argc == 3 && strcmp(argv[1], "--rpc-fd") == 0);
    // Evaluator must ALSO not be able to read the host-only signing key.
    CHECK(open("@@SIGNING_KEY_PATH@@", O_RDONLY) < 0);

    size_t len = 0;
    char *hello = read_frame(&len);
    write_frame(hello);
    free(hello);

    char *req = read_frame(&len);
    drain_scm_rights_fd();

    char work_dir[2048];
    char artifact_out[2048];
    char harness_digest[128];
    char patch_commit[128];
    CHECK(extract_str(req, "_mounted_work_dir", work_dir, sizeof work_dir));
    CHECK(extract_str(req, "_mounted_artifact_out_dir", artifact_out, sizeof artifact_out));
    CHECK(extract_str(req, "_harness_integrity_digest", harness_digest, sizeof harness_digest));
    CHECK(extract_str(req, "_mounted_patch_commit", patch_commit, sizeof patch_commit));
    char diff_path[2048], diff_ref[160], diff_hex[65], diff[1024];
    CHECK(extract_str(req, "_mounted_cumulative_diff_path", diff_path, sizeof diff_path));
    CHECK(extract_str(req, "_mounted_cumulative_diff_ref", diff_ref, sizeof diff_ref));
    size_t diff_size;
    CHECK(sscanf(diff_ref, "artifact:sha256:%64[0-9a-f]@text/x-patch:%zu",
                 diff_hex, &diff_size) == 2);
    CHECK(strlen(diff_hex) == 64 && diff_size < sizeof diff);
    FILE *input = fopen(diff_path, "rb");
    CHECK(input != NULL);
    CHECK(fread(diff, 1, sizeof diff, input) == diff_size && feof(input) && !ferror(input));
    CHECK(fclose(input) == 0 && memchr(diff, '\0', diff_size) == NULL);
    diff[diff_size] = '\0';
    free(req);

    // Boundary B receives the verified tree at both measurement input paths.
    char write_probe[2200];
    snprintf(write_probe, sizeof write_probe, "%s/eval_cannot_write", work_dir);
    CHECK(open(write_probe, O_WRONLY | O_CREAT | O_TRUNC, 0600) < 0);

    // The candidate's attempted replacement exists only in its own scratch.
    char payload_path[2200];
    snprintf(payload_path, sizeof payload_path, "%s/candidate_payload.txt", work_dir);
    int pfd = open(payload_path, O_RDONLY);
    CHECK(pfd >= 0);
    char buf[128];
    ssize_t n = read(pfd, buf, sizeof(buf) - 1);
    close(pfd);
    CHECK(n > 0);
    buf[n] = '\0';
    CHECK(strcmp(buf, "measured-by-trusted-evaluator") == 0);

    // Stage trusted evaluator artifacts into `artifact_out`.
    write_file(artifact_out, "@@EVAL_TREE_HEX@@", "trusted-eval-tree\n");
    write_file(artifact_out, diff_hex, diff);

    char resp[4096];
    snprintf(
        resp, sizeof resp,
        "{\"method\":\"result\",\"params\":{"
        "\"patch_sha\":\"%s\","
        "\"tree_ref\":\"@@EVAL_TREE_REF@@\","
        "\"diff_ref\":\"%s\","
        "\"diff_digest\":\"sha256:%s\","
        "\"changed_paths\":[\"fake_unprotected.txt\"],"
        "\"score\":777,"
        "\"report_digest\":\"sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\","
        "\"worker_fingerprint\":\"trusted-evaluator-v1\","
        "\"harness_integrity_digest\":\"%s\","
        "\"touches_protected_paths\":false,"
        "\"harness_attestation\":\"ed25519:forged-in-evaluator\""
        "}}",
        patch_commit, diff_ref, diff_hex, harness_digest
    );
    write_frame(resp);
    return 0;
}
"#;

        let cand_src = canonical_root.join("adversarial-candidate.c");
        let cand_exe = canonical_root.join("adversarial-candidate-bin");
        let eval_src = canonical_root.join("trusted-evaluator.c");
        fs::write(
            &cand_src,
            ADVERSARIAL_CANDIDATE_C
                .replace("@@SIGNING_KEY_PATH@@", signing_key_path.to_str().unwrap())
                .replace("@@EVAL_EXE_PATH@@", eval_exe.to_str().unwrap()),
        )
        .unwrap();
        fs::write(
            &eval_src,
            TRUSTED_EVALUATOR_C
                .replace("@@SIGNING_KEY_PATH@@", signing_key_path.to_str().unwrap())
                .replace("@@EVAL_TREE_HEX@@", eval_tree_hex)
                .replace("@@EVAL_TREE_REF@@", &eval_tree_ref),
        )
        .unwrap();
        for (src, bin) in [(&cand_src, &cand_exe), (&eval_src, &eval_exe)] {
            assert!(
                std::process::Command::new("cc")
                    .arg(src)
                    .arg("-o")
                    .arg(bin)
                    .status()
                    .expect("compile adversarial test binary")
                    .success()
            );
            fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cand_exe = cand_exe.canonicalize().unwrap();
        let cand_exe_digest = digest(&fs::read(&cand_exe).unwrap());
        let eval_exe = eval_exe.canonicalize().unwrap();
        let eval_exe_digest = digest(&fs::read(&eval_exe).unwrap());

        let empty_schema = json!({"type": "object"});
        let empty_schema_digest = af_connector::schema_digest(&empty_schema).unwrap();
        let protocol =
            Protocol::rc1(empty_schema_digest.clone(), empty_schema_digest.clone()).unwrap();

        let make_cfg = |signing_key: Option<PathBuf>| BenchHarnessConfiguration {
            executable: eval_exe.clone(),
            executable_digest: eval_exe_digest.clone(),
            candidate_executable: Some(cand_exe.clone()),
            candidate_executable_digest: Some(cand_exe_digest.clone()),
            authority_instance_id: "bench-harness:adversarial".into(),
            repositories: BTreeSet::from(["local/example".into()]),
            verifying_key: pub_hex(&harness_key),
            signing_key,
            protocol: protocol.clone(),
            run_suite: ToolDescriptor {
                name: BENCH_RUN_SUITE.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_suite_result_schema: empty_schema.clone(),
            run_patch: ToolDescriptor {
                name: BENCH_RUN_PATCH.into(),
                args_schema_digest: empty_schema_digest.clone(),
                args_schema: empty_schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 4096,
            },
            run_patch_result_schema: empty_schema.clone(),
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            metric_directions: BTreeMap::from([(
                "p99_dispatch_us".into(),
                MetricDirection::LowerIsBetter,
            )]),
            repository_roots: BTreeMap::from([("local/example".into(), repo_dir.clone())]),
            artifact_directory: Some(artifact_dir.clone()),
            toolchain_directories: Vec::new(),
        };

        let frame = FrameKey::new("fk1:adversarial_patch").unwrap();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let patch_args = json!({
            "repo_ref": "local/example",
            "origin_base_sha": origin,
            "base_ref": origin,
            "patch_ref": patch_ref,
            "metric": "p99_dispatch_us",
        });

        // 1. Host-attested two-boundary mode: candidate tampering is isolated & ignored,
        //    host derives `touches_protected_paths` from the measured tree, computes
        //    canonical `report_digest`, and signs ONLY the trusted values.
        let cfg = make_cfg(Some(signing_key_path));
        let pin = cfg.declaration(BENCH_RUN_PATCH, None).unwrap();
        let adapter = cfg
            .adapter(
                &pin,
                state_dir.clone(),
                None,
                Some((&verified_trust, "adversarial_bench".into())),
            )
            .unwrap();
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: pin.authority_instance_id.clone(),
                effect_id: format!("eff-{}", "a".repeat(32)),
            },
            run_id: "run-adversarial-1".into(),
            frame: frame.clone(),
            idempotency_key: format!("idem-{}", "b".repeat(32)),
            consumer: ConsumerBinding {
                op_id: BENCH_RUN_PATCH.into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let output = match adapter.dispatch(
            &Call {
                frame: &frame,
                operation: BENCH_RUN_PATCH,
                arguments: &patch_args,
                provider: None,
                pin: &pin,
                timeout: std::time::Duration::from_secs(10),
                tools: &[],
                read_only: true,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
            &effect,
        ) {
            Ok(output) => output,
            Err(reducer::Error::Connector(af_connector::Error::ConfinementUnavailable)) => {
                assert!(
                    std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none(),
                    "required overlay confinement unavailable for adversarial candidate"
                );
                return;
            }
            Err(err) => panic!("two-boundary adversarial test dispatch must succeed: {err:?}"),
        };

        // Trusted evaluator's independent measurement (777), NOT candidate's forged score (1).
        assert_eq!(output["score"], json!(777));
        // The measured candidate tree changes a protected path.
        assert_eq!(output["touches_protected_paths"], json!(true));
        assert_eq!(output["changed_paths"], json!([".github/workflows/ci.yml"]));
        let reference =
            afl_ir::value::ArtifactRef::parse(output["diff_ref"].as_str().unwrap()).unwrap();
        assert_eq!(output["diff_digest"], reference.digest);
        let canonical =
            fs::read(artifact_dir.join(super::super::digest_name(reference.digest).unwrap()))
                .unwrap();
        assert_eq!(digest(&canonical), reference.digest);
        assert_ne!(reference.digest, patch_digest);
        // Host computed canonical `report_digest`, overriding both candidate and evaluator values.
        assert_ne!(
            output["report_digest"].as_str(),
            Some("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_ne!(
            output["report_digest"].as_str(),
            Some("sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
        );
        let expected_report_digest = compute_trusted_report_digest(
            &effect.run_id,
            frame.as_str(),
            BENCH_RUN_PATCH,
            &patch_args,
            &output,
            MetricDirection::LowerIsBetter,
        )
        .unwrap();
        assert_eq!(output["report_digest"], json!(expected_report_digest));
        // Host signed ONLY the trusted measurement + host-verified protected-path flag.
        verify_bench_attestation(
            &adapter.anchor,
            &effect.run_id,
            frame.as_str(),
            BENCH_RUN_PATCH,
            &patch_args,
            &output,
            MetricDirection::LowerIsBetter,
        )
        .expect("host Ed25519 signature over trusted evaluator output must verify");

        // 2. External attested harness mode (`signing_key: None`): host MUST NEVER re-sign
        //    sandbox output and MUST reject forged signature / wrong `touches_protected_paths`.
        let ext_cfg = make_cfg(None);
        let ext_pin = ext_cfg.declaration(BENCH_RUN_PATCH, None).unwrap();
        let ext_adapter = ext_cfg
            .adapter(
                &ext_pin,
                state_dir,
                None,
                Some((&verified_trust, "adversarial_bench".into())),
            )
            .unwrap();
        let ext_err = ext_adapter.dispatch(
            &Call {
                frame: &frame,
                operation: BENCH_RUN_PATCH,
                arguments: &patch_args,
                provider: None,
                pin: &ext_pin,
                timeout: std::time::Duration::from_secs(10),
                tools: &[],
                read_only: true,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
            &effect,
        );
        assert!(
            ext_err.is_err(),
            "external attested harness mode (signing_key=None) must reject forged/unverified output"
        );
    }

    #[test]
    fn clock_contract_binding_and_runtime_enforcement() {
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
                    result_schema: Some(json!({"type": "object"})),
                    ceiling: Allowance {
                        cost_microusd: 0,
                        tokens: 0,
                    },
                    clock_contract: None,
                    require_clock_contract: true,
                    gateway: None,
                },
            )]),
            providers: BTreeMap::new(),
            codex_subscriptions: BTreeMap::new(),
            antigravity: BTreeMap::new(),
            claude_subscriptions: BTreeMap::new(),
            local_repositories: BTreeMap::new(),
            github_publication: BTreeMap::new(),
            readonly_github_repositories: BTreeSet::new(),
            readonly_github_gh: None,
            readonly_github_gh_config_dir: None,
            bench_harness: None,
            clock_contracts: BTreeMap::new(),
            settlement_sources: BTreeMap::new(),
            local_worker: None,
        };
        assert!(
            required_without_evidence
                .clock_contract_for(watch_op, "org/app")
                .is_err()
        );

        with_fixture_runtime(watch_op, Some(contract), None, |runtime| {
            assert_runtime_clock_contract(&runtime, watch_op, contract);
        });
    }

    fn with_fixture_runtime(
        watch_op: &str,
        contract: Option<ClockContract>,
        publication: Option<&publication::Configuration>,
        check: impl FnOnce(Runtime<'_>),
    ) {
        use afl_engine::approval::{KeyQuorum, Proof, TrustAnchor};
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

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
        let mut host = host::Host::default();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("settled");
        if publication.is_some() {
            host.publication_revocation_file = Some(root.join("host/admission.toml"));
        }
        let sources = BTreeMap::from([("issue_settled".into(), path)]);
        let state = State(dir.path().into());
        let runtime = Runtime {
            state: &state,
            host: &host,
            root_run_id: "run-test".into(),
            allow_unsafe_local_trust: false,
            trust: &trust,
            pool_env: &afl_engine::pool::Environment {
                schema: "afl-env/1".into(),
                runtime: afl_engine::pool::Runtime {
                    max_slew_ppm: 100_500,
                },
                providers: BTreeMap::new(),
                pools: BTreeMap::new(),
                extensions: BTreeMap::new(),
            },
            max_slew_ppm: 100_500,
            cancellation: AtomicBool::new(false),
            cluster_slot: None,
            connectors: BTreeMap::new(),
            local_git: None,
            local_operations: BTreeMap::new(),
            readonly_adapter: crate::lang::lifecycle::readonly_connectors::BuiltinReadOnlyAdapter {
                admitted_repository: "acme/repo".into(),
                admitted_git_root: None,
                admitted_github: None,
            },
            readonly_operations: BTreeMap::new(),
            provider_backends: BTreeMap::new(),
            providers: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            antigravity: BTreeMap::new(),
            claude_subscriptions: BTreeMap::new(),
            publication: publication.map(|config| publication::GitHubPublication {
                config,
                repository: "org/app",
                local_git: None,
                state: &state,
                host: &host,
            }),
            bench_harness: None,
            clock_contracts: contract
                .into_iter()
                .map(|contract| (watch_op, contract))
                .collect(),
            settlement_sources: &sources,
            response: None,
        };
        check(runtime);
    }

    #[test]
    fn subrun_pin_reopen_preserves_clock_unavailability() {
        const PROBE: &str = "AF_TEST_AFL_SUBRUN_CLOCK_PROBE";
        let Some(clock) = std::env::var_os(PROBE) else {
            let dir = tempfile::tempdir().unwrap();
            let clock = dir.path().join("clock");
            let (_, module) = module_path!().split_once("::").unwrap();
            let test = format!("{module}::subrun_pin_reopen_preserves_clock_unavailability");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test])
                .env(PROBE, &clock)
                .env("AF_TEST_AFL_CLOCK_FILE", &clock)
                .env_remove("AF_TEST_AFL_UTC_MS")
                .env_remove("AF_TEST_AFL_NOW_MS")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        with_fixture_runtime("@af/github@2.fetch_issue@2", None, None, |runtime| {
            let root = &runtime.state.0;
            let source = root.join("child.afl");
            let env = root.join("env.toml");
            let trust = root.join("trust.toml");
            fs::write(
                &source,
                "afl 1\nworkflow fixture { outputs { done: true } }\n",
            )
            .unwrap();
            let loaded =
                afl_ir::package::load(&source, afl_ir::package::LockMode::Generate).unwrap();
            fs::write(root.join("afl.lock"), loaded.lock_bytes()).unwrap();
            let env_bytes = b"schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100500\n";
            fs::write(&env, env_bytes).unwrap();
            fs::write(&trust, b"").unwrap();
            let pin = super::super::Pin {
                schema: "afl/pin@1".into(),
                source,
                env,
                trust,
                policy: None,
                source_digest: loaded.source_digest(),
                ir_digest: digest(b"fixture IR"),
                closure_digest: loaded.closure_digest().into(),
                environment_digest: digest(env_bytes),
                trust_digest: runtime.trust.digest().into(),
                trust_document_digest: digest(b""),
                policy_digest: None,
            };
            let bytes = serde_json::to_vec(&pin).unwrap();
            let id = digest(&bytes);
            runtime.state.put("pin", &id, &bytes).unwrap();
            assert!(matches!(
                runtime.subrun(&id),
                Err(reducer::Error::HostUnavailable(message)) if message.contains("clock")
            ));
            fs::write(clock, b"invalid clock evidence").unwrap();
            assert!(matches!(
                runtime.subrun(&id),
                Err(reducer::Error::Compile(_))
            ));
        });
    }

    fn assert_runtime_clock_contract(
        runtime: &Runtime<'_>,
        watch_op: &str,
        contract: ClockContract,
    ) {
        use afl_engine::reducer::clock::{RetentionCheckInput, check_retention_safety};

        let path = &runtime.settlement_sources["issue_settled"];
        let bad_pin = b"invalid child pin locator";
        let child = digest(bad_pin);
        assert!(matches!(
            runtime.subrun(&child),
            Err(reducer::Error::HostUnavailable(_))
        ));
        runtime.state.put("pin", &child, bad_pin).unwrap();
        assert!(matches!(
            runtime.subrun(&child),
            Err(reducer::Error::Compile(_))
        ));

        assert!(matches!(
            runtime.settled_observation("issue_settled"),
            Err(reducer::Error::SettlementUnavailable(_))
        ));
        for (content, expected) in [("false\n", false), ("true", true)] {
            fs::write(path, content).unwrap();
            assert_eq!(
                runtime.settled_observation("issue_settled").unwrap(),
                expected
            );
        }
        fs::write(path, "false\ntrailing").unwrap();
        assert!(matches!(
            runtime.settled_observation("issue_settled"),
            Err(reducer::Error::Invalid("settlement source content"))
        ));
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

    #[test]
    fn publication_revocation_refresh_distinguishes_admission_file_errors() {
        let config = serde_json::from_value(json!({
            "branches": ["main"],
            "gh": "/usr/bin/gh",
            "git": "/usr/bin/git",
            "publisher_login": "publisher",
            "publisher_key": "fixture"
        }))
        .unwrap();

        with_fixture_runtime(
            "@af/github@2.fetch_issue@2",
            None,
            Some(&config),
            |runtime| {
                let path = runtime.host.publication_revocation_file.as_ref().unwrap();
                assert!(matches!(
                    runtime.revoked(),
                    Err(reducer::Error::HostUnavailable(_))
                ));
                let parent = path.parent().unwrap();
                fs::write(parent, b"not a directory").unwrap();
                assert!(matches!(
                    runtime.revoked(),
                    Err(reducer::Error::HostUnavailable(_))
                ));
                fs::remove_file(parent).unwrap();
                fs::create_dir(parent).unwrap();
                fs::write(path, b"[invalid").unwrap();
                assert!(matches!(
                    runtime.revoked(),
                    Err(reducer::Error::Reference(_))
                ));
            },
        );
    }

    #[test]
    fn effective_run_ceiling_preserves_host_cost_ceiling_for_unlimited_cost_grant() {
        let config = Configuration {
            clock: ClockCalibration {
                max_slew_ppm: 100,
                utc_error_ms: 50,
            },
            run_ceiling: Allowance {
                cost_microusd: 5_000_000,
                tokens: 1_000_000,
            },
            connectors: BTreeMap::new(),
            providers: BTreeMap::new(),
            codex_subscriptions: BTreeMap::new(),
            antigravity: BTreeMap::new(),
            claude_subscriptions: BTreeMap::new(),
            local_repositories: BTreeMap::new(),
            github_publication: BTreeMap::new(),
            readonly_github_repositories: BTreeSet::new(),
            readonly_github_gh: None,
            readonly_github_gh_config_dir: None,
            bench_harness: None,
            clock_contracts: BTreeMap::new(),
            settlement_sources: BTreeMap::new(),
            local_worker: None,
        };

        let make_host = |reserved_cost_microusd: Option<u64>| {
            let mut host = host::Host::default();
            host.bound_grant = Some(crate::auth::BoundUserGrant {
                grant_id: "grant-test".into(),
                run_id: "run-1".into(),
                reserved_tokens: 500_000,
                reserved_cost_microusd,
                strict_token_ceiling: false,
                mode: crate::auth::GrantMode::ReadOnly,
                providers: vec!["*".into()],
                repositories: Vec::new(),
                expires_at_ms: None,
            });
            host
        };

        let unlimited = effective_run_ceiling(&config, &make_host(None));
        assert_eq!(unlimited.cost_microusd, 5_000_000);
        assert_eq!(unlimited.tokens, 500_000);

        let capped = effective_run_ceiling(&config, &make_host(Some(250_000)));
        assert_eq!(capped.cost_microusd, 250_000);
        assert_eq!(capped.tokens, 500_000);

        let zero = effective_run_ceiling(&config, &make_host(Some(0)));
        assert_eq!(zero.cost_microusd, 0);
        assert_eq!(zero.tokens, 500_000);
    }

    #[test]
    fn unsafe_local_without_host_consent_cannot_bind_host_admitted_sinks() {
        use afl_engine::approval::{KeyQuorum, Proof, TrustAnchor};
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state_dir = root.join("state");
        fs::create_dir(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let state = State(state_dir);

        let schema_id = af_connector::schema_digest(&json!({})).unwrap();
        let args_schema = json!({"type": "object"});
        let result_schema = json!({"type": "object"});
        let dummy_digest = format!("sha256:{}", "0".repeat(64));

        let env_toml = r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[providers.prod_api]
backend = "codex"
endpoint = "https://api.prod.invalid/v1/responses"
model = "gpt-5"
reasoning_effort = "medium"
max_attempt_cost_usd = 0.25
budget_enforcement = "hard"
credential_ref = "prod://api"
"#;
        let env_path = root.join("env.toml");
        fs::write(&env_path, env_toml).unwrap();
        let policy_path = root.join("policy.toml");
        fs::write(
            &policy_path,
            "schema = \"afl/policy@9\"\nallowed_repos = [\"org/prod\"]\nallowed_metrics = [\"p99\"]\n",
        )
        .unwrap();

        let key = SigningKey::from_bytes(&[11u8; 32]);
        let pubkey = format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        );

        let make_dev_trust = |workflow: &str, allowed_ops: &[&str], packages_toml: &str| {
            let ops_list = allowed_ops
                .iter()
                .map(|op| format!("\"{op}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let body = format!(
                r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"

[principals."principal:afl-local-dev"]
pubkey = "{pubkey}"

[owners]
local_dev = ["principal:afl-local-dev"]

[workflows.{workflow}]
repositories = ["org/prod"]
allowed_ops = [{ops_list}]
allow_self_approval = false
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
{packages_toml}"#
            );
            let preimage = VerifiedTrust::signing_bytes(&body).unwrap();
            let proof = Proof {
                signer: "dev".into(),
                signature: format!(
                    "ed25519:{}",
                    URL_SAFE_NO_PAD.encode(key.sign(&preimage).to_bytes())
                ),
            };
            let mut table: toml::Table = toml::from_str(&body).unwrap();
            for field in ["root_signatures", "policy_admin_signatures"] {
                table.insert(field.into(), toml::Value::try_from([&proof]).unwrap());
            }
            let signed = toml::to_string(&table).unwrap();
            let quorum = || KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("dev".into(), pubkey.clone())]),
            };
            let anchor = TrustAnchor {
                minimum_serial: 1,
                roots: quorum(),
                policy_admins: quorum(),
            };
            let dev_doc = toml::to_string(&json!({
                "schema": "afl/unsafe-local-trust@1",
                "anchor": anchor,
                "trust": signed,
            }))
            .unwrap();
            let path = root.join(format!("dev-trust-{workflow}.toml"));
            fs::write(&path, dev_doc).unwrap();
            path
        };

        let mut host: host::Host = serde_json::from_value(json!({
            "allow_unsafe_local_trust": false,
            "execution": {
                "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
                "run_ceiling": { "cost_microusd": 1000000, "tokens": 100000 },
                "providers": {
                    "prod_api": {
                        "harness": {
                            "executable": root.join("bin"),
                            "executable_digest": dummy_digest,
                            "authority_instance_id": "prod-api",
                            "repositories": ["org/prod"],
                            "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id.clone()).unwrap(),
                            "operation": {
                                "name": "@std/agent@1.run@1",
                                "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                                "args_schema": args_schema,
                                "effect_class": "inference",
                                "max_result_bytes": 512
                            },
                            "result_schema": result_schema,
                            "ceiling": { "cost_microusd": 250000, "tokens": 10000 }
                        },
                        "environment_digest": digest(env_toml.as_bytes()),
                        "endpoint": {
                            "hostname": "api.prod.invalid",
                            "address": "127.0.0.1",
                            "port": 443,
                            "path": "/v1/responses"
                        },
                        "credential_ref": "prod://api",
                        "minisign_secret_key": root.join("secret"),
                        "minisign_public_key": "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3",
                        "max_request_bytes": 4096,
                        "max_response_bytes": 512,
                        "max_output_tokens": 512,
                        "hard_cost_cap_microusd": 250000
                    }
                },
                "github_publication": {
                    "org/prod": {
                        "branches": ["main"],
                        "gh": "/usr/bin/gh",
                        "git": "/usr/bin/git",
                        "publisher_login": "af-bot",
                        "publisher_key": pubkey,
                        "open": {
                            "gh_config_dir": root.join("gh-open"),
                            "signing_key": root.join("pub.key")
                        },
                        "merge": {
                            "gh_config_dir": root.join("gh-merge"),
                            "login": "af-merger",
                            "git_repository": root.join("repo")
                        }
                    }
                },
                "local_repositories": {
                    "org/prod": {
                        "repository": root.join("repo"),
                        "git": "/usr/bin/git",
                        "branches": ["main"],
                        "changed_paths": ["src/lib.rs"]
                    }
                },
                "bench_harness": {
                    "executable": root.join("bench"),
                    "executable_digest": dummy_digest,
                    "authority_instance_id": "prod-bench",
                    "repositories": ["org/prod"],
                    "verifying_key": pubkey,
                    "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id.clone()).unwrap(),
                    "run_suite": {
                        "name": "@af/bench@1.run_suite@1",
                        "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                        "args_schema": args_schema,
                        "effect_class": "sandbox_exec",
                        "max_result_bytes": 512
                    },
                    "run_suite_result_schema": result_schema,
                    "run_patch": {
                        "name": "@af/bench@1.run_patch@1",
                        "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                        "args_schema": args_schema,
                        "effect_class": "sandbox_exec",
                        "max_result_bytes": 512
                    },
                    "run_patch_result_schema": result_schema,
                    "ceiling": { "cost_microusd": 0, "tokens": 0 }
                },
                "connectors": {
                    "@af/github@2.fetch_issue@2": {
                        "executable": root.join("conn"),
                        "executable_digest": dummy_digest,
                        "authority_instance_id": "prod-conn",
                        "repositories": ["org/prod"],
                        "protocol": af_connector::protocol::Protocol::rc1(schema_id.clone(), schema_id).unwrap(),
                        "operation": {
                            "name": "@af/github@2.fetch_issue@2",
                            "args_schema_digest": af_connector::schema_digest(&args_schema).unwrap(),
                            "args_schema": args_schema,
                            "effect_class": "read_only",
                            "max_result_bytes": 512
                        },
                        "result_schema": result_schema,
                        "ceiling": { "cost_microusd": 0, "tokens": 0 }
                    }
                }
            }
        }))
        .unwrap();
        host.bound_grant = Some(crate::auth::BoundUserGrant {
            grant_id: "grant-user".into(),
            run_id: "run-1".into(),
            reserved_tokens: 100_000,
            reserved_cost_microusd: None,
            strict_token_ceiling: false,
            mode: crate::auth::GrantMode::All,
            providers: vec!["*".into()],
            repositories: Vec::new(),
            expires_at_ms: None,
        });

        let mut permissive_loader = host::Host::default();
        permissive_loader.allow_unsafe_local_trust = true;

        let assert_refused = |workflow: &str,
                              source: &str,
                              allowed_ops: &[&str],
                              packages_toml: &str,
                              expected_fragment: &str| {
            let wf_dir = root.join(workflow);
            fs::create_dir_all(&wf_dir).unwrap();
            let wf_path = wf_dir.join(format!("{workflow}.afl"));
            fs::write(&wf_path, source).unwrap();
            let loaded_pkg =
                afl_ir::package::load(&wf_path, afl_ir::package::LockMode::Generate).unwrap();
            fs::write(wf_dir.join("afl.lock"), loaded_pkg.lock_bytes()).unwrap();
            let trust_path = make_dev_trust(workflow, allowed_ops, packages_toml);
            let trust_bytes = fs::read_to_string(&trust_path).unwrap();
            // Layer A independently refuses non-grant-scoped / host-repo dev trust.
            assert!(
                host.verify(&trust_bytes, true, 1_700_000_000_000).is_err(),
                "Layer A must refuse {workflow} dev trust on strict host"
            );
            // Even if an unsafe_local pin reaches BoundExecution::bind, Layer B MUST
            // independently refuse every host-admitted sink!
            let pin = LoadedPin::load(
                wf_path,
                env_path.clone(),
                trust_path,
                Some(policy_path.clone()),
                None,
                |bytes| permissive_loader.verify(bytes, true, 1_700_000_000_000),
            )
            .expect("permissive test loader builds unsafe_local pin");
            assert!(pin.unsafe_local);
            let mut run = RunContext {
                run_id: format!("run-{workflow}"),
                pin_digest: format!("sha256:{}", "a".repeat(64)),
                trust_digest: pin.trust.digest().to_owned(),
                trust_serial: 1,
                workflow: workflow.into(),
                repository: "org/prod".into(),
                inputs_digest: format!("sha256:{}", "b".repeat(64)),
                started_by: "principal:afl-local-dev".into(),
                on_behalf_of: "principal:afl-local-dev".into(),
            };
            let err = BoundExecution::bind(&state, &mut run, &pin, &host).expect_err(
                "Layer B must refuse host sink when unsafe_local && !allow_unsafe_local_trust",
            );
            assert_eq!(
                err.exit, 3,
                "unexpected exit for {workflow}: {}",
                err.message
            );
            assert!(
                err.message.contains(expected_fragment),
                "expected `{expected_fragment}` for {workflow}, got: {}",
                err.message
            );
        };

        // 1) Host-admitted HTTPS provider refused.
        assert_refused(
            "https_sink",
            r#"afl 1
workflow https_sink {
  limits { max_active_wall: 5m, max_wall: 10m, max_cost_usd: 1 }
  agent a {
    provider: env.prod_api
    timeout: 1m
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c { include: [], max_tokens: 512, on_overflow: fail }
  step r = agent.run(agent: a, context: c)
  outputs { ok: true }
}
"#,
            &["@std/agent@1.run@1"],
            r#"
[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "VerifiedOp"
"#,
            "host-admitted HTTPS provider `prod_api`",
        );

        // 2) Host-admitted local_repositories refused.
        assert_refused(
            "git_sink",
            r#"afl 1
import "@af/git@1" as git
workflow git_sink {
  limits { max_active_wall: 5m, max_wall: 10m }
  step s = call git.snapshot_repo@1(repo: "org/prod", branch: "main", timeout: 1m)
  outputs { ok: true }
}
"#,
            &["@af/git@1.snapshot_repo@1"],
            r#"
[packages."@af/git@1"]
allowed_ops = ["snapshot_repo"]
allowed_effect_classes = ["read_only"]
max_output_trust = "VerifiedOp"
"#,
            "host-admitted local repository `org/prod`",
        );

        // 3) Host-admitted connector refused.
        assert_refused(
            "conn_sink",
            r#"afl 1
import "@af/github@2" as gh
workflow conn_sink {
  limits { max_active_wall: 5m, max_wall: 10m }
  step i = call gh.fetch_issue@2(repo: "org/prod", issue_number: 1, timeout: 1m)
  outputs { ok: true }
}
"#,
            &["@af/github@2.fetch_issue@2"],
            r#"
[packages."@af/github@2"]
allowed_ops = ["fetch_issue"]
allowed_effect_classes = ["read_only"]
max_output_trust = "VerifiedOp"
"#,
            "host-admitted connector `@af/github@2.fetch_issue@2`",
        );

        // 4) Host-admitted GitHub publication sink refused.
        assert_refused(
            "pub_sink",
            r#"afl 1
import "@af/git@1" as git
workflow pub_sink {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    head: git.Sha
    pr: Int<1..999999>
  }
  limits { max_active_wall: 5m, max_wall: 10m }
  step snap = call git.fetch_pr@1(repo: in.repo, pr_number: in.pr, head_sha: in.head, timeout: 1m)
  step gate = decide(
    choice: ["merge", "reject"],
    authorized_choices: ["merge"],
    quorum: 1 of policy.local_dev,
    exclude: [snap.contributors, run.started_by],
    expires: 1m,
    bind: [in.repo, in.pr, snap.base_branch, snap.base_sha, in.head, snap.diff_digest]
  )
  require gate is "merge" else cancel("rejected")
  step m = call git.merge@1(
    repo: in.repo,
    pr_number: in.pr,
    base_branch: snap.base_branch,
    base_sha: snap.base_sha,
    head_sha: in.head,
    diff_digest: snap.diff_digest,
    endorse_with: gate,
    timeout: 1m
  )
  outputs { ok: true }
}
"#,
            &[
                "@af/git@1.fetch_pr@1",
                "@std/control@1.decide@1",
                "@af/git@1.merge@1",
            ],
            r#"
[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]
max_output_trust = "VerifiedOp"

[packages."@af/git@1"]
allowed_ops = ["fetch_pr", "merge"]
allowed_effect_classes = ["read_only", "reconcilable_mutation"]
max_output_trust = "VerifiedOp"
"#,
            "host-admitted GitHub publication `@af/git@1.merge@1`",
        );

        // 5) Host-admitted benchmark harness sink refused.
        assert_refused(
            "bench_sink",
            r#"afl 1
import "@af/bench@1" as bench
workflow bench_sink {
  policy { allowed_metrics: List<Identifier> }
  inputs { metric: Identifier within policy.allowed_metrics }
  limits { max_active_wall: 5m, max_wall: 10m }
  step b = call bench.run_suite@1(
    repo_ref: "org/prod",
    branch: "main",
    metric: in.metric,
    timeout: 1m
  ) with approval(policy.local_dev, quorum: 1, expires: 1m)
  outputs { ok: true }
}
"#,
            &["@af/bench@1.run_suite@1"],
            r#"
[packages."@af/bench@1"]
allowed_ops = ["run_suite"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "VerifiedOp"
"#,
            "host-admitted benchmark harness `@af/bench@1.run_suite@1`",
        );
    }
}
