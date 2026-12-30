//! Dependency-boundary guardrails for `af-controller`.
//!
//! Enforces `docs/adr/2026-12-04-isolate-telemetry-from-new-crates.md` and
//! `docs/adr/2026-12-28-native-controller-node.md`:
//! - `af-controller` has zero direct or transitive dependency on `af-telemetry`, LLM provider
//!   runners (`af-runner-*`), `af-sandbox`, `af-connector`, or async web/RPC frameworks
//!   (`tokio`, `axum`, `hyper`, `tonic`).
//! - `af-controller` depends directly/transitively on `af-contracts` and `af-redact`.
//! - `crates/afl-*` and `crates/af-connector` do not depend on `af-controller` or `af-telemetry`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

fn load_lock_graph() -> HashMap<String, Vec<String>> {
    let workspace_root = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .expect("workspace root")
                .to_path_buf()
        });
    let lock_text =
        std::fs::read_to_string(workspace_root.join("Cargo.lock")).expect("read Cargo.lock");

    let mut deps_by_pkg: HashMap<String, Vec<String>> = HashMap::new();
    let mut current_name: Option<String> = None;
    let mut in_deps = false;
    for line in lock_text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            current_name = None;
            in_deps = false;
        } else if let Some(rest) = trimmed.strip_prefix("name = \"")
            && let Some(name) = rest.strip_suffix('"')
        {
            current_name = Some(name.to_string());
            deps_by_pkg.entry(name.to_string()).or_default();
        } else if trimmed == "dependencies = [" {
            in_deps = true;
        } else if in_deps && trimmed == "]" {
            in_deps = false;
        } else if in_deps
            && let Some(pkg) = &current_name
            && let Some(dep_quoted) = trimmed.strip_prefix('"')
            && let Some(dep_spec) = dep_quoted.split('"').next()
        {
            let dep_name = dep_spec.split_whitespace().next().unwrap_or(dep_spec);
            deps_by_pkg
                .entry(pkg.clone())
                .or_default()
                .push(dep_name.to_string());
        }
    }
    deps_by_pkg
}

fn transitive_deps(deps_by_pkg: &HashMap<String, Vec<String>>, root: &str) -> HashSet<String> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    if let Some(direct) = deps_by_pkg.get(root) {
        for dep in direct {
            if visited.insert(dep.clone()) {
                queue.push_back(dep.clone());
            }
        }
    }
    while let Some(pkg) = queue.pop_front() {
        if let Some(nexts) = deps_by_pkg.get(&pkg) {
            for next in nexts {
                if visited.insert(next.clone()) {
                    queue.push_back(next.clone());
                }
            }
        }
    }
    visited
}

#[test]
fn af_controller_respects_isolation_and_dependency_boundaries() {
    let deps_by_pkg = load_lock_graph();
    assert!(
        deps_by_pkg.contains_key("af-controller"),
        "expected af-controller package in Cargo.lock"
    );

    let controller_closure = transitive_deps(&deps_by_pkg, "af-controller");

    // 1. Forbidden dependencies: telemetry, LLM runners, sandbox, connector, async web stacks.
    for forbidden in [
        "af-telemetry",
        "af-sandbox",
        "af-connector",
        "tokio",
        "axum",
        "hyper",
        "tonic",
    ] {
        assert!(
            !controller_closure.contains(forbidden),
            "af-controller must not depend on {forbidden}"
        );
    }
    for dep in &controller_closure {
        assert!(
            !dep.starts_with("af-runner-"),
            "af-controller must not depend on provider runner crate {dep}"
        );
    }

    // 2. Required workspace leaves for contracts and redaction.
    assert!(
        controller_closure.contains("af-contracts"),
        "af-controller must depend on af-contracts"
    );
    assert!(
        controller_closure.contains("af-redact"),
        "af-controller must depend on af-redact"
    );

    // 3. Zero reverse dependency from afl-* or af-connector onto af-controller.
    let isolated_crates: Vec<String> = deps_by_pkg
        .keys()
        .filter(|name| name.starts_with("afl-") || name.as_str() == "af-connector")
        .cloned()
        .collect();
    assert!(
        !isolated_crates.is_empty(),
        "expected afl-* and af-connector crates in Cargo.lock"
    );
    for crate_name in &isolated_crates {
        let closure = transitive_deps(&deps_by_pkg, crate_name);
        assert!(
            !closure.contains("af-controller"),
            "{crate_name} must not depend on af-controller"
        );
        assert!(
            !closure.contains("af-telemetry"),
            "{crate_name} must not depend on af-telemetry"
        );
    }
}
