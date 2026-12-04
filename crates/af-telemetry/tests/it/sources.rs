//! ADR-0153 clauses 1 and 2 and ADR-0026 in the source: no crate but `af` links the reader
//! module (`segment::reader`, `index`, `status`, `view`, `ledger`, `accounting`, `turns`,
//! `content_view`, `budget`, `blob::reader`, `blob::collect`), no code that composes a prompt,
//! a Warm Set, Worker Notes or an optimization source reads Telemetry in any form,
//! `af-process` links nothing of Telemetry, and only the historical workspace consumers
//! reach Telemetry. Telemetry's local dependencies are the `af-provider-api` and `af-redact` leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn workspace_cargo(root: &Path) -> Command {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let mut command = Command::new(cargo);
    command.current_dir(root);
    command
}

/// Resolve all features and targets so Cargo exposes patched and renamed dependencies by
/// package identity, even when their declarations have no path. The Cargo environment
/// controls network access to locked dependencies, including those for other targets.
fn workspace_metadata(cargo: &mut Command) -> serde_json::Value {
    let output = cargo
        .args([
            "metadata",
            "--format-version=1",
            "--all-features",
            "--locked",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn workspace_package<'a>(metadata: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    let members = metadata["workspace_members"].as_array().unwrap();
    metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == name && members.contains(&package["id"]))
        .unwrap_or_else(|| panic!("missing workspace package {name}"))
}

fn resolved_dependencies<'a>(
    metadata: &'a serde_json::Value,
    package: &serde_json::Value,
) -> &'a [serde_json::Value] {
    let nodes = metadata["resolve"]["nodes"].as_array().unwrap();
    let node = nodes
        .iter()
        .find(|node| node["id"] == package["id"])
        .unwrap();
    node["dependencies"].as_array().unwrap()
}

fn resolved_local_dependencies<'a>(
    metadata: &'a serde_json::Value,
    package: &serde_json::Value,
) -> BTreeSet<&'a str> {
    let dependencies = resolved_dependencies(metadata, package);
    metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        // Cargo reports a null source for both workspace members and nonmember path packages,
        // including crates.io dependencies that a patch resolved to a path.
        .filter(|dep| dep["source"].is_null() && dependencies.contains(&dep["id"]))
        .map(|dep| dep["id"].as_str().unwrap())
        .collect()
}

fn declared_path_dependencies(package: &serde_json::Value) -> Vec<(&str, &Path)> {
    let mut paths: Vec<_> = package["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|dep| {
            Some((
                dep["name"].as_str().unwrap(),
                Path::new(dep["path"].as_str()?),
            ))
        })
        .collect();
    paths.sort_unstable();
    paths
}

/// Return direct and transitive-only workspace consumers. Follow every resolved edge, including
/// through nonmembers, before projecting onto workspace package names.
fn telemetry_consumers(metadata: &serde_json::Value) -> (BTreeSet<&str>, BTreeSet<&str>) {
    let telemetry = workspace_package(metadata, "af-telemetry")["id"]
        .as_str()
        .unwrap();
    let mut dependents = BTreeMap::<&str, Vec<&str>>::new();
    for node in metadata["resolve"]["nodes"].as_array().unwrap() {
        let id = node["id"].as_str().unwrap();
        for dependency in node["dependencies"].as_array().unwrap() {
            dependents
                .entry(dependency.as_str().unwrap())
                .or_default()
                .push(id);
        }
    }

    let direct = dependents.get(telemetry).map_or(&[][..], Vec::as_slice);
    let mut pending = direct.to_vec();
    let mut reachable = BTreeSet::from([telemetry]);
    while let Some(id) = pending.pop() {
        if reachable.insert(id) {
            pending.extend(dependents.get(id).into_iter().flatten().copied());
        }
    }
    let members = metadata["workspace_members"].as_array().unwrap();
    let mut direct_consumers = BTreeSet::new();
    let mut indirect_consumers = BTreeSet::new();
    for package in metadata["packages"].as_array().unwrap() {
        let id = package["id"].as_str().unwrap();
        if id != telemetry && members.contains(&package["id"]) && reachable.contains(id) {
            let name = package["name"].as_str().unwrap();
            if direct.contains(&id) {
                direct_consumers.insert(name);
            } else {
                indirect_consumers.insert(name);
            }
        }
    }
    (direct_consumers, indirect_consumers)
}

fn rust_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

const READER: [&str; 11] = [
    "segment::reader",
    "index",
    "status",
    "view",
    "ledger",
    "accounting",
    "turns",
    "content_view",
    "budget",
    "blob::reader",
    "blob::collect",
];

/// `text` without its in-file test modules: from a `#[cfg(test)]` marker that a `mod … {` line
/// follows, to that module's closing brace at column 0 (rustfmt's layout; a column-0 `}` inside
/// one of its string literals only ends the cut early, which judges more, never less). A marker
/// on anything else, and an out-of-line `mod tests;`, cuts nothing. The rule is about the code
/// a Worker's input passes through: a test module of one of these files may write Telemetry to
/// exercise the spans of its own file.
fn without_test_modules(text: &str) -> String {
    const MARKER: &str = "#[cfg(test)]";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARKER) {
        out.push_str(&rest[..at]);
        let after = &rest[at + MARKER.len()..];
        let opens_module = after
            .trim_start()
            .lines()
            .next()
            .is_some_and(|line| line.starts_with("mod ") && line.trim_end().ends_with('{'));
        rest = match (opens_module, after.find("\n}\n")) {
            (true, Some(end)) => &after[end + "\n}\n".len()..],
            _ => {
                out.push_str(MARKER);
                after
            }
        };
    }
    out.push_str(rest);
    out
}

/// Whether `text` names the reader module through the `af_telemetry` path.
fn names_reader(text: &str) -> Option<String> {
    for (at, _) in text.match_indices("af_telemetry::") {
        let rest = &text[at + "af_telemetry::".len()..];
        if let Some(group) = rest.strip_prefix('{') {
            let group = &group[..group.find('}').unwrap_or(group.len())];
            for item in group.split(',') {
                let item = item.trim();
                if READER.iter().any(|reader| item.starts_with(reader))
                    || item.starts_with("segment::{")
                    || item.starts_with("blob::{")
                {
                    return Some(item.to_string());
                }
            }
        } else if let Some(reader) = READER.iter().find(|reader| rest.starts_with(*reader)) {
            return Some((*reader).to_string());
        }
    }
    None
}

#[test]
fn only_af_links_the_reader_module_and_af_process_links_nothing() {
    let root = workspace_root().canonicalize().unwrap();
    let crates = root.join("crates");
    for entry in std::fs::read_dir(&crates).unwrap().filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), "af" | "af-telemetry") {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&entry.path(), &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            assert_eq!(
                names_reader(&text),
                None,
                "{} links Telemetry's reader module",
                file.display()
            );
        }
    }
    let process = std::fs::read_to_string(crates.join("af-process/Cargo.toml")).unwrap();
    assert!(
        !process.contains("af-telemetry"),
        "ADR-0026: af-process is a leaf"
    );
    let mut process_sources = Vec::new();
    rust_files(&crates.join("af-process"), &mut process_sources);
    for file in process_sources {
        assert!(
            !std::fs::read_to_string(&file)
                .unwrap()
                .contains("af_telemetry")
        );
    }
    let metadata = workspace_metadata(&mut workspace_cargo(&root));
    let telemetry = workspace_package(&metadata, "af-telemetry");
    let provider_api = workspace_package(&metadata, "af-provider-api");
    let redact = workspace_package(&metadata, "af-redact");
    let extension = workspace_package(&metadata, "af-extension");
    let connector = workspace_package(&metadata, "af-connector");
    let process = workspace_package(&metadata, "af-process");
    assert_eq!(
        resolved_local_dependencies(&metadata, connector),
        BTreeSet::from([extension["id"].as_str().unwrap()]),
        "af-connector's only local dependency is the sealed extension transport"
    );
    assert_eq!(
        resolved_local_dependencies(&metadata, extension),
        BTreeSet::from([
            process["id"].as_str().unwrap(),
            redact["id"].as_str().unwrap()
        ]),
        "the extension transport uses only the process and redaction leaves"
    );
    assert_eq!(
        resolved_local_dependencies(&metadata, telemetry),
        BTreeSet::from([
            provider_api["id"].as_str().unwrap(),
            redact["id"].as_str().unwrap()
        ]),
        "af-telemetry's resolved local dependencies must be the two workspace leaves"
    );
    assert_eq!(
        declared_path_dependencies(telemetry),
        [
            ("af-provider-api", crates.join("af-provider-api").as_path()),
            ("af-redact", crates.join("af-redact").as_path()),
        ],
        "af-telemetry must declare explicit paths to both leaves"
    );
    assert_eq!(
        resolved_local_dependencies(&metadata, provider_api),
        BTreeSet::new(),
        "af-provider-api must have no resolved local dependencies"
    );
    assert_eq!(
        declared_path_dependencies(provider_api),
        [],
        "af-provider-api must declare no path dependencies"
    );
    let declared = redact["dependencies"].as_array().unwrap();
    assert!(
        declared.is_empty(),
        "af-redact declares dependencies: {declared:?}"
    );
    let resolved = resolved_dependencies(&metadata, redact);
    assert!(
        resolved.is_empty(),
        "af-redact resolves dependencies: {resolved:?}"
    );

    let (direct, transitive_only) = telemetry_consumers(&metadata);
    // The exact sets also exclude every afl-* crate and af-connector.
    assert_eq!(
        direct,
        BTreeSet::from([
            "af",
            "af-check",
            "af-runner",
            "af-runner-antigravity",
            "af-runner-claude",
            "af-runner-codex",
            "af-runtime",
            "af-sandbox",
            "af-source-git",
            "af-store",
        ]),
        "direct workspace consumers of af-telemetry at 4c66a994d"
    );
    assert_eq!(
        transitive_only,
        BTreeSet::from([
            "af-pipeline-config",
            "af-project",
            "af-runner-kimi-cli",
            "af-runner-pi",
            "af-scenario",
            "af-source-issue",
        ]),
        "transitive-only workspace consumers of af-telemetry at 4c66a994d"
    );
    assert_eq!(names_reader("use af_telemetry::redact::WITHHELD;"), None);
    assert!(names_reader("use af_telemetry::{redact, index::Index};").is_some());
    assert!(names_reader("af_telemetry::segment::reader::list").is_some());
}

#[test]
fn provider_dependency_guard_detects_patched_workspace_packages() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
resolver = "3"
members = [
    "af-telemetry", "af-provider-api", "af-redact", "af-dependency-guard-fixture",
    "afl-client", "afl-redact-only", "af-connector",
]
exclude = ["outside", "bridge"]

[patch.crates-io]
af-dependency-guard-fixture = { path = "af-dependency-guard-fixture" }
outside = { path = "outside" }
"#,
    )
    .unwrap();
    for (name, dependencies) in [
        (
            "af-telemetry",
            r#"[dependencies]
af-provider-api = { path = "../af-provider-api" }
af-redact = { path = "../af-redact" }

[target.'cfg(target_os = "linux")'.build-dependencies]
renamed = { package = "af-dependency-guard-fixture", version = "1", optional = true }
outside = "1"
"#,
        ),
        (
            "af-provider-api",
            "[dev-dependencies]\naf-dependency-guard-fixture = \"1\"\n",
        ),
        ("af-dependency-guard-fixture", ""),
        ("outside", ""),
        (
            "af-redact",
            "[target.'cfg(target_os = \"linux\")'.dev-dependencies]\noutside = { path = \"../outside\" }\n",
        ),
        (
            "afl-client",
            "[dependencies]\nlogging = { package = \"af-telemetry\", path = \"../af-telemetry\" }\n",
        ),
        (
            "afl-redact-only",
            "[dependencies]\naf-redact = { path = \"../af-redact\" }\n",
        ),
        (
            "af-connector",
            "[target.'cfg(target_os = \"linux\")'.build-dependencies]\nbridge = { path = \"../bridge\", optional = true }\n",
        ),
        (
            "bridge",
            "[dependencies]\naf-telemetry = { path = \"../af-telemetry\" }\n",
        ),
    ] {
        let package = root.join(name);
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::write(package.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname = {name:?}\nversion = \"1.0.0\"\n{dependencies}"),
        )
        .unwrap();
    }
    let lock = workspace_cargo(root)
        .args(["generate-lockfile", "--offline"])
        .output()
        .unwrap();
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );

    let metadata = workspace_metadata(workspace_cargo(root).env("CARGO_NET_OFFLINE", "true"));
    let telemetry = workspace_package(&metadata, "af-telemetry");
    let provider_api = workspace_package(&metadata, "af-provider-api");
    let redact = workspace_package(&metadata, "af-redact");
    let patched = workspace_package(&metadata, "af-dependency-guard-fixture");
    let outside = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "outside")
        .unwrap();
    assert!(
        !metadata["workspace_members"]
            .as_array()
            .unwrap()
            .contains(&outside["id"])
    );
    assert_eq!(
        resolved_local_dependencies(&metadata, telemetry),
        BTreeSet::from([provider_api, redact, patched, outside].map(|p| p["id"].as_str().unwrap()))
    );
    assert_eq!(
        resolved_local_dependencies(&metadata, provider_api),
        BTreeSet::from([patched["id"].as_str().unwrap()])
    );
    assert_eq!(
        declared_path_dependencies(redact),
        [(
            "outside",
            root.canonicalize().unwrap().join("outside").as_path()
        )]
    );
    assert_eq!(
        resolved_dependencies(&metadata, redact),
        std::slice::from_ref(&outside["id"])
    );
    assert_eq!(
        telemetry_consumers(&metadata),
        (
            BTreeSet::from(["afl-client"]),
            BTreeSet::from(["af-connector"])
        )
    );
}

/// The code that composes what a Worker receives, in every crate, `af` included: the Worker
/// request and the model prompt (`af-runner`), every Task host's context, Warm Set and
/// Worker Notes (`af-runtime`'s `task/` and its warm paths, `af-contracts`'s Warm Set), and
/// the self-optimizer's sources and History Capture (`af`, `af-store`, `af-contracts`,
/// `af-pipeline-config`).
const WORKER_INPUT: [&str; 9] = [
    "crates/af-runner/src/task.rs",
    "crates/af-runner/src/task",
    "crates/af-runner/src/model.rs",
    "crates/af-runtime/src/task",
    "crates/af-contracts/src/warm.rs",
    "crates/af-contracts/src/task/optimization.rs",
    "crates/af-store/src/optimization.rs",
    "crates/af-pipeline-config/src/layout.rs",
    "crates/af/src/self_optimizer.rs",
];

/// Design §16 item 2 and ADR-0153 clause 2 in the source: no prompt-composing, Warm Set, Worker
/// Notes or optimization-source code imports Telemetry's reader module — `content_view`, the
/// index, the blob reader or any other — or `af telemetry`'s readers, or names the telemetry
/// directory, its blobs or its registry; the self-optimizer declares no Telemetry source.
#[test]
fn telemetry_content_reaches_no_worker_input() {
    let root = workspace_root();
    let mut files = Vec::new();
    for path in WORKER_INPUT {
        let path = root.join(path);
        if path.is_dir() {
            rust_files(&path, &mut files);
        } else {
            assert!(
                path.is_file(),
                "{} is gone: update the list",
                path.display()
            );
            files.push(path);
        }
    }
    assert!(files.len() > 20, "{files:?}");
    for file in &files {
        let text = without_test_modules(&std::fs::read_to_string(file).unwrap());
        assert_eq!(
            names_reader(&text),
            None,
            "{} reads Telemetry's reader module",
            file.display()
        );
        for needle in [
            "content_view",
            "blob::reader",
            "telemetry::views",
            "telemetry::content",
            "telemetry::harness",
            "telemetry-dirs",
            "v1/blobs",
            "index.sqlite",
            "\"telemetry\")",
        ] {
            assert!(
                !text.contains(needle),
                "{} names `{needle}`: a Worker's input never reads Telemetry",
                file.display()
            );
        }
    }
    // The self-optimizer's declared native sources hold no Telemetry source.
    for sources in [
        root.join(".af/optimization-sources.toml"),
        root.join("crates/af-pipeline-config/src/layout.rs"),
    ] {
        if let Ok(text) = std::fs::read_to_string(&sources) {
            assert!(
                !text.to_lowercase().contains("telemetry"),
                "{} declares a Telemetry source",
                sources.display()
            );
        }
    }
    assert_eq!(
        without_test_modules("a\n#[cfg(test)]\nmod tests {\n    let x = \"telemetry\";\n}\nb\n"),
        "a\nb\n"
    );
    for kept in [
        "a\n#[cfg(test)]\nmod tests;\nb\n",
        "a\n#[cfg(test)]\n#[path = \"x/tests.rs\"]\nmod tests;\nb\n",
        "a\n#[cfg(test)]\nfn helper() {\n}\nb\n",
    ] {
        assert_eq!(without_test_modules(kept), kept);
    }
    assert!(names_reader("use af_telemetry::content_view::context;").is_some());
    assert!(names_reader("use af_telemetry::{content, content_view::Search};").is_some());
    assert_eq!(names_reader("use af_telemetry::content::on_span;"), None);
}

/// Every span name the catalogue in `docs/architecture.md` lists.
fn catalogue() -> std::collections::BTreeSet<String> {
    let text = std::fs::read_to_string(workspace_root().join("docs/architecture.md")).unwrap();
    let section = text
        .split("### Telemetry span catalogue")
        .nth(1)
        .expect("docs/architecture.md has the telemetry span catalogue");
    section
        .lines()
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .filter_map(|line| line.split('|').nth(1))
        .flat_map(|cell| {
            cell.split(',')
                .filter_map(|name| {
                    name.trim()
                        .strip_prefix('`')
                        .and_then(|name| name.strip_suffix('`'))
                        .map(str::to_string)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The `af.*` span names a source emits: the name literal of every `span!(` macro (`info_span!`,
/// `process_span!`), the explicit parent skipped; unit tests included.
fn emitted(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (at, _) in text.match_indices("span!(") {
        let rest = &text[at + "span!(".len()..];
        let Some(open) = rest.find('"') else {
            continue;
        };
        if rest[..open].contains(')') {
            continue;
        }
        let rest = &rest[open + 1..];
        if let Some(close) = rest.find('"') {
            let name = &rest[..close];
            if name.starts_with("af.") {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Design §7.1 (P3): every span name any crate's source emits is a row of the catalogue table
/// in `docs/architecture.md`, so a new span site without its row fails here; and every record
/// kind the crate writes is in the record schema and the store's record list, at its version.
#[test]
fn telemetry_span_catalogue() {
    let catalogue = catalogue();
    let crates = workspace_root().join("crates");
    let mut found = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&crates).unwrap().filter_map(Result::ok) {
        let mut files = Vec::new();
        rust_files(&entry.path().join("src"), &mut files);
        for file in files {
            for name in emitted(&std::fs::read_to_string(&file).unwrap()) {
                found.entry(name).or_insert_with(|| file.clone());
            }
        }
    }
    for phase in [
        "af.run",
        "af.check",
        "af.harness",
        "af.git",
        "af.store.append",
        "af.snapshot.capture",
        "af.measurement.repetition",
    ] {
        assert!(found.contains_key(phase), "{phase} is emitted: {found:?}");
    }
    for (name, file) in &found {
        assert!(
            catalogue.contains(name),
            "{name}, emitted in {}, is not a row of the catalogue in docs/architecture.md",
            file.display()
        );
    }
    // Every record kind the crate writes, at the version it writes, is in the record schema
    // and in the store's record list in `docs/telemetry.md`, and no other version of it is.
    let record = std::fs::read_to_string(crates.join("af-telemetry/src/record.rs")).unwrap();
    let module = record
        .split("pub mod schema {")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .unwrap();
    let kinds: Vec<&str> = module
        .lines()
        .filter_map(|line| line.split('"').nth(1))
        .filter(|kind| kind.starts_with("af/Telemetry"))
        .collect();
    assert_eq!(kinds.len(), 11, "{kinds:?}");
    let schema =
        std::fs::read_to_string(workspace_root().join("schemas/telemetry-record-v1.json")).unwrap();
    let docs = std::fs::read_to_string(workspace_root().join("docs/telemetry.md")).unwrap();
    let store = docs
        .split("- **Segments.**")
        .nth(1)
        .and_then(|rest| rest.split("- **Blobs.**").next())
        .unwrap();
    for kind in &kinds {
        assert!(
            schema.contains(&format!("\"{kind}\"")),
            "{kind} not in the record schema"
        );
        assert!(
            store.contains(&format!("`{kind}`")),
            "{kind} not in docs/telemetry.md"
        );
        let (name, version) = kind.split_once('@').unwrap();
        for other in 1..version.parse::<u32>().unwrap() {
            let stale = format!("{name}@{other}");
            assert!(
                !schema.contains(&format!("\"{stale}\"")),
                "{stale} in the schema"
            );
            assert!(
                !store.contains(&format!("`{stale}`")),
                "{stale} in the docs"
            );
        }
    }
    // The scanner reads the forms the sources use.
    assert_eq!(
        emitted("tracing::info_span!(\n    parent: &self.run,\n    \"af.plan\",\n)"),
        ["af.plan"]
    );
    assert_eq!(
        emitted("af_telemetry::process_span!(\"af.git\", process.command = \"git\")"),
        ["af.git"]
    );
    assert!(emitted("tracing::info_span!(\"other\")").is_empty());
}
