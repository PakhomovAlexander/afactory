//! Current public Provider and Task identities shared with Python tools.
//!
//! Cargo derives wire identities, filenames and resource IDs from
//! `scripts/performance/perflab/af_wire_versions.tsv`. The generated
//! [`include_current_schema!`](crate::include_current_schema) macro embeds the file in
//! callers that need its contents. Release preflight checks the selected files.

include!(concat!(env!("OUT_DIR"), "/schema_versions.rs"));
