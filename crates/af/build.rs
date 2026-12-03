//! Build metadata for `af --version --json` and `af self`: the target triple, the git commit, and
//! the release and nightly public keys. No build date — identical inputs must give identical binaries.

use std::{path::Path, process::Command};

#[cfg(not(test))]
fn main() {
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".into());
    println!("cargo:rustc-env=AF_TARGET={target}");
    emit_git_metadata(Path::new("."), |line| println!("{line}"));

    // The minisign public key the release job signs `SHA256SUMS` with (`keys/release.pub`). A
    // build without the file carries no key and verifies checksums only; the release workflow
    // refuses to publish such a build.
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let manifest = Path::new(&manifest_dir);
    let root = manifest
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    build_cli_records(root, &out).expect("project DevRec CLI records");
    let keys = manifest.join("keys");
    println!(
        "cargo:rustc-env=AF_RELEASE_KEY={}",
        public_key(&keys.join("release.pub"))
    );
    // The separate key the nightly build signs a nightly's `SHA256SUMS` with
    // (`keys/nightly.pub`, ADR-0267). A build without the file carries none and refuses the
    // nightly channel.
    println!(
        "cargo:rustc-env=AF_NIGHTLY_KEY={}",
        public_key(&keys.join("nightly.pub"))
    );
    println!("cargo:rerun-if-changed=keys");
    println!("cargo:rerun-if-changed=build.rs");
}

/// Emit commit identity and watches from the protected Cargo build script.
pub fn emit_git_metadata(checkout: &Path, mut emit: impl FnMut(String)) {
    let commit = git_text(checkout, &["rev-parse", "--short=12", "HEAD"])
        .unwrap_or_else(|| "unknown".into());
    emit(format!("cargo:rustc-env=AF_GIT_COMMIT={commit}"));

    // A worktree's .git is a file, not a directory. Watching a nonexistent .git/HEAD
    // makes every Cargo invocation dirty. Resolve the actual metadata paths through Git.
    // Also watch the branch ref: committing normally changes that file, not HEAD itself.
    watch_git_path(checkout, "HEAD", &mut emit);
    if let Some(branch) = git_text(checkout, &["symbolic-ref", "-q", "HEAD"])
        && !watch_git_path(checkout, &branch, &mut emit)
    {
        watch_git_path(checkout, "packed-refs", &mut emit);
    }
}

fn git_text(checkout: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .current_dir(checkout)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn watch_git_path(checkout: &Path, name: &str, emit: &mut impl FnMut(String)) -> bool {
    if let Some(path) = git_text(
        checkout,
        &["rev-parse", "--path-format=absolute", "--git-path", name],
    ) {
        // Packed refs can become loose and missing packed-refs can be created. Watch an
        // existing ancestor in that case, so creation invalidates metadata without a
        // permanently missing input that forces every subsequent invocation to rebuild.
        let mut path = Path::new(&path);
        let exact = path.exists();
        while !path.exists() {
            let Some(parent) = path.parent() else {
                return false;
            };
            path = parent;
        }
        emit(format!("cargo:rerun-if-changed={}", path.display()));
        return exact;
    }
    false
}

/// The key line of a minisign `.pub` file, empty when the file is absent.
#[cfg(not(test))]
fn public_key(file: &Path) -> String {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with("untrusted comment:"))
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// DevRec owns record validation. AF projects the active shipped schemas and CLI topics.
pub fn build_cli_records(root: &Path, output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write;
    use std::fs;

    let record_root = root.canonicalize()?.join(".config/devrec");
    println!("cargo:rerun-if-changed={}", record_root.display());
    let store = devrec::store::Store::open(&record_root)?;
    let records = devrec::release::current(&store)?;
    if !record_root.join(".devrec/fragments").is_dir()
        && !record_root.join(".devrec/baseline.json").is_file()
    {
        return Err("missing DevRec baseline and fragments".into());
    }
    if store.read(".devrec/config.json")?.is_some() {
        return Err("AF record source contains unsupported DevRec state: config.json".into());
    }
    let mut replaced = BTreeSet::new();
    for record in records.values() {
        for earlier in record.revises.iter().chain(&record.supersedes) {
            if record.metadata != records[earlier].metadata {
                return Err(format!("{} changes the AF record family or key", record.id).into());
            }
            replaced.insert(earlier);
        }
    }
    let mut active = BTreeMap::new();
    for (id, record) in &records {
        if record.metadata.len() != 2 {
            return Err(format!("{id}: missing AF record family or key").into());
        }
        let family = record
            .metadata
            .get("family")
            .filter(|s| !s.is_empty())
            .ok_or("missing family")?;
        let key = record
            .metadata
            .get("key")
            .filter(|s| !s.is_empty())
            .ok_or("missing key")?;
        if !record.retired
            && !replaced.contains(id)
            && active
                .insert((family.as_str(), key.as_str()), record)
                .is_some()
        {
            return Err(format!(
                "{family}/{key}: competing AF records require an explicit successor"
            )
            .into());
        }
    }

    const VERSIONS: &str = "scripts/performance/perflab/af_wire_versions.tsv";
    println!("cargo:rerun-if-changed={}", root.join(VERSIONS).display());
    let inventory = fs::read_to_string(root.join(VERSIONS))?;
    let mut schemas = BTreeMap::new();
    let mut shipped = BTreeMap::new();
    for ((family, key), record) in &active {
        if *family != "shipped-schema" {
            continue;
        }
        let data: serde_json::Value = serde_json::from_str(&record.body)?;
        let name = if data["current"] == true && data.as_object().is_some_and(|v| v.len() == 1) {
            let id = inventory
                .lines()
                .find_map(|row| {
                    let mut fields = row.split('\t');
                    fields.next()?;
                    (fields.next()? == *key && fields.next()? == "schema")
                        .then(|| fields.next())
                        .flatten()
                })
                .ok_or_else(|| format!("{key}: no current schema identity"))?;
            let (_, version) = id
                .rsplit_once(['@', '/'])
                .ok_or("invalid current schema identity")?;
            format!("{key}-v{version}.json")
        } else if let Some(path) = data["path"]
            .as_str()
            .filter(|_| data.as_object().is_some_and(|v| v.len() == 1))
        {
            path.to_owned()
        } else {
            return Err(format!("{key}: expected one shipped schema selection").into());
        };
        let version = name
            .strip_prefix(&format!("{key}-v"))
            .and_then(|s| s.strip_suffix(".json"))
            .filter(|s| s.parse::<u32>().is_ok_and(|n| n > 0 && n.to_string() == *s))
            .ok_or_else(|| format!("{key}: invalid schema filename {name}"))?;
        let path = root.join("schemas").join(&name);
        println!("cargo:rerun-if-changed={}", path.display());
        let schema: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        let id = schema
            .pointer("/properties/schema/const")
            .or_else(|| schema.pointer("/$defs/run/properties/properties/properties/schema/const"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("{name}: no document identity"))?;
        if id != format!("af/{key}@{version}") && id != format!("af.{key}/{version}") {
            return Err(format!("{name}: foreign document ID {id}").into());
        }
        schemas.insert(*key, (id.to_owned(), name.clone()));
        shipped.insert(id.to_owned(), name);
    }
    if shipped.is_empty() {
        return Err("no shipped schema records".into());
    }
    let mut rust = String::from("pub(crate) const SCHEMAS: &[(&str, &str, &str)] = &[\n");
    for (id, name) in shipped {
        writeln!(
            rust,
            "    ({id:?}, {name:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../schemas/\", {name:?}))),"
        )?;
    }
    rust.push_str("];\n");
    fs::write(output.join("shipped_schemas.rs"), rust)?;

    let mut topics = BTreeMap::new();
    for ((family, key), record) in active {
        if family != "cli-topic" {
            continue;
        }
        let data: serde_json::Value = serde_json::from_str(&record.body)?;
        if data.as_object().is_none_or(|object| object.len() != 3) {
            return Err(
                format!("{key}: expected order, description and one CLI page source").into(),
            );
        }
        let order = data["order"]
            .as_u64()
            .ok_or("topic order must be an integer")?;
        let description = data["description"]
            .as_str()
            .ok_or("topic description must be text")?;
        let page = if let Some(text) = data["text"].as_str() {
            format!("{text:?}")
        } else if let Some(file) = data["file"]
            .as_str()
            .filter(|p| devrec::core::valid_relative_path(p))
        {
            let path = root.join(file);
            println!("cargo:rerun-if-changed={}", path.display());
            let template = fs::read_to_string(path)?;
            let mut body = String::new();
            let mut rest = template.as_str();
            while let Some((prefix, marker)) = rest.split_once("{{") {
                body.push_str(prefix);
                let (reference, tail) = marker
                    .split_once("}}")
                    .ok_or("unclosed CLI topic reference")?;
                let (field, name) = reference
                    .split_once(':')
                    .ok_or("invalid CLI topic reference")?;
                let (id, file) = schemas
                    .get(name)
                    .ok_or_else(|| format!("CLI topic references unshipped schema {name}"))?;
                match field {
                    "id" => body.push_str(id),
                    "file" => write!(body, "schemas/{file}")?,
                    _ => return Err(format!("unknown CLI topic reference {field}").into()),
                }
                rest = tail;
            }
            body.push_str(rest);
            // In the standalone guide these links lead to schema discovery instructions.
            // In CLI help they show the precise wire ID shipped by this executable.
            if file.ends_with(".md") {
                let mut rendered = String::new();
                let mut rest = body.as_str();
                while let Some((link, tail)) = rest.split_once("`](#shipped-schema-ids)") {
                    let (prefix, name) = link
                        .rsplit_once("[`")
                        .ok_or("invalid Markdown schema link")?;
                    let (id, _) = schemas
                        .get(name)
                        .ok_or_else(|| format!("CLI topic references unshipped schema {name}"))?;
                    write!(rendered, "{prefix}`{id}`")?;
                    rest = tail;
                }
                rendered.push_str(rest);
                body = rendered;

                // Keep runnable JSON in the standalone guide and use the
                // selected wire ID in the marked example in compiled help.
                let mut rendered = String::new();
                let mut rest = body.as_str();
                while let Some((prefix, example)) = rest.split_once("<!-- af-schema:") {
                    let (name, example) = example
                        .split_once(" -->\n\n```json\n{\n  \"schema\": \"")
                        .ok_or("invalid Markdown JSON schema example")?;
                    let (_, tail) = example
                        .split_once('"')
                        .ok_or("unclosed Markdown JSON schema ID")?;
                    let (id, _) = schemas
                        .get(name)
                        .ok_or_else(|| format!("CLI topic references unshipped schema {name}"))?;
                    write!(rendered, "{prefix}```json\n{{\n  \"schema\": \"{id}\"")?;
                    rest = tail;
                }
                rendered.push_str(rest);
                body = rendered;
            }
            format!("{body:?}")
        } else if let Some(name) = data["constant"].as_str().filter(|name| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
        }) {
            name.to_owned()
        } else {
            return Err(format!("{key}: invalid CLI page source").into());
        };
        topics.insert(
            (order, key),
            format!("    ({key:?}, {description:?}, {page}),\n"),
        );
    }
    if topics.is_empty() {
        return Err("no CLI topic records".into());
    }
    let mut rust = String::from("pub(crate) const TOPICS: &[(&str, &str, &str)] = &[\n");
    for row in topics.values() {
        rust.push_str(row);
    }
    rust.push_str("];\n");
    fs::write(output.join("topics.rs"), rust)?;
    Ok(())
}
