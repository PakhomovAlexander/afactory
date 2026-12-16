use std::error::Error;
use std::io::{self, Read, Write};
use std::path::Path;

use af_connector::domain_packs::{
    ISSUE_SYNC_MUTATION, ISSUE_SYNC_RECONCILE, ISSUE_SYNC_STATUS, find_operation,
};
use af_extension::{ConfinedWorkerBatch, OfflineConnector};

#[path = "issue_sync_ref_host/state.rs"]
mod state;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let worker = args.next().ok_or("expected absolute worker path")?;
    let worker = Path::new(&worker);
    if !worker.is_absolute() {
        return Err("expected absolute worker path".into());
    }
    let args = args.collect::<Vec<_>>();
    if let [mode, scope] = args.as_slice()
        && mode == "--state-dir"
    {
        exchange(worker, Path::new(scope), false)
    } else if let [approval, mode, scope] = args.as_slice()
        && approval == "--approve-sync"
        && mode == "--state-dir"
    {
        exchange(worker, Path::new(scope), true)
    } else if matches!(args.as_slice(), [mode, _] if mode == "--probe")
        || matches!(args.as_slice(), [mode] if mode == "--native-probe")
    {
        let batch = ConfinedWorkerBatch::new(worker, args)?;
        let response = batch.exchange(&mut io::stdin())?;
        io::stdout().lock().write_all(&response)?;
        Ok(())
    } else {
        Err(
            "expected [--approve-sync] --state-dir ABSOLUTE_DIR, --probe PORT or --native-probe"
                .into(),
        )
    }
}

fn exchange(worker: &Path, scope: &Path, approved: bool) -> Result<(), Box<dyn Error>> {
    let response = exchange_batch(
        worker,
        scope,
        approved,
        &mut io::stdin(),
        |prefix, mut frames| {
            ConfinedWorkerBatch::new(worker, [])?.exchange_with_prefix(prefix, &mut frames)
        },
    )?;
    let mut output = io::stdout().lock();
    output
        .write_all(&response)
        .and_then(|()| output.flush())
        .map_err(|error| format!("issue-sync reply delivery failed: {error}"))?;
    Ok(())
}

fn exchange_batch(
    worker: &Path,
    scope: &Path,
    approved: bool,
    input: &mut dyn Read,
    launch: impl FnOnce(&[u8], &[u8]) -> Result<Vec<u8>, Box<dyn Error>>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let operations = [ISSUE_SYNC_MUTATION, ISSUE_SYNC_STATUS].map(|name| {
        find_operation(name)
            .expect("shipped issue-sync operation")
            .to_operation()
    });
    let [sync, status] = operations;
    let operations = [sync?, status?];
    let [_, status] = &operations;
    let connector = OfflineConnector::new(worker, &operations);
    let connector = if approved {
        connector.with_reconcilable_mutation(ISSUE_SYNC_MUTATION, ISSUE_SYNC_RECONCILE)
    } else {
        connector
    };
    // Open the scope only once the connector has admitted the complete request batch.
    let mut store = None;
    let mut transaction = None;
    let mut response = Vec::new();
    connector.exchange_using(input, &mut response, |frames| {
        let requests = state::requests(&frames)?;
        let writes = state::has_mutation(&requests);
        store = state::open(scope, writes)?;
        let (staged, replies) =
            state::stage(store.as_ref(), writes, status, &requests, |prefix| {
                launch(prefix, &frames)
            })?;
        transaction = staged;
        Ok(replies)
    })?;
    transaction.map(rusqlite::Transaction::commit).transpose()?;
    if let Some(store) = &store {
        store.publish()?;
    }
    Ok(response)
}
