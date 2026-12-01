//! Offline Report capture and explicit Project collection commands.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use af_scenario::{contract::*, report_collection, runtime, state, store::Store};

use af_project::backlog::collection::Collection;
use af_project::{ProjectStore, require_checkout};
use clap::Subcommand;

use crate::backlog::{Capture, print_document, read_exchange};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Capture a private Report locally and return its receipt
    Record(Capture),
    /// Print the native collection Scenario and its destination-specific identity
    CollectionScenario,
    /// Run a pinned private Report collection or inspect its results
    Collection {
        /// Exact installed collection grant digest
        #[arg(long, value_name = "DIGEST")]
        grant_id: String,
        #[command(subcommand)]
        command: CollectionCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum CollectionCommand {
    /// Sign an authorized projection from the private inbox
    Export {
        /// Local Report ID
        report_id: String,
        /// Producer Minisign secret key file
        #[arg(long)]
        key: PathBuf,
    },
    /// Import a signed projection and return its durable acknowledgement
    Accept {
        /// Signed Report projection file
        packet: PathBuf,
        /// Destination Minisign secret key file
        #[arg(long)]
        key: PathBuf,
    },
    /// Record a receipt for this collection destination
    Ack {
        /// Signed collection receipt file
        receipt: PathBuf,
    },
    /// List local Reports pending delivery to this collection destination
    Outbox,
    /// Collect from enrolled Stores and print the Run's recorded coverage
    Run {
        /// Freeze and analyze a batch under this stable ID
        #[arg(long)]
        batch_id: Option<String>,
        /// Choose a durable Run ID to resume after interruption
        #[arg(long)]
        run_id: Option<String>,
        /// Destination Minisign secret key file
        #[arg(long)]
        key: PathBuf,
    },
    /// Read authorized imports, coverage and analysis revisions
    Show,
    /// Freeze a bounded window of accepted observations
    Freeze {
        /// Stable ID to use again after interruption
        batch_id: String,
    },
    /// Group observations from a frozen window or record a split
    Analyze {
        /// Frozen batch ID
        batch_id: String,
        /// Stable analysis revision ID
        revision: String,
        /// Disputed import sequence to keep separate. Repeat to split more observations.
        #[arg(long)]
        split: Vec<u64>,
    },
    /// Withdraw an imported projection and suppress derived items that used it
    Withdraw {
        /// Import sequence
        sequence: u64,
    },
}

pub(crate) fn run(command: Command, repo: Option<&Path>) -> Result<i32> {
    let (grant_id, command) = match command {
        Command::Record(args) => return crate::backlog::capture(args, repo),
        Command::CollectionScenario => {
            let checkout = require_checkout(repo.unwrap_or_else(|| Path::new(".")))?;
            let destination = destination(&checkout.project_id)?;
            return print_document(&serde_json::json!({
                "scenario_id": report_collection::id(&destination)?,
                "bundle": report_collection::bundle(&destination),
            }));
        }
        Command::Collection { grant_id, command } => (grant_id, command),
    };
    let checkout = require_checkout(repo.unwrap_or_else(|| Path::new(".")))?;
    let state = crate::xdg_state_root()?;
    if let CollectionCommand::Run {
        key,
        batch_id,
        run_id,
    } = command
    {
        return run_scenario(&checkout.project_id, &grant_id, &key, batch_id, run_id);
    }
    if matches!(command, CollectionCommand::Outbox) {
        let store = ProjectStore::open_read_only(&state, &checkout.project_id)?;
        return print_document(&store.report_collection_outbox(&grant_id)?);
    }
    if let CollectionCommand::Export { report_id, key } = command {
        let store = ProjectStore::open_read_only(&state, &checkout.project_id)?;
        return print_document(&store.export_report_collection(&grant_id, &report_id, &key)?);
    }
    let store = if matches!(command, CollectionCommand::Show) {
        ProjectStore::open_read_only(&state, &checkout.project_id)?
    } else {
        crate::project::adopt(&checkout, None)?.0
    };
    if let CollectionCommand::Ack { receipt } = command {
        return print_document(&serde_json::json!({
            "receipt_id": store.acknowledge_report_collection(&grant_id, read_exchange(&receipt)?)?,
        }));
    }
    let mut collection = Collection::open(&store, &grant_id)?;
    match command {
        CollectionCommand::Export { .. } => unreachable!("handled before opening the destination"),
        CollectionCommand::Accept { packet, key } => {
            return print_document(&collection.accept(read_exchange(&packet)?, &key)?);
        }
        CollectionCommand::Run { .. }
        | CollectionCommand::Ack { .. }
        | CollectionCommand::Outbox => {
            unreachable!("handled before opening the collection")
        }
        CollectionCommand::Show => {}
        CollectionCommand::Freeze { batch_id } => collection.freeze(&batch_id)?,
        CollectionCommand::Analyze {
            batch_id,
            revision,
            split,
        } => {
            collection.analyze(
                &batch_id,
                &revision,
                split.into_iter().collect::<BTreeSet<_>>(),
            )?;
        }
        CollectionCommand::Withdraw { sequence } => collection.withdraw(sequence)?,
    }
    print_document(&collection.view()?)
}

pub(crate) fn destination(project_id: &str) -> Result<String> {
    require(
        af_contracts::is_digest(project_id),
        "Invalid Report collection Project",
    )?;
    af_project::store_directory(&crate::xdg_state_root()?, project_id)
        .canonicalize()
        .map_err(|error| format!("resolving Report collection destination: {error}"))?
        .into_os_string()
        .into_string()
        .map_err(|_| "Report collection destination must be UTF-8".into())
}

fn run_scenario(
    project_id: &str,
    grant_id: &str,
    key: &Path,
    batch_id: Option<String>,
    run_id: Option<String>,
) -> Result<i32> {
    let destination = destination(project_id)?;
    let state_home = crate::xdg_state_root()?;
    {
        let store = ProjectStore::open_read_only(&state_home, project_id)?;
        Collection::open(&store, grant_id)?;
    }
    let host = Arc::new(crate::scenario::host::AfHost);
    let pin = Pin::new(
        host.as_ref(),
        report_collection::bundle(&destination),
        Policy {
            schema: "af/scenario-policy@8".into(),
            adapters: Default::default(),
            task_plans: Default::default(),
            task_templates: Default::default(),
            decision_keys: Default::default(),
            nightly_releases: Default::default(),
            performance_publications: Default::default(),
            file_roots: [PathBuf::from(&destination)].into(),
            implementation_startup: None,
        },
    )?;
    require(
        batch_id
            .as_deref()
            .is_none_or(af_contracts::backlog::is_report_id),
        "Invalid Report collection batch ID",
    )?;
    let key = crate::resolve_filesystem_path(key)?
        .into_os_string()
        .into_string()
        .map_err(|_| "Report collection key path must be UTF-8")?;
    let id = match run_id {
        Some(id) => id,
        None => format!("reports-{}", &execution_id()?["sha256:".len()..][..32]),
    };
    let inputs = [
        ("subject", project_id.into()),
        ("revision", grant_id.into()),
        ("body", batch_id.unwrap_or_else(|| ".".into())),
        ("key", key),
    ]
    .into_iter()
    .map(|(port, value)| (port.into(), Datum::Text(value)))
    .collect();
    let limits = pin.bundle.definitions[&pin.bundle.root].limits.clone();
    let run = state::Run::new(
        host.as_ref(),
        id.clone(),
        pin,
        inputs,
        limits,
        runtime::now()?,
        None,
    )?;
    let scenario_store = Store::open(host, None, true)?;
    scenario_store.update(|world| {
        if let Some(old) = world.runs.get(&id) {
            return require(
                old.ant.is_none()
                    && old.pin == run.pin
                    && old.frames["root"].inputs == run.frames["root"].inputs,
                "Report collection Run ID already binds different authority or inputs",
            );
        }
        world.admit_run(run).map(|_| ())
    })?;
    let run = runtime::resume(&scenario_store, &id, None)?;
    if run.status != state::Status::Succeeded {
        return Err(format!(
            "Report collection Scenario Run {id}: {}",
            run.failure.unwrap_or_else(|| format!("{:?}", run.status))
        ));
    }
    let Some(Datum::Action(receipt)) = run.frames["root"]
        .outputs
        .as_ref()
        .and_then(|outputs| outputs.get("collection"))
    else {
        return Err("Completed Report collection Run has no Action receipt".into());
    };
    let mut result: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&receipt.evidence)
            .map_err(|error| format!("Invalid Report collection Action evidence: {error}"))?;
    result.insert("scenario_run_id".into(), serde_json::Value::String(id));
    result.insert(
        "action_receipt".into(),
        serde_json::to_value(receipt)
            .map_err(|error| format!("Encoding Report collection Action receipt: {error}"))?,
    );
    print_document(&result)
}

pub(crate) fn run_action(
    run: &state::Run,
    dispatch: &state::Dispatch,
    grant: &Grant,
    cancellation: &AtomicBool,
) -> Result<Option<String>> {
    run_action_guarded(run, dispatch, grant, cancellation, || Ok(()))
}

pub(crate) fn recorded_action_evidence(
    dispatch: &state::Dispatch,
    grant: &Grant,
) -> Result<Option<String>> {
    let project = dispatch.inputs["subject"].as_text()?;
    require(
        destination(project)? == grant.destination,
        "Report collection Project does not match the pinned destination",
    )?;
    let store = ProjectStore::open_read_only(&crate::xdg_state_root()?, project)?;
    let collection = Collection::open(&store, dispatch.inputs["revision"].as_text()?)?;
    Ok(collection
        .recorded_evidence(&dispatch.intent.id)
        .map(str::to_owned))
}

pub(crate) fn run_action_guarded(
    run: &state::Run,
    dispatch: &state::Dispatch,
    grant: &Grant,
    cancellation: &AtomicBool,
    authorize: impl Fn() -> Result<()>,
) -> Result<Option<String>> {
    let project_id = dispatch.inputs["subject"].as_text()?;
    require(
        destination(project_id)? == grant.destination,
        "Report collection Project does not match the pinned destination",
    )?;
    let key = Path::new(dispatch.inputs["key"].as_text()?);
    require(
        key.is_absolute(),
        "Report collection key path must be absolute",
    )?;
    let grant_id = dispatch.inputs["revision"].as_text()?;
    let occurrence_batch;
    let batch = match dispatch.inputs["body"].as_text()? {
        "." => None,
        "*" => {
            occurrence_batch = format!("reports-{}", &run.execution_id["sha256:".len()..][..32]);
            Some(occurrence_batch.as_str())
        }
        id => {
            require(
                af_contracts::backlog::is_report_id(id),
                "Invalid Report collection batch ID",
            )?;
            Some(id)
        }
    };
    let deadline = Instant::now() + Duration::from_millis(dispatch.timeout_ms);
    let store = ProjectStore::open_waiting(
        &crate::project::Application,
        &crate::xdg_state_root()?,
        project_id,
        af_project::Wait::Until(deadline.min(Instant::now() + Duration::from_millis(100))),
    );
    let store = match store {
        Ok(store) => store,
        Err(af_project::Unopened::Locked) => return Ok(None),
        Err(error) => return Err(error.message()),
    };
    authorize()?;
    let mut collection = Collection::open(&store, grant_id)?;
    collection
        .run(
            &dispatch.intent.id,
            key,
            batch,
            deadline,
            cancellation,
            |before_analysis| {
                if before_analysis {
                    #[cfg(debug_assertions)]
                    crate::task_commands::runs::observation_barrier("report-collection-analysis")?;
                }
                authorize()
            },
        )
        .map(Some)
}
