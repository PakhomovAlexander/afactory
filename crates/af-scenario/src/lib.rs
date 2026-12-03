//! Durable Scenario orchestration and Ant admission, independent of the CLI.
//!
//! Machine locations and native Task operations are supplied explicitly through [`Host`].
//! The domain retains pinned authority checks and bounded external adapter dispatch; a host
//! supplies no additional publication authority.
pub mod adapter;
pub mod checks;
pub mod ci_diagnosis;
pub mod contract;
pub mod driver;
pub mod host;
pub mod implementation;
pub mod nightly;
pub mod performance;
pub mod presentation;
pub mod report_collection;
pub mod retention;
pub mod roadmap;
pub mod runtime;
pub mod schedule;
pub mod source;
pub mod state;
pub mod store;
pub mod task_output;
pub mod template;
pub mod workspace;
pub use host::Host;

#[cfg(all(test, feature = "scenario-tests"))]
mod admission_tests;
#[cfg(all(test, feature = "scenario-tests"))]
mod interval_tests;
#[cfg(all(test, feature = "scenario-tests"))]
mod tests;

#[cfg(all(test, feature = "scenario-tests"))]
use {
    contract::*, schedule::*, state::*, std::collections::BTreeMap, std::path::PathBuf,
    store::Store,
};

pub mod task_outcome;
