//! Single-host AFL engine components.

pub mod storage;

pub mod approval;
pub mod cluster;
pub mod execution_receipt;
pub mod migration;
pub mod pool;
mod pool_worker;
pub mod publication;

pub mod reducer;
pub mod subrun;

#[cfg(test)]
extern crate self as afl_engine;

#[cfg(test)]
#[path = "../tests/approval/fixture.rs"]
mod approval_fixture;

// Run the signed execution regressions with access to the private local owner.
#[cfg(test)]
#[path = "../tests/approval/execution.rs"]
mod approval_execution;
