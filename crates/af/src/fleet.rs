//! Fleet clients for infrastructure management and Project discovery.

pub(crate) mod cache;
mod context;
mod host_offer;
mod inventory;
mod lifecycle;
pub(crate) mod origin;
mod transport;

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use af_contracts::fleet::{
    Action, Allocation, BriefingV3, ClusterState, FLEET_BRIEFING_V3, Freshness, Inventory,
    NextAction, Observation, Readiness, Reading, View,
};
use clap::{Args, Subcommand};
use serde::{Serialize, de::DeserializeOwned};

use cache::Cache;
use context::{Binding, Config, Descriptor};
use transport::{ALLOCATIONS, POOLS, ReadFailure, Target};

const COMMAND_WALL: Duration = Duration::from_secs(20);
const CONNECT_WALL: Duration = Duration::from_secs(30);

fn deadline_override(default: Duration, env_name: &str) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(env_name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| (200..=120_000).contains(ms))
    {
        return Duration::from_millis(ms);
    }
    let _ = env_name;
    default
}

pub(crate) fn command_wall() -> Duration {
    deadline_override(COMMAND_WALL, "AF_TEST_FLEET_COMMAND_DEADLINE_MS")
}

pub(crate) fn connect_wall() -> Duration {
    deadline_override(CONNECT_WALL, "AF_TEST_FLEET_CONNECT_DEADLINE_MS")
}

type PoolsRead = Result<Inventory, ReadFailure>;
type AllocationsRead = Result<Vec<Allocation>, ReadFailure>;

struct ManagementReader<'a> {
    target: &'a Target,
    key: PathBuf,
    deadline: Instant,
}

impl ManagementReader<'_> {
    fn pools(&self) -> PoolsRead {
        self.target
            .read(&self.key, POOLS, self.deadline)
            .and_then(inventory::Pools::normalize)
    }

    fn allocations(&self) -> AllocationsRead {
        self.target
            .read(&self.key, ALLOCATIONS, self.deadline)
            .and_then(inventory::allocations)
    }

    fn both(&self) -> Result<(PoolsRead, AllocationsRead), &'static str> {
        std::thread::scope(|threads| {
            let pools = threads.spawn(|| self.pools());
            let allocations = self.allocations();
            let pools = pools
                .join()
                .map_err(|_| "Management pools reader terminated")?;
            Ok((pools, allocations))
        })
    }
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct InfraArgs {
    #[command(subcommand)]
    command: Option<InfraCommand>,
    #[command(flatten)]
    read: ReadArgs,
}

#[derive(Debug, Subcommand)]
enum InfraCommand {
    /// Authenticate through the pinned management transport and save a local context
    Connect {
        /// Local context name
        #[arg(long)]
        context: String,
        /// Owner-provided JSON connection descriptor
        #[arg(long, value_name = "FILE")]
        from: PathBuf,
        /// Local SSH identity reference under the fleet credentials directory
        #[arg(long)]
        credential_ref: String,
    },
    /// Read host headroom and lifecycle status
    Status(LifecycleReadArgs),
    /// Read provider allocations and lifecycle ownership receipts
    Allocations(LifecycleReadArgs),
    /// Discover or approve the controller's exact management scope
    Setup(lifecycle::SetupArgs),
    /// Preview capacity on an owner-authorized physical host
    Host(host_offer::HostArgs),
    #[command(
        name = "host-offer-v1",
        hide = true,
        override_usage = "af infra host-offer-v1 --scope <SCOPE> --name <NAME> --probe <PROBE>\n       --image <IMAGE> --image-digest <IMAGE_DIGEST> --storage <STORAGE>\n       --disk-headroom <DISK_HEADROOM> --guest-disk-min <GUEST_DISK_MIN>\n       --auxiliary-disk <AUXILIARY_DISK> --staging-disk <STAGING_DISK>"
    )]
    HostOffer(host_offer::ServerArgs),
    /// Preview a one-VM allocation
    Plan(lifecycle::PlanArgs),
    /// Apply an exact allocation or release plan
    Apply(lifecycle::ApplyArgs),
    /// Preview shutdown of an AF-owned allocation
    Release(lifecycle::ReleaseArgs),
    /// Read lifecycle authority, readiness and operation receipts from the controller
    Inspect(lifecycle::InspectArgs),
    /// Initialize an empty management-side journal
    ControllerInit(lifecycle::InitArgs),
    #[command(name = "controller-v1", hide = true)]
    Controller(lifecycle::ServerArgs),
}

#[derive(Debug, Args)]
struct ReadArgs {
    /// Select a local context (automatically selected when only one is configured)
    #[arg(long)]
    context: Option<String>,
    /// Print the versioned briefing
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct LifecycleReadArgs {
    #[command(flatten)]
    read: ReadArgs,
    /// Override the context's SSH identity for the lifecycle journal read
    #[arg(long)]
    credential_ref: Option<String>,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct ClusterArgs {
    #[command(subcommand)]
    command: Option<ClusterCommand>,
    /// Select the infrastructure context for Project discovery
    #[arg(long)]
    infra: Option<String>,
    /// Print the versioned briefing
    #[arg(long)]
    json: bool,
}

impl ClusterArgs {
    pub(crate) fn executes_task(&self) -> bool {
        matches!(&self.command, Some(ClusterCommand::Worker(worker)) if worker.executes_task())
    }
}

#[derive(Debug, Args)]
struct ClusterStatusArgs {
    #[command(flatten)]
    connection: crate::cluster::ConnectionArgs,
    /// Read workers through the selected Mac fleet context identity
    #[arg(long, conflicts_with = "voter")]
    credential_ref: Option<String>,
}

#[derive(Debug, Subcommand)]
enum ClusterCommand {
    /// Plan or apply attachment to an explicitly configured etcd deployment
    Init(crate::cluster::InitArgs),
    /// Read capability-specific readiness for a configured cluster
    Status(ClusterStatusArgs),
    /// Enroll a compute worker using a separate Mac supervisor session grant
    Enroll(host_offer::allocation::EnrollArgs),
    /// Apply or read bounded AF metadata transitions
    Metadata(crate::cluster::MetadataArgs),
    /// Advertise or execute work for a worker registered in cluster metadata
    Worker(crate::cluster::direct_task::WorkerArgs),
    /// Answer a pending direct Task Decision
    Decision(crate::cluster::direct_task::DecisionArgs),
    /// Publish, fetch or claim Task inputs with verified bytes for a configured namespace
    Artifacts(crate::cluster::artifacts::ArtifactArgs),
    /// Serve the namespace and operation selected by a forced SSH command
    #[command(hide = true)]
    ArtifactServe(crate::cluster::artifacts::ServeArgs),
    /// Read waiting Tasks and Decisions from independently authorized Project origins
    Inbox(ReadArgs),
    /// Serve a single owner-authorized registered Workspace over a forced SSH command
    #[command(hide = true)]
    OriginRead(origin::ReaderArgs),
}

pub(crate) fn infra(args: InfraArgs) -> Result<i32, String> {
    let command = match args.command {
        Some(InfraCommand::Controller(args)) => return lifecycle::serve(args),
        Some(InfraCommand::ControllerInit(args)) => return lifecycle::init(args),
        Some(InfraCommand::HostOffer(args)) => return host_offer::serve(args),
        command => command,
    };
    let config = Config::open()?;
    let (view, read, credential_ref) = match command {
        Some(InfraCommand::Connect {
            context,
            from,
            credential_ref,
        }) => {
            return connect(config, context, from, credential_ref);
        }
        Some(InfraCommand::Setup(args)) => return lifecycle::setup(&config, args),
        Some(InfraCommand::Plan(args)) => return lifecycle::plan(&config, args),
        Some(InfraCommand::Host(args)) => return host_offer::run(&config, args),
        Some(InfraCommand::Apply(args)) => return lifecycle::apply(&config, args),
        Some(InfraCommand::Release(args)) => return lifecycle::release(&config, args),
        Some(InfraCommand::Inspect(args)) => return lifecycle::inspect(&config, args),
        Some(
            InfraCommand::Controller(_)
            | InfraCommand::ControllerInit(_)
            | InfraCommand::HostOffer(_),
        ) => unreachable!(),
        Some(InfraCommand::Status(args)) => (View::Status, args.read, args.credential_ref),
        Some(InfraCommand::Allocations(args)) => {
            (View::Allocations, args.read, args.credential_ref)
        }
        None => (View::Infra, args.read, None),
    };
    brief(config, view, read, credential_ref.as_deref())
}

pub(crate) fn cluster(args: ClusterArgs) -> Result<i32, String> {
    let (view, read) = match args.command {
        Some(ClusterCommand::OriginRead(args)) => return origin::serve(args),
        Some(ClusterCommand::Init(args)) => {
            return Ok(crate::cluster::init(args));
        }
        Some(ClusterCommand::Status(args)) => {
            if args.credential_ref.is_some() || args.connection.uses_fleet_context()? {
                let config = Config::open()?;
                let binding = config
                    .binding(&args.connection.context)?
                    .ok_or("Connect the owner-provided Mac fleet context first")?;
                return host_offer::allocation::status(
                    &config,
                    &binding,
                    args.credential_ref.as_deref(),
                );
            }
            return Ok(crate::cluster::status(args.connection));
        }
        Some(ClusterCommand::Enroll(args)) => {
            return host_offer::allocation::enroll(&Config::open()?, args);
        }
        Some(ClusterCommand::Metadata(args)) => {
            return Ok(crate::cluster::metadata(args));
        }
        Some(ClusterCommand::Worker(args)) => return crate::cluster::direct_task::worker(args),
        Some(ClusterCommand::Decision(args)) => return crate::cluster::direct_task::decision(args),
        Some(ClusterCommand::Artifacts(args)) => return Ok(crate::cluster::artifacts::run(args)),
        Some(ClusterCommand::ArtifactServe(args)) => {
            return Ok(crate::cluster::artifacts::serve(args));
        }
        Some(ClusterCommand::Inbox(read)) => {
            if let Some(context) = read.context.as_deref()
                && crate::cluster::direct_task::configured(context)
            {
                return crate::cluster::direct_task::inbox(context, read.json);
            }
            (View::Inbox, read)
        }
        None => (
            View::Cluster,
            ReadArgs {
                context: args.infra,
                json: args.json,
            },
        ),
    };
    brief(Config::open()?, view, read, None)
}

pub(crate) fn is_connected(alias: &str) -> Result<bool, String> {
    if !is_label(alias) {
        return Ok(false);
    }
    Ok(Config::open()?.binding(alias)?.is_some())
}

pub(crate) use host_offer::allocation::Worker as MacWorker;

fn mac_controller_id(binding: &Binding) -> Result<String, String> {
    let descriptor = &binding.descriptor;
    let bytes = serde_json::to_vec(&(
        "af/mac-placement-controller@1",
        &descriptor.scope,
        &descriptor.management,
    ))
    .map_err(|error| error.to_string())?;
    Ok(af_telemetry::trace::sha256_digest(&bytes))
}

pub(crate) fn mac_controller(context: &str) -> Result<Option<String>, String> {
    Config::open()?
        .binding(context)?
        .as_ref()
        .map(mac_controller_id)
        .transpose()
}

pub(crate) fn registered_mac_worker(
    context: &str,
    label: &str,
) -> Result<(MacWorker, String), String> {
    let config = Config::open()?;
    let binding = config
        .binding(context)?
        .ok_or("Connect the owner-provided Mac fleet context first")?;
    let worker = host_offer::allocation::registered(&config, &binding, label)?;
    Ok((worker, mac_controller_id(&binding)?))
}

pub(crate) fn eligible_mac_worker(
    context: &str,
    host: &str,
    os: &str,
) -> Result<Option<(MacWorker, String)>, String> {
    validate_label(context)?;
    validate_label(host)?;
    let config = Config::open()?;
    let binding = config
        .binding(context)?
        .ok_or("Connect the owner-provided Mac fleet context first")?;
    let controller = mac_controller_id(&binding)?;
    Ok(
        host_offer::allocation::eligible(&config, &binding, host, os)?
            .map(|worker| (worker, controller)),
    )
}

pub(crate) fn verify_mac_execution(
    context: &str,
    controller: &str,
    worker: &MacWorker,
) -> Result<(), String> {
    let config = Config::open()?;
    let binding = config
        .binding(context)?
        .ok_or("Connect the owner-provided Mac fleet context first")?;
    if mac_controller_id(&binding)? != controller {
        return Err("Mac execution controller differs from the captured fleet binding".into());
    }
    host_offer::allocation::verify_execution(&config, &binding, worker)
}

pub(crate) fn mac_epoch_signing_key(context: &str, controller: &str) -> Result<PathBuf, String> {
    let config = Config::open()?;
    let binding = config
        .binding(context)?
        .ok_or("Mac fleet context is not connected")?;
    if mac_controller_id(&binding)? != controller {
        return Err("Mac execution controller differs from the captured fleet binding".into());
    }
    Ok(config.management_key("mac-epoch"))
}

fn connect(
    config: Config,
    context: String,
    from: PathBuf,
    credential_ref: String,
) -> Result<i32, String> {
    validate_label(&context)?;
    validate_label(&credential_ref)?;
    let binding = Binding::new(Descriptor::load(&from)?, credential_ref);
    let previous = config.binding(&context)?;
    if previous.as_ref().is_some_and(|current| current != &binding) {
        return Err(context::conflict(&context));
    }

    let (pools, allocations) = ManagementReader {
        target: &binding.descriptor.management,
        key: config.management_key(&binding.credential_ref),
        deadline: Instant::now() + connect_wall(),
    }
    .both()?;
    let failures: Vec<_> = [("pools", pools.err()), ("allocations", allocations.err())]
        .into_iter()
        .filter_map(|(capability, error)| {
            error.map(|error| format!("Management {capability} capability: {}", error.reason()))
        })
        .collect();
    if !failures.is_empty() {
        return Err(failures.join("\n"));
    }
    if previous.is_none() {
        config.publish(&context, &binding)?;
    }
    let mut briefing = initial(View::Connect, Some(context), config.aliases()?);
    briefing.scope = Some(binding.descriptor.scope);
    briefing.discovery = Readiness::Ready;
    briefing.cluster = binding.descriptor.cluster;
    briefing.next_action = next(
        Action::Run,
        "The pinned management reader is authenticated",
        "Read host headroom with af infra status",
    );
    print(&briefing, false, None)
}

fn initial(view: View, context: Option<String>, configured_contexts: Vec<String>) -> BriefingV3 {
    BriefingV3 {
        schema: FLEET_BRIEFING_V3.into(),
        view,
        context,
        scope: None,
        configured_contexts,
        discovery: Readiness::Unconfigured,
        cluster: ClusterState::Unknown,
        distributed_execution_ready: false,
        desired_footprint: None,
        inventory: None,
        allocations: None,
        origins: Vec::new(),
        next_action: next(
            Action::AskOwner,
            "No context is configured. Obtain an owner-provided descriptor and a local credential reference",
            "Connect with af infra connect",
        ),
    }
}

fn brief(
    config: Config,
    view: View,
    read: ReadArgs,
    credential_ref: Option<&str>,
) -> Result<i32, String> {
    let aliases = config.aliases()?;
    if let Some(alias) = &read.context {
        validate_label(alias)?;
    }
    if let Some(credential_ref) = credential_ref {
        validate_label(credential_ref)?;
    }
    let selected = read
        .context
        .or_else(|| (aliases.len() == 1).then(|| aliases[0].clone()));
    let mut briefing = initial(view, selected.clone(), aliases);
    let Some(alias) = selected else {
        if !briefing.configured_contexts.is_empty() {
            briefing.next_action = next(
                Action::Run,
                "More than one context is configured",
                "Select a context explicitly",
            );
        }
        return print(
            &briefing,
            read.json,
            credential_ref
                .map(|_| Err("Select a connected context to read the lifecycle journal".into())),
        );
    };
    let Some(binding) = config.binding(&alias)? else {
        briefing.next_action.reason = format!(
            "Context {alias} is missing. Obtain an owner-provided descriptor and a local credential reference"
        );
        return print(
            &briefing,
            read.json,
            credential_ref
                .map(|_| Err("Connect the selected context to read the lifecycle journal".into())),
        );
    };

    let descriptor = &binding.descriptor;
    briefing.scope = Some(descriptor.scope.clone());
    briefing.cluster = descriptor.cluster;
    let deadline = Instant::now() + command_wall();
    let mut readings = Vec::new();
    let mut journal = None;
    if matches!(view, View::Infra | View::Status | View::Allocations) {
        let cache = Cache::new(&alias, &binding);
        let reader = ManagementReader {
            target: &descriptor.management,
            key: config.management_key(&binding.credential_ref),
            deadline,
        };
        let pools = || {
            observe(
                &descriptor.scope,
                "pools",
                cache.as_ref(),
                reader.pools(),
                deadline,
            )
        };
        let allocations = || {
            observe(
                &descriptor.scope,
                "allocations",
                cache.as_ref(),
                reader.allocations(),
                deadline,
            )
        };
        let (pools, allocations) = match view {
            View::Infra => std::thread::scope(|threads| {
                let pools = threads.spawn(pools);
                let allocations = threads.spawn(allocations);
                let pools = pools
                    .join()
                    .map_err(|_| "Management pools reader terminated");
                let allocations = allocations
                    .join()
                    .map_err(|_| "Management allocations reader terminated");
                Ok::<_, String>((Some(pools??), Some(allocations??)))
            })?,
            View::Status | View::Allocations => std::thread::scope(|threads| {
                let config = &config;
                let alias = &alias;
                let binding = &binding;
                let lifecycle = threads.spawn(move || {
                    lifecycle::read(
                        config,
                        alias,
                        binding,
                        credential_ref.unwrap_or(&binding.credential_ref),
                        deadline,
                    )
                });
                let observations = if matches!(view, View::Status) {
                    (Some(pools()?), None)
                } else {
                    (None, Some(allocations()?))
                };
                journal = Some(
                    lifecycle
                        .join()
                        .unwrap_or_else(|_| Err("Management controller reader terminated".into())),
                );
                Ok::<_, String>(observations)
            })?,
            _ => unreachable!(),
        };
        if let Some(reading) = pools {
            readings.push(reading.observation.freshness);
            briefing.inventory = Some(reading);
        }
        if let Some(reading) = allocations {
            readings.push(reading.observation.freshness);
            briefing.allocations = Some(reading);
        }
    } else {
        briefing.origins = std::thread::scope(|threads| {
            let readers: Vec<_> = descriptor
                .origins
                .iter()
                .map(|(name, reader)| {
                    let config = &config;
                    let alias = &alias;
                    threads.spawn(move || {
                        origin::read(config, alias, &descriptor.scope, name, reader, deadline)
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|reader| {
                    reader
                        .join()
                        .map_err(|_| "Project observation reader terminated")
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        readings.extend(
            briefing
                .origins
                .iter()
                .map(|reading| reading.observation.freshness),
        );
    }
    (briefing.discovery, briefing.next_action) = readiness(&readings, view);
    if matches!(briefing.next_action.action, Action::Wait)
        && (briefing
            .inventory
            .as_ref()
            .is_some_and(|read| read.timed_out)
            || briefing
                .allocations
                .as_ref()
                .is_some_and(|read| read.timed_out))
    {
        briefing.next_action.reason = "A management reader exceeded the command deadline".into();
    }
    if credential_ref.is_none()
        && let Some(Err(reason)) = &journal
    {
        briefing.next_action.reason.push_str(&format!(
            ". Lifecycle journal unavailable with the context identity: {reason}. See af infra inspect --context {alias} --credential-ref <ref> using an owner-authorized controller identity"
        ));
        journal = None;
    }
    print(&briefing, read.json, journal)
}

fn readiness(readings: &[Freshness], view: View) -> (Readiness, NextAction) {
    if readings.is_empty() {
        return (
            Readiness::Unconfigured,
            next(
                Action::AskOwner,
                "No Project origins were supplied for this context",
                "Obtain an authorized Project reader from its owner",
            ),
        );
    }
    if readings.iter().all(|state| *state == Freshness::Fresh) {
        let action = match view {
            View::Cluster => next(
                Action::Run,
                "Project discovery is ready",
                "Read waiting Tasks with af cluster inbox",
            ),
            View::Inbox => next(
                Action::Run,
                "Authorized Project observations are current",
                "Review any waiting Tasks and their available Decisions",
            ),
            _ => next(
                Action::Run,
                "Infrastructure observations are current",
                "Use the reported headroom and allocation placement",
            ),
        };
        return (Readiness::Ready, action);
    }
    let readiness = if readings
        .iter()
        .any(|state| matches!(state, Freshness::Fresh | Freshness::Stale))
    {
        Readiness::Partial
    } else {
        Readiness::Unavailable
    };
    let action = if readings.iter().any(|state| {
        matches!(
            state,
            Freshness::IdentityMismatch | Freshness::InvalidResponse
        )
    }) {
        next(
            Action::Repair,
            "A reader failed identity or response validation",
            "Verify the owner-provided reader identity and protocol",
        )
    } else if readings
        .iter()
        .any(|state| matches!(state, Freshness::Denied | Freshness::MissingCredential))
    {
        next(
            Action::AskOwner,
            "A reader denied access or needs a local credential reference",
            "Obtain the required read grant and configure its SSH identity",
        )
    } else {
        next(
            Action::Wait,
            "A reader is unavailable or stale",
            "Retry when all selected readers can return a current observation",
        )
    };
    (readiness, action)
}

fn observe<T: Serialize + DeserializeOwned + Send + 'static>(
    scope: &str,
    subject: &'static str,
    cache: Option<&Cache>,
    result: Result<T, ReadFailure>,
    deadline: Instant,
) -> Result<Reading<T>, String> {
    let now = now_ms()?;
    Ok(match result {
        Ok(data) => {
            if let Some(cache) = cache {
                cache.remember(subject, now, &data, deadline);
            }
            Reading {
                observation: observation(scope, subject, Some((now, 0)), Freshness::Fresh),
                timed_out: false,
                data: Some(data),
            }
        }
        Err(ReadFailure::Temporary) => {
            match cache.and_then(|cache| cache.last(subject, now, deadline)) {
                Some(record) => Reading {
                    observation: observation(
                        &record.source,
                        subject,
                        Some((record.observed_unix_ms, now - record.observed_unix_ms)),
                        Freshness::Stale,
                    ),
                    timed_out: false,
                    data: Some(record.data),
                },
                None => unavailable(scope, subject, ReadFailure::Temporary),
            }
        }
        Err(failure) => unavailable(scope, subject, failure),
    })
}

fn observation(
    source: &str,
    subject: &str,
    time: Option<(u64, u64)>,
    freshness: Freshness,
) -> Observation {
    Observation {
        source: source.into(),
        subject: subject.into(),
        revision: None,
        observed_unix_ms: time.map(|(at, _)| at),
        age_ms: time.map(|(_, age)| age),
        freshness,
    }
}

fn unavailable<T>(source: &str, subject: &str, error: ReadFailure) -> Reading<T> {
    Reading {
        observation: observation(source, subject, None, error.freshness()),
        timed_out: matches!(error, ReadFailure::TimedOut),
        data: None,
    }
}

fn next(action: Action, reason: &str, success_condition: &str) -> NextAction {
    NextAction {
        action,
        reason: reason.into(),
        success_condition: success_condition.into(),
    }
}

fn now_ms() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_millis() as u64)
        .map_err(|error| error.to_string())
}

pub(crate) fn is_label(label: &str) -> bool {
    label.len() <= 64
        && label
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn validate_label(label: &str) -> Result<(), String> {
    if is_label(label) {
        Ok(())
    } else {
        Err("Fleet names must start with an ASCII letter or digit and contain at most 64 letters, digits, hyphens or underscores".into())
    }
}

#[derive(Serialize)]
struct InfrastructureObservation<'a> {
    schema: &'static str,
    inventory: &'a BriefingV3,
    lifecycle: Option<&'a lifecycle::View>,
    lifecycle_unavailable: Option<&'a str>,
}

fn print(
    briefing: &BriefingV3,
    json: bool,
    journal: Option<Result<lifecycle::View, String>>,
) -> Result<i32, String> {
    if let Some(Ok(view)) = &journal
        && matches!(view.status, lifecycle::ControllerStatus::Mac(_))
    {
        let output = if json {
            serde_json::to_string(view)
        } else {
            serde_json::to_string_pretty(view)
        };
        println!("{}", output.map_err(|error| error.to_string())?);
        return Ok(0);
    }
    if json {
        let output = match &journal {
            Some(result) => serde_json::to_string(&InfrastructureObservation {
                schema: "af/infra-observation@2",
                inventory: briefing,
                lifecycle: result.as_ref().ok(),
                lifecycle_unavailable: result.as_ref().err().map(String::as_str),
            }),
            None => serde_json::to_string(briefing),
        };
        println!("{}", output.map_err(|e| e.to_string())?);
    } else {
        render(briefing);
        match journal {
            Some(Ok(view)) => match &view.status {
                lifecycle::ControllerStatus::Broker(status) => render_lifecycle(status),
                lifecycle::ControllerStatus::Mac(status) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(status).map_err(|e| e.to_string())?
                    );
                }
            },
            Some(Err(reason)) => {
                println!("Lifecycle unavailable · {}", crate::terminal_text(&reason))
            }
            None => {}
        }
    }
    Ok(0)
}

fn render_lifecycle(status: &af_contracts::fleet::lifecycle::Status) {
    println!(
        "Lifecycle · principal {} · allocation readiness {} · mutation {} · preparation {} · enrollment {}",
        crate::terminal_text(&status.principal),
        word(status.allocation_readiness),
        status.authority.mutation,
        crate::terminal_text(&status.preparation),
        crate::terminal_text(&status.cluster_enrollment),
    );
    let reserved = status.reserved;
    println!(
        "  Reserved · {} VMs · {} vCPUs · {} GiB RAM · {} GiB SSD",
        reserved.instances, reserved.vcpu, reserved.ram_gib, reserved.disk_gib
    );
    for view in &status.allocations {
        let allocation = &view.record;
        println!(
            "  Allocation {} · {} · owner {} · approved by {}",
            crate::terminal_text(&allocation.allocation_id),
            word(allocation.phase),
            crate::terminal_text(&allocation.lifecycle_owner),
            crate::terminal_text(&allocation.approved_by),
        );
        let mismatch = allocation.footprint_mismatch;
        for (dimension, observed, approved) in [
            ("vCPUs", mismatch.vcpus, allocation.desired.vcpu),
            ("GiB RAM", mismatch.ram_gib, allocation.desired.ram_gib),
            ("GiB SSD", mismatch.ssd_gib, allocation.desired.disk_gib),
        ] {
            if let Some(observed) = observed {
                println!(
                    "    Footprint mismatch · {observed} {dimension} observed · {approved} approved"
                );
            }
        }
        if let Some(release) = &allocation.release {
            let disk = release
                .retained_disk_gib
                .map_or_else(|| "unknown".into(), |gib| format!("{gib} GiB"));
            println!(
                "    Release {} · approved by {} · shutdown verified {} · retained disk {disk}",
                crate::terminal_text(&release.plan_id),
                crate::terminal_text(&release.approved_by),
                release.shutdown_verified
            );
        }
    }
    if let Some(consent) = &status.consent {
        println!(
            "  Consent {} · planned by {}",
            crate::terminal_text(&consent.id),
            crate::terminal_text(&consent.planned_by)
        );
    }
    println!(
        "  Lifecycle next action · {} · {}",
        crate::terminal_text(&status.next_action.reason),
        crate::terminal_text(&status.next_action.success_condition)
    );
}

fn word(value: impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => unreachable!("fleet text labels serialize as strings"),
    }
}

fn describe(observation: &Observation, timed_out: bool) {
    let age = observation
        .age_ms
        .map_or_else(|| "unknown age".into(), |age| format!("{age} ms old"));
    let deadline = if timed_out {
        format!(" · {}", ReadFailure::TimedOut.reason())
    } else {
        String::new()
    };
    println!(
        "  {} / {} · {} · {age}{deadline}",
        crate::terminal_text(&observation.source),
        crate::terminal_text(&observation.subject),
        word(observation.freshness)
    );
}

fn render(briefing: &BriefingV3) {
    let context = briefing.context.as_deref().unwrap_or("no context");
    println!("{context} · discovery {}", word(briefing.discovery));
    if let Some(scope) = &briefing.scope {
        println!("Scope {scope}");
    }
    if briefing.context.is_none() && !briefing.configured_contexts.is_empty() {
        println!(
            "Configured contexts: {}",
            briefing.configured_contexts.join(", ")
        );
    }
    if matches!(briefing.view, View::Cluster | View::Inbox) {
        println!(
            "Cluster {} · distributed execution unavailable",
            word(briefing.cluster)
        );
    }
    if matches!(briefing.view, View::Infra | View::Status) {
        println!("Desired footprint unknown");
    }
    if let Some(reading) = &briefing.inventory {
        describe(&reading.observation, reading.timed_out);
        if let Some(inventory) = &reading.data {
            for host in &inventory.hosts {
                println!(
                    "    {} · {} allocatable vCPUs · {} GiB RAM · {} GiB SSD",
                    crate::terminal_text(&host.node),
                    host.available.cpu_ids.len(),
                    host.available.ram_gib,
                    host.available.ssd_gib
                );
                if let Some(capacity) = &host.static_available {
                    println!(
                        "      Static availability · {} vCPUs · {} GiB RAM · {} GiB SSD",
                        capacity.cpu_ids.len(),
                        capacity.ram_gib,
                        capacity.ssd_gib
                    );
                }
            }
            match inventory.pools.as_deref() {
                None => println!("    Storage pool inventory unknown"),
                Some([]) => println!("    No storage pools"),
                Some(pools) => {
                    for pool in pools {
                        let classes = match (pool.static_pool, pool.dynamic_pool) {
                            (true, true) => "static and dynamic",
                            (true, false) => "static",
                            _ => "dynamic",
                        };
                        println!(
                            "    Pool {} ({classes}) · capacity unknown",
                            crate::terminal_text(&pool.name)
                        );
                    }
                }
            }
            println!(
                "    Reservations and physical totals unknown · release {}",
                word(&inventory.release)
            );
        }
    }
    if let Some(reading) = &briefing.allocations {
        describe(&reading.observation, reading.timed_out);
        if let Some(allocations) = &reading.data {
            for allocation in allocations {
                let field = |value: &Option<String>| {
                    crate::terminal_text(value.as_deref().unwrap_or("unknown"))
                };
                let charges = allocation.charged.as_ref().map_or_else(
                    || "charges unknown".to_string(),
                    |charged| {
                        format!(
                            "charged {} vCPUs · {} GiB RAM · {} GB disk",
                            charged.cpu_ids.len(),
                            charged.ram_gib,
                            charged.ssd_gib * 1_073_741_824.0 / 1_000_000_000.0
                        )
                    },
                );
                println!(
                    "    VM {} · {} · host {} · power {} · state {} · {charges} · executor {}",
                    allocation.vmid,
                    field(&allocation.name),
                    field(&allocation.node),
                    field(&allocation.power),
                    field(&allocation.state),
                    field(&allocation.executor)
                );
            }
        }
    }
    for reading in &briefing.origins {
        describe(&reading.observation, reading.timed_out);
        if let Some(origin) = &reading.data {
            println!(
                "    Project {} · Store {} · principal {}",
                origin.project_id, origin.store_id, origin.principal
            );
            if origin.tasks.is_empty() {
                println!("    No waiting Tasks");
            }
            for task in &origin.tasks {
                println!(
                    "    {} · {} · {} · host {}",
                    task.task_id,
                    word(&task.phase),
                    word(task.reason),
                    crate::terminal_text(task.placement.as_deref().unwrap_or("unknown"))
                );
                describe(&task.observation, false);
                if let Some(decision) = &task.decision {
                    println!(
                        "      {} may approve or reject plan {} for revision {}",
                        decision.developer, decision.plan_id, decision.task_revision_id
                    );
                    if let Some(prepared) = &decision.prepared_id {
                        println!("        Prepared experiment {prepared}");
                    }
                }
            }
        }
    }
    println!(
        "Next {} · {}. {}.",
        word(briefing.next_action.action),
        briefing.next_action.reason,
        briefing.next_action.success_condition
    );
}
