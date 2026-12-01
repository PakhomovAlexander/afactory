//! Wire and persisted shapes for private Report collection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

macro_rules! schema {
    ($name:ident, $tag:literal) => {
        schema!($name, $tag, V1);
    };
    ($name:ident, $tag:literal, $version:ident) => {
        #[derive(Debug, Clone, Copy, Deserialize, Serialize)]
        pub enum $name {
            #[serde(rename = $tag)]
            $version,
        }
    };
}

schema!(GrantSchema, "af/report-collection-grant@1");
schema!(ExportSchema, "af/report-collection-export@1");
schema!(StoreSchema, "af/report-collection-store@3", V3);
schema!(ResultSchema, "af/report-collection-result@2", V2);
schema!(ReceiptSchema, "af/report-collection-receipt@1");
schema!(ItemSchema, "af/report-knowledge-item@1");

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub schema: GrantSchema,
    pub project_id: String,
    pub destination: PathBuf,
    pub authority_key: String,
    pub scenario_id: String,
    pub report_type: ReportType,
    pub fields: BTreeSet<Field>,
    pub retention_ms: u64,
    pub analysis_budget: usize,
    pub origins: Vec<Origin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ReportType {
    #[serde(rename = "af/BacklogReport@1")]
    BacklogReport,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub producer_key: String,
    pub mount: Option<Mount>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub state_home: PathBuf,
    pub signing_key: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Title,
    Observed,
    Repro,
    EvidenceIds,
}

pub type Projection = BTreeMap<Field, serde_json::Value>;

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub project_id: String,
    pub producer_incarnation: String,
    pub report_id: String,
    pub revision: u64,
    pub report_digest: String,
    pub source_revision: Option<String>,
    pub report_type: ReportType,
}

impl Source {
    pub(super) fn identity(&self) -> (&str, &str, u64) {
        (&self.producer_incarnation, &self.report_id, self.revision)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Export {
    pub schema: ExportSchema,
    pub body: ExportBody,
    pub projection_digest: String,
    pub signature: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExportBody {
    pub destination_id: String,
    pub source: Source,
    pub fields: Projection,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: ReceiptSchema,
    pub body: ReceiptBody,
    pub signature: String,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptBody {
    pub destination_id: String,
    pub source: Source,
    pub projection_digest: String,
    pub sequence: af_contracts::task::usage::DecimalU64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Import {
    pub source: Source,
    pub projection_digest: String,
    pub accepted_unix_ms: u64,
    pub authorized_fields: BTreeSet<Field>,
    pub fields: Option<Projection>,
    pub receipt: Receipt,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub cursor: u64,
    pub last_contact_unix_ms: Option<u64>,
    pub rejects: u64,
    pub last_attempted: Option<String>,
    pub rejected_reports: BTreeSet<String>,
    pub lag: Option<usize>,
    pub pending: bool,
}

impl Default for Coverage {
    fn default() -> Self {
        Self {
            cursor: 0,
            last_contact_unix_ms: None,
            rejects: 0,
            last_attempted: None,
            rejected_reports: BTreeSet::new(),
            lag: None,
            pending: true,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Frozen {
    pub batch_id: String,
    pub cutoff: u64,
    pub grant_id: String,
    pub analysis_budget: usize,
    pub members: Vec<u64>,
    pub policy: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Revision {
    pub split: BTreeSet<u64>,
    pub groups: Option<Vec<Vec<u64>>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Batch {
    pub frozen: Frozen,
    pub revisions: BTreeMap<String, Revision>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    pub schema: StoreSchema,
    pub destination_id: String,
    pub imports: Vec<Import>,
    pub coverage: BTreeMap<String, Coverage>,
    pub batches: BTreeMap<String, Batch>,
    pub runs: BTreeMap<String, CollectionRun>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CollectionRun {
    pub windows: BTreeMap<String, Vec<String>>,
    pub evidence: Option<String>,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub schema: ItemSchema,
    pub item_id: String,
    pub revision_id: String,
    pub batch_id: String,
    pub analysis_policy: String,
    pub analysis_revision: String,
    pub members: Vec<u64>,
    pub sources: Vec<Observation>,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub sequence: u64,
    pub source: Source,
    pub fields: Projection,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
pub struct Analysis {
    pub batch_id: String,
    pub revision: String,
    pub disputed: BTreeSet<u64>,
    pub items: Vec<Item>,
    pub paid_inference_calls: u64,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResultView {
    pub schema: ResultSchema,
    pub project_id: String,
    pub destination_id: String,
    pub grant_id: String,
    pub scenario_id: String,
    pub scenario_run_id: Option<String>,
    pub report_type: ReportType,
    pub fields: BTreeSet<Field>,
    pub retention_ms: u64,
    pub analysis_budget: usize,
    pub coverage: BTreeMap<String, Coverage>,
    pub ledger: Vec<Observation>,
    pub batches: Vec<Frozen>,
    pub analyses: Vec<Analysis>,
}
