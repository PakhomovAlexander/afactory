//! Dependency-neutral subprocess supervision shared by source capture, Workers, checks,
//! sandboxes and application services. Consumer crates own their domain rules and telemetry.

#[cfg(unix)]
include!("unix.rs");

#[cfg(any(windows, all(unix, test)))]
mod launcher_pipes;
#[cfg(windows)]
pub use launcher_pipes::{LauncherOutput, run_launcher_pipes};
