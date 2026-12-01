//! Project-scoped collection over retained private Reports.

mod analysis;
mod contracts;

pub use contracts::{Export, Receipt, ResultView};

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use af_contracts::backlog::intake::MAX_POLICY_BYTES;
use af_contracts::backlog::{Report, is_report_id, valid_text};
use af_contracts::{is_digest, project::is_commit_id};
use af_store::{canonical::blob_content_id, local_fs};
use minisign::PublicKey;
use serde_json::json;

use self::contracts::*;
use super::intake::{key_id, public_key, sign_body, signing_key, value_id, verify_body};
use crate::{ProjectStore, Wait, now_unix_ms, store_directory};

const GRANT_FILE: &str = "report-collection-grant-v1.json";
const STATE_FILE: &str = "report-collection-v3.json";
const STATE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ORIGINS: usize = 64;
const MAX_TRANSFERS_PER_ORIGIN: usize = 64;
const MAX_BUDGET: usize = 4096;

struct PinnedGrant {
    grant: Grant,
    id: String,
    destination_id: String,
    authority: PublicKey,
    origins: BTreeMap<String, (PublicKey, Option<Mount>)>,
}

impl PinnedGrant {
    fn load(store: &ProjectStore, id: &str) -> Result<Self, String> {
        let bytes = local_fs::read_bounded(&store.directory.join(GRANT_FILE), MAX_POLICY_BYTES)
            .map_err(|error| format!("reading Report collection grant: {error}"))?;
        if blob_content_id(&bytes) != id {
            return Err("Report collection grant differs from its pin".into());
        }
        let mut grant: Grant =
            serde_json::from_slice(&bytes).map_err(|_| "invalid Report collection grant")?;
        if grant.project_id != store.project_id
            || !grant.destination.is_absolute()
            || grant.fields.is_empty()
            || grant.retention_ms == 0
            || !(1..=MAX_BUDGET).contains(&grant.analysis_budget)
            || !(1..=MAX_ORIGINS).contains(&grant.origins.len())
        {
            return Err("invalid Report collection grant scope or bounds".into());
        }
        let destination = grant
            .destination
            .to_str()
            .ok_or("Report collection destination must be UTF-8")?;
        if grant.scenario_id != af_scenario::report_collection::id(destination)? {
            return Err("Report collection grant does not pin the shipped Scenario".into());
        }
        let authority = public_key(&grant.authority_key)?;
        let mut origins = BTreeMap::new();
        for origin in std::mem::take(&mut grant.origins) {
            let key = public_key(&origin.producer_key)?;
            if key_id(&key) == key_id(&authority)
                || origin.mount.as_ref().is_some_and(|mount| {
                    !mount.state_home.is_absolute() || !mount.signing_key.is_absolute()
                })
                || origins.insert(key_id(&key), (key, origin.mount)).is_some()
            {
                return Err("invalid or duplicate Report collection origin".into());
            }
        }
        let destination_id =
            value_id(&(&grant.project_id, &grant.destination, key_id(&authority)))?;
        Ok(Self {
            grant,
            id: id.into(),
            destination_id,
            authority,
            origins,
        })
    }
}

fn projection(report: &Report, fields: &BTreeSet<Field>) -> Projection {
    fields
        .iter()
        .filter_map(|&field| {
            let value = match field {
                Field::Title => json!(report.title),
                Field::Observed => json!(report.observed),
                Field::Repro => json!(report.repro.as_ref()?),
                Field::EvidenceIds => json!(
                    report
                        .evidence
                        .iter()
                        .map(|e| &e.content_id)
                        .collect::<Vec<_>>()
                ),
            };
            Some((field, value))
        })
        .collect()
}

fn valid_fields(fields: &Projection) -> bool {
    use af_contracts::backlog::{MAX_EVIDENCE, MAX_TEXT_BYTES, MAX_TITLE_BYTES};
    fields.iter().all(|(field, value)| match field {
        Field::Title => value
            .as_str()
            .is_some_and(|text| valid_text(text, MAX_TITLE_BYTES, false)),
        Field::Observed | Field::Repro => value
            .as_str()
            .is_some_and(|text| valid_text(text, MAX_TEXT_BYTES, true)),
        Field::EvidenceIds => value.as_array().is_some_and(|ids| {
            ids.len() <= MAX_EVIDENCE && ids.iter().all(|id| id.as_str().is_some_and(is_digest))
        }),
    })
}

fn projection_digest(
    destination: &str,
    source: &Source,
    fields: &Projection,
) -> Result<String, String> {
    value_id(&(ExportSchema::V1, destination, source, fields))
}

fn local_source(
    report: &Report,
    producer_incarnation: String,
    report_type: ReportType,
) -> Result<Source, String> {
    Ok(Source {
        project_id: report.project_id.clone(),
        producer_incarnation,
        report_id: report.report_id.clone(),
        revision: 1,
        report_digest: value_id(report)?,
        source_revision: report.source_revision.clone(),
        report_type,
    })
}

fn extends_projection(
    previous: &Projection,
    authorized_before: &BTreeSet<Field>,
    incoming: &Projection,
) -> bool {
    incoming.len() > previous.len()
        && previous
            .iter()
            .all(|(field, value)| incoming.get(field) == Some(value))
        && incoming
            .keys()
            .all(|field| previous.contains_key(field) || !authorized_before.contains(field))
}

impl ProjectStore {
    pub fn export_report_collection(
        &self,
        grant_id: &str,
        report_id: &str,
        key: &Path,
    ) -> Result<Export, String> {
        let grant = PinnedGrant::load(self, grant_id)?;
        self.export_projection(&grant, report_id, key)
    }

    fn export_projection(
        &self,
        grant: &PinnedGrant,
        report_id: &str,
        key: &Path,
    ) -> Result<Export, String> {
        let producer = collection_producer(self, grant)?;
        let producer_incarnation = key_id(&producer);
        let report = self
            .local_backlog_report(report_id)?
            .ok_or("no local report with that ID")?;
        let body = ExportBody {
            destination_id: grant.destination_id.clone(),
            fields: projection(&report, &grant.grant.fields),
            source: local_source(&report, producer_incarnation, grant.grant.report_type)?,
        };
        let schema = ExportSchema::V1;
        let projection_digest =
            projection_digest(&body.destination_id, &body.source, &body.fields)?;
        let signature = sign_body(
            &(schema, &body, &projection_digest),
            &producer,
            &signing_key(&producer, key)?,
        )?;
        Ok(Export {
            schema,
            body,
            projection_digest,
            signature,
        })
    }

    pub fn report_collection_outbox(&self, grant_id: &str) -> Result<Vec<String>, String> {
        let grant = PinnedGrant::load(self, grant_id)?;
        let producer = collection_producer(self, &grant)?;
        self.collection_pending(&grant, &key_id(&producer))
    }

    fn collection_pending(
        &self,
        grant: &PinnedGrant,
        producer_id: &str,
    ) -> Result<Vec<String>, String> {
        let mut pending = Vec::new();
        for report in self.local_backlog_reports()? {
            let (source, digest) = local_projection(grant, producer_id, &report)?;
            let path = self.collection_ack_path(&digest);
            if read_ack(&path, grant, &source, &digest)?.is_none() {
                pending.push(report.report_id);
            }
        }
        pending.sort_unstable();
        Ok(pending)
    }

    fn collection_ack_path(&self, digest: &str) -> std::path::PathBuf {
        debug_assert!(is_digest(digest));
        self.directory.join(format!(
            "report-collection-ack-v1-{}.json",
            &digest["sha256:".len()..]
        ))
    }

    pub fn acknowledge_report_collection(
        &self,
        grant_id: &str,
        receipt: Receipt,
    ) -> Result<String, String> {
        let grant = PinnedGrant::load(self, grant_id)?;
        self.acknowledge_collection(&grant, receipt)
    }

    fn acknowledge_collection(
        &self,
        grant: &PinnedGrant,
        receipt: Receipt,
    ) -> Result<String, String> {
        if !self.writable {
            return Err(
                "Report collection acknowledgement requires an exclusive Project Store writer"
                    .into(),
            );
        }
        let producer_id = key_id(&collection_producer(self, grant)?);
        let report = self
            .local_backlog_report(&receipt.body.source.report_id)?
            .ok_or("no local report for collection receipt")?;
        let (source, digest) = local_projection(grant, &producer_id, &report)?;
        check_ack(&receipt, grant, &source, &digest)?;
        let receipt_id = value_id(&receipt.body)?;
        let path = self.collection_ack_path(&digest);
        if let Some(previous) = read_ack(&path, grant, &source, &digest)? {
            if previous.body != receipt.body {
                return Err("Report already acknowledges a different collection receipt".into());
            }
            return Ok(receipt_id);
        }
        write_json(&path, &receipt, MAX_POLICY_BYTES)?;
        Ok(receipt_id)
    }
}

fn collection_producer(store: &ProjectStore, grant: &PinnedGrant) -> Result<PublicKey, String> {
    let policy = store.require_intake_policy()?;
    let producer = policy
        .producer
        .ok_or("no local backlog producer configured")?;
    if !grant.origins.contains_key(&key_id(&producer)) {
        return Err("local Report origin is outside the collection grant".into());
    }
    Ok(producer)
}

fn local_projection(
    grant: &PinnedGrant,
    producer: &str,
    report: &Report,
) -> Result<(Source, String), String> {
    let source = local_source(report, producer.into(), grant.grant.report_type)?;
    let fields = projection(report, &grant.grant.fields);
    let digest = projection_digest(&grant.destination_id, &source, &fields)?;
    Ok((source, digest))
}

fn check_ack(
    receipt: &Receipt,
    grant: &PinnedGrant,
    source: &Source,
    digest: &str,
) -> Result<(), String> {
    if receipt.body.destination_id != grant.destination_id
        || receipt.body.sequence.get() == 0
        || receipt.body.source != *source
        || receipt.body.projection_digest != digest
    {
        return Err(
            "collection receipt does not cover the exact local Report and destination".into(),
        );
    }
    verify_body(
        &(receipt.schema, &receipt.body),
        &receipt.signature,
        &grant.authority,
    )
}

fn read_ack(
    path: &Path,
    grant: &PinnedGrant,
    source: &Source,
    digest: &str,
) -> Result<Option<Receipt>, String> {
    let receipt = match local_fs::read_bounded(path, MAX_POLICY_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "invalid Report collection acknowledgement")?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "reading Report collection acknowledgement: {error}"
            ));
        }
    };
    check_ack(&receipt, grant, source, digest)?;
    Ok(Some(receipt))
}

fn write_json(path: &Path, value: &impl serde::Serialize, limit: u64) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "encoding Report collection Store")?;
    if bytes.len() as u64 > limit {
        return Err("Report collection Store size limit reached".into());
    }
    let directory = path
        .parent()
        .expect("collection data has a Store directory");
    let write = || -> std::io::Result<()> {
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(path)?;
        File::open(directory)?.sync_all()
    };
    write().map_err(|error| format!("committing Report collection: {error}"))
}

/// The caller holds the central Project Store lock for the lifetime of this view.
pub struct Collection<'a> {
    store: &'a ProjectStore,
    grant: PinnedGrant,
    state: State,
    now: u64,
}

impl<'a> Collection<'a> {
    pub fn analysis_budget(&self) -> usize {
        self.grant.grant.analysis_budget
    }

    pub fn open(store: &'a ProjectStore, grant_id: &str) -> Result<Self, String> {
        let grant = PinnedGrant::load(store, grant_id)?;
        if store.directory.canonicalize().ok().as_ref() != Some(&grant.grant.destination) {
            return Err("Report collection grant names a different destination".into());
        }
        for previous in ["report-collection-v1.json", "report-collection-v2.json"] {
            if store.directory.join(previous).symlink_metadata().is_ok() {
                return Err("Previous Report collection Store version is unsupported".into());
            }
        }
        let path = store.directory.join(STATE_FILE);
        let state: State = match local_fs::read_bounded(&path, STATE_BYTES) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|_| "invalid Report collection Store")?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => State {
                schema: StoreSchema::V3,
                destination_id: grant.destination_id.clone(),
                imports: Vec::new(),
                coverage: BTreeMap::new(),
                batches: BTreeMap::new(),
                runs: BTreeMap::new(),
            },
            Err(error) => return Err(format!("reading Report collection Store: {error}")),
        };
        let collection = Self {
            store,
            grant,
            state,
            now: now_unix_ms(),
        };
        collection.validate_state()?;
        Ok(collection)
    }

    fn validate_state(&self) -> Result<(), String> {
        if self.state.destination_id != self.grant.destination_id {
            return Err("Report collection Store belongs to a different destination".into());
        }
        let project = &self.store.project_id;
        let mut identities = BTreeMap::new();
        let mut projections = BTreeSet::new();
        let mut cursors = BTreeMap::new();
        for (index, row) in self.state.imports.iter().enumerate() {
            let sequence = index as u64 + 1;
            let source = &row.source;
            let receipt = &row.receipt.body;
            if source.project_id != *project
                || source.revision != 1
                || !is_digest(&source.producer_incarnation)
                || !is_report_id(&source.report_id)
                || !is_digest(&source.report_digest)
                || source
                    .source_revision
                    .as_deref()
                    .is_some_and(|revision| !is_commit_id(revision))
                || receipt.sequence.get() != sequence
                || receipt.destination_id != self.state.destination_id
                || receipt.source != *source
                || receipt.projection_digest != row.projection_digest
                || !projections.insert((source.identity(), &row.projection_digest))
                || *identities
                    .entry(source.identity())
                    .or_insert((source, row.accepted_unix_ms))
                    != (source, row.accepted_unix_ms)
                || row.authorized_fields.is_empty()
                || !is_digest(&row.projection_digest)
            {
                return Err("invalid Report collection ledger identity".into());
            }
            verify_body(
                &(row.receipt.schema, receipt),
                &row.receipt.signature,
                &self.grant.authority,
            )?;
            if let Some(fields) = &row.fields {
                if !valid_fields(fields)
                    || !fields
                        .keys()
                        .all(|field| row.authorized_fields.contains(field))
                    || row.projection_digest
                        != projection_digest(&self.grant.destination_id, source, fields)?
                {
                    return Err("invalid Report collection ledger projection".into());
                }
            }
            cursors.insert(source.producer_incarnation.as_str(), sequence);
        }
        if cursors.iter().any(|(id, cursor)| {
            self.state
                .coverage
                .get(*id)
                .is_none_or(|row| row.cursor != *cursor)
        }) || self.state.coverage.iter().any(|(id, row)| {
            row.cursor != cursors.get(id.as_str()).copied().unwrap_or_default()
                || row
                    .last_attempted
                    .as_deref()
                    .is_some_and(|id| !is_report_id(id))
                || row.rejected_reports.iter().any(|id| !is_report_id(id))
        }) {
            return Err("invalid Report collection coverage cursor".into());
        }
        for (intent, run) in &self.state.runs {
            if !is_digest(intent)
                || run.windows.len() > MAX_ORIGINS
                || run.windows.iter().any(|(origin, ids)| {
                    !is_digest(origin)
                        || ids.len() > MAX_TRANSFERS_PER_ORIGIN
                        || ids.iter().any(|id| !is_report_id(id))
                        || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
                })
                || run
                    .evidence
                    .as_deref()
                    .is_some_and(|evidence| af_scenario::contract::text(evidence).is_err())
            {
                return Err("invalid Report collection Run checkpoint".into());
            }
        }
        self.validate_batches()
    }

    fn persist(&mut self) -> Result<(), String> {
        if !self.store.writable {
            return Err("Report collection requires an exclusive Project Store writer".into());
        }
        // Remove previously retained payloads after expiry or revocation. The immutable
        // identity, digest and receipt remain so retries cannot resurrect withdrawn bytes.
        for row in &mut self.state.imports {
            if self.now
                >= row
                    .accepted_unix_ms
                    .saturating_add(self.grant.grant.retention_ms)
                || !self
                    .grant
                    .origins
                    .contains_key(&row.source.producer_incarnation)
                || row
                    .fields
                    .as_ref()
                    .is_some_and(|f| !f.keys().all(|k| self.grant.grant.fields.contains(k)))
            {
                row.fields = None;
            }
        }
        write_json(
            &self.store.directory.join(STATE_FILE),
            &self.state,
            STATE_BYTES,
        )
    }

    pub fn accept(&mut self, export: Export, key: &Path) -> Result<Receipt, String> {
        self.accept_with_diagnostic(export, key, false)?
    }

    fn accept_with_diagnostic(
        &mut self,
        export: Export,
        key: &Path,
        mounted: bool,
    ) -> Result<Result<Receipt, String>, String> {
        let source = &export.body.source;
        let producer_id = source.producer_incarnation.clone();
        let report_id = source.report_id.clone();
        let scoped = source.project_id == self.store.project_id
            && export.body.destination_id == self.grant.destination_id;
        let accepted = self.prepare_import(export, key);
        let (receipt, new) = match accepted {
            Ok(value) => value,
            Err(error) => {
                if scoped && self.grant.origins.contains_key(&producer_id) {
                    let coverage = self.state.coverage.entry(producer_id).or_default();
                    if mounted {
                        reject(coverage, &report_id);
                    } else {
                        coverage.rejects = coverage.rejects.saturating_add(1);
                    }
                    self.persist()?;
                }
                return Ok(Err(error));
            }
        };
        let coverage = self.state.coverage.entry(producer_id).or_default();
        coverage.rejected_reports.remove(&report_id);
        coverage.last_contact_unix_ms = Some(self.now);
        coverage.pending = true;
        coverage.lag = None;
        if let Some(row) = new {
            coverage.cursor = row.receipt.body.sequence.get();
            self.state.imports.push(row);
        }
        self.persist()?;
        Ok(Ok(receipt))
    }

    fn prepare_import(
        &self,
        export: Export,
        key: &Path,
    ) -> Result<(Receipt, Option<Import>), String> {
        let ExportBody {
            destination_id,
            source,
            fields,
        } = &export.body;
        if source.project_id != self.store.project_id
            || destination_id != &self.grant.destination_id
        {
            return Err("Report export names a different Project or destination".into());
        }
        let (producer, _) = self
            .grant
            .origins
            .get(&source.producer_incarnation)
            .ok_or("Report producer is outside the collection grant")?;
        verify_body(
            &(export.schema, &export.body, &export.projection_digest),
            &export.signature,
            producer,
        )?;
        if source.revision != 1
            || !is_report_id(&source.report_id)
            || !is_digest(&source.report_digest)
            || source
                .source_revision
                .as_deref()
                .is_some_and(|revision| !is_commit_id(revision))
            || !valid_fields(fields)
            || !fields
                .keys()
                .all(|field| self.grant.grant.fields.contains(field))
            || [Field::Title, Field::Observed, Field::EvidenceIds]
                .iter()
                .any(|field| self.grant.grant.fields.contains(field) && !fields.contains_key(field))
        {
            return Err("Report export has unauthorized fields or invalid provenance".into());
        }
        let projection_digest = projection_digest(&self.grant.destination_id, source, fields)?;
        if projection_digest != export.projection_digest {
            return Err("Report export differs from its projection digest".into());
        }
        let mut accepted_unix_ms = self.now;
        let mut previous = None;
        for row in self
            .state
            .imports
            .iter()
            .rev()
            .filter(|row| row.source.identity() == source.identity())
        {
            if row.source != *source {
                return Err("Report export conflicts with an immutable import identity".into());
            }
            if row.projection_digest == projection_digest {
                return Ok((row.receipt.clone(), None));
            }
            previous = previous.or(Some(row));
        }
        if let Some(row) = previous {
            accepted_unix_ms = row.accepted_unix_ms;
            let Some(old_fields) = row.fields.as_ref().filter(|_| {
                self.now < accepted_unix_ms.saturating_add(self.grant.grant.retention_ms)
            }) else {
                return Err("Report projection cannot extend a withdrawn or expired import".into());
            };
            if !extends_projection(old_fields, &row.authorized_fields, fields) {
                return Err("Report export conflicts with an immutable import identity".into());
            }
        }
        let schema = ReceiptSchema::V1;
        let body = ReceiptBody {
            destination_id: self.grant.destination_id.clone(),
            source: source.clone(),
            projection_digest: projection_digest.clone(),
            sequence: (self.state.imports.len() as u64 + 1).into(),
        };
        let signature = sign_body(
            &(schema, &body),
            &self.grant.authority,
            &signing_key(&self.grant.authority, key)?,
        )?;
        let receipt = Receipt {
            schema,
            body,
            signature,
        };
        let row = Import {
            source: source.clone(),
            projection_digest,
            accepted_unix_ms,
            authorized_fields: self.grant.grant.fields.clone(),
            fields: Some(export.body.fields),
            receipt: receipt.clone(),
        };
        Ok((receipt, Some(row)))
    }

    pub fn recorded_evidence(&self, intent: &str) -> Option<&str> {
        self.state.runs.get(intent)?.evidence.as_deref()
    }

    pub fn run(
        &mut self,
        intent: &str,
        key: &Path,
        batch_id: Option<&str>,
        deadline: Instant,
        cancellation: &AtomicBool,
        authorize: impl Fn(bool) -> Result<(), String>,
    ) -> Result<String, String> {
        if !is_digest(intent) {
            return Err("invalid Report collection intent".into());
        }
        if let Some(evidence) = self.recorded_evidence(intent) {
            return Ok(evidence.to_owned());
        }
        signing_key(&self.grant.authority, key)?;
        let live = || {
            if cancellation.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err("Report collection cancelled or timed out".into());
            }
            Ok(())
        };
        let check = || {
            live()?;
            authorize(false)?;
            live()
        };
        check()?;
        self.state.runs.entry(intent.into()).or_default();
        let origins: Vec<_> = self
            .grant
            .origins
            .iter()
            .map(|(id, (_, mount))| {
                (
                    id.clone(),
                    mount
                        .as_ref()
                        .map(|m| (m.state_home.clone(), m.signing_key.clone())),
                )
            })
            .collect();
        for (id, mount) in origins {
            check()?;
            let pending = match mount {
                Some((home, signing_key)) => {
                    self.collect_origin(intent, key, &id, (&home, &signing_key), &check)?
                }
                None => None,
            };
            if pending.is_none() {
                self.state
                    .runs
                    .get_mut(intent)
                    .expect("admitted intent")
                    .windows
                    .entry(id.clone())
                    .or_default();
            }
            let coverage = self.state.coverage.entry(id).or_default();
            coverage.lag = pending;
            coverage.pending = pending != Some(0);
            if pending.is_some() {
                coverage.last_contact_unix_ms = Some(self.now);
            }
            check()?;
            self.persist()?;
        }
        check()?;
        if let Some(batch) = batch_id {
            self.freeze(batch)?;
            check()?;
            self.prepare_analysis(batch, "initial", BTreeSet::new())?;
            authorize(true)?;
            check()?;
            self.analyze(batch, "initial", BTreeSet::new())?;
        }
        check()?;
        let coverage: BTreeMap<_, _> = self
            .grant
            .origins
            .keys()
            .map(|id| {
                let row = &self.state.coverage[id];
                (
                    id,
                    json!({
                        "cursor": row.cursor,
                        "last_contact_unix_ms": row.last_contact_unix_ms,
                        "rejects": row.rejects,
                        "rejected_count": row.rejected_reports.len(),
                        "lag": row.lag,
                        "pending": row.pending,
                    }),
                )
            })
            .collect();
        let evidence = json!({
            "grant_id": self.grant.id,
            "destination_id": self.grant.destination_id,
            "scenario_id": self.grant.grant.scenario_id,
            "report_type": self.grant.grant.report_type,
            "fields": self.grant.grant.fields,
            "retention_ms": self.grant.grant.retention_ms,
            "analysis_budget": self.grant.grant.analysis_budget,
            "batch": batch_id.map(|id| &self.state.batches[id].frozen),
            "paid_inference_calls": 0,
            "coverage": coverage,
            "observation_count": self.current_sequences().len(),
        })
        .to_string();
        af_scenario::contract::text(&evidence)?;
        self.state
            .runs
            .get_mut(intent)
            .expect("admitted intent")
            .evidence = Some(evidence.clone());
        self.persist()?;
        Ok(evidence)
    }

    fn collect_origin(
        &mut self,
        intent: &str,
        key: &Path,
        id: &str,
        mount: (&Path, &Path),
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<Option<usize>, String> {
        let (home, signing_key) = mount;
        let path = store_directory(home, &self.store.project_id);
        let Ok(path) = path.canonicalize() else {
            return Ok(None);
        };
        if path == self.grant.grant.destination {
            return Ok(None);
        }
        let opened = ProjectStore::open_unrecorded_waiting(
            home,
            &self.store.project_id,
            Wait::Until(Instant::now() + Duration::from_millis(100)),
        );
        let Ok(producer) = opened else {
            return Ok(None);
        };
        let Ok(pinned) = PinnedGrant::load(&producer, &self.grant.id) else {
            return Ok(None);
        };
        let Ok(producer_key) = collection_producer(&producer, &pinned) else {
            return Ok(None);
        };
        if key_id(&producer_key) != id {
            return Ok(None);
        }
        let Ok(pending) = producer.collection_pending(&pinned, id) else {
            return Ok(None);
        };
        let window = if let Some(window) = self.state.runs[intent].windows.get(id) {
            window.clone()
        } else {
            let last = self
                .state
                .coverage
                .get(id)
                .and_then(|row| row.last_attempted.as_ref());
            let window = next_window(&pending, last);
            self.state
                .runs
                .get_mut(intent)
                .expect("admitted intent")
                .windows
                .insert(id.into(), window.clone());
            check()?;
            self.persist()?;
            window
        };
        let mut lag = pending.len();
        for report_id in window.iter().filter(|id| pending.binary_search(id).is_ok()) {
            check()?;
            let coverage = self.state.coverage.entry(id.to_owned()).or_default();
            coverage.last_attempted = Some(report_id.clone());
            let packet = match producer.export_projection(&pinned, report_id, signing_key) {
                Ok(packet) => packet,
                Err(_) => {
                    reject(coverage, report_id);
                    check()?;
                    self.persist()?;
                    continue;
                }
            };
            // The import and its cursor become durable before the producer sees the receipt.
            check()?;
            if let Ok(receipt) = self.accept_with_diagnostic(packet, key, true)? {
                check()?;
                if producer.acknowledge_collection(&pinned, receipt).is_ok() {
                    lag -= 1;
                } else {
                    reject(
                        self.state.coverage.entry(id.to_owned()).or_default(),
                        report_id,
                    );
                    check()?;
                    self.persist()?;
                }
            }
        }
        Ok(Some(lag))
    }

    pub fn withdraw(&mut self, sequence: u64) -> Result<(), String> {
        let index = sequence
            .checked_sub(1)
            .and_then(|seq| usize::try_from(seq).ok())
            .ok_or("invalid Report sequence")?;
        let source = self
            .state
            .imports
            .get(index)
            .ok_or("unknown Report sequence")?
            .source
            .clone();
        for row in &mut self.state.imports {
            if row.source.identity() == source.identity() {
                row.fields = None;
            }
        }
        self.persist()
    }

    fn authorized_fields<'row>(&self, row: &'row Import) -> Option<&'row Projection> {
        row.fields.as_ref().filter(|fields| {
            self.grant
                .origins
                .contains_key(&row.source.producer_incarnation)
                && self.now
                    < row
                        .accepted_unix_ms
                        .saturating_add(self.grant.grant.retention_ms)
                && fields
                    .keys()
                    .all(|field| self.grant.grant.fields.contains(field))
        })
    }

    fn observation(&self, sequence: u64) -> Option<Observation> {
        let index = usize::try_from(sequence.checked_sub(1)?).ok()?;
        let row = self.state.imports.get(index)?;
        Some(Observation {
            sequence,
            source: row.source.clone(),
            fields: self.authorized_fields(row)?.clone(),
        })
    }

    fn current_sequences(&self) -> BTreeSet<u64> {
        let mut latest = BTreeMap::new();
        for (i, row) in self.state.imports.iter().enumerate() {
            if self.authorized_fields(row).is_some() {
                latest.insert(row.source.identity(), i as u64 + 1);
            }
        }
        latest.into_values().collect()
    }

    pub fn view(&self) -> Result<ResultView, String> {
        let coverage = self
            .grant
            .origins
            .keys()
            .map(|id| {
                let row = self.state.coverage.get(id).cloned().unwrap_or(Coverage {
                    pending: true,
                    ..Coverage::default()
                });
                (id.clone(), row)
            })
            .collect();
        let ledger = self
            .current_sequences()
            .into_iter()
            .filter_map(|sequence| self.observation(sequence))
            .collect();
        let (batches, analyses) = self.batch_views()?;
        Ok(ResultView {
            schema: ResultSchema::V2,
            project_id: self.store.project_id.clone(),
            destination_id: self.grant.destination_id.clone(),
            grant_id: self.grant.id.clone(),
            scenario_id: self.grant.grant.scenario_id.clone(),
            scenario_run_id: None,
            report_type: self.grant.grant.report_type,
            fields: self.grant.grant.fields.clone(),
            retention_ms: self.grant.grant.retention_ms,
            analysis_budget: self.grant.grant.analysis_budget,
            coverage,
            ledger,
            batches,
            analyses,
        })
    }
}

fn next_window(pending: &[String], last: Option<&String>) -> Vec<String> {
    let start = last.map_or(0, |last| {
        pending.partition_point(|report_id| report_id <= last)
    });
    pending[start..]
        .iter()
        .chain(&pending[..start])
        .take(MAX_TRANSFERS_PER_ORIGIN)
        .cloned()
        .collect()
}

fn reject(coverage: &mut Coverage, report_id: &str) {
    coverage.rejects = coverage.rejects.saturating_add(1);
    if is_report_id(report_id) {
        coverage.rejected_reports.insert(report_id.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_prefix_leaves_the_next_window_reachable_without_forgetting_earlier_reports() {
        let pending: Vec<_> = (0..65).map(|i| format!("report-{i:02}")).collect();
        let first = next_window(&pending, None);
        assert_eq!(first, pending[..64]);
        let second = next_window(&pending, first.last());
        assert_eq!(second[0], pending[64]);
        assert_eq!(second[1..], pending[..63]);
    }

    #[test]
    fn report_collection_expansion_preserves_fields_and_requires_new_authority() {
        let previous = BTreeMap::from([(Field::Observed, json!("original fact"))]);
        let original_grant = BTreeSet::from([Field::Observed, Field::Repro]);
        let mut expanded = previous.clone();
        expanded.insert(Field::EvidenceIds, json!([]));
        assert!(extends_projection(&previous, &original_grant, &expanded));
        assert!(!extends_projection(&previous, &original_grant, &previous));

        expanded.insert(Field::Repro, json!("previously authorized but absent"));
        assert!(!extends_projection(&previous, &original_grant, &expanded));
        expanded.remove(&Field::Repro);
        expanded.insert(Field::Observed, json!("rewritten fact"));
        assert!(!extends_projection(&previous, &original_grant, &expanded));
    }
}
