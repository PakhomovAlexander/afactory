//! One integration-test binary for this crate. Every subject file is a module here, so
//! the crate links its test dependencies once instead of once per file (ADR-0124).
//! Add a new subject as `tests/it/<subject>.rs` plus a `mod` line below.

// Shared fixtures, declared once for every subject module.
mod support;

mod code_policy_schema;
mod optimization_producers;
mod remote_checks;
mod task_implementation;
mod task_review_execute_checks;
mod task_runtime;
mod telemetry_processes;

fn fixture_provider_catalog() -> af_runner::provider::ProviderCatalogView {
    let codex = af_runner::provider::CODEX_AUTHORITY;
    af_runner::provider::ProviderCatalogView::new([
        codex,
        af_runner::provider::ProviderAuthorityDescriptor {
            id: "fixture",
            capabilities: af_runner::provider::ProviderCapabilities {
                requires_strict_schema_preflight: false,
                ..codex.capabilities
            },
            ..codex
        },
    ])
    .unwrap()
}

fn fixture_task_engine(cas: &af_store::Cas, binary_digest: &str) -> String {
    cas.put_json(&serde_json::json!({
        "schema": af_graph::task::TASK_ENGINE_SCHEMA_V5,
        "graph": af_graph::task::COMPILED_TASK_SCHEMA_V7,
        "version": env!("CARGO_PKG_VERSION"),
        "binary_digest": binary_digest,
    }))
    .unwrap()
}
