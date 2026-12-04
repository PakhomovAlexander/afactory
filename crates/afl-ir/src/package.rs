//! Offline package resolution shared by source compilation and Pin admission.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs::File,
    io,
    path::Path,
};

use afl_lang::ast::{DeclarationKind, HeaderKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Compilation, Diagnostics, OwnerGroups, catalog, compile_resolved, digest};

mod descriptor;
mod target;
use descriptor::{Directory, Relative};
use target::Target;

const LOCK: &str = "afl.lock";
const LOCK_SCHEMA: &str = "afl-lock/1";

/// Select whether to build a new lock, check a source file, or verify a Pin's lock identity.
pub enum LockMode<'a> {
    Generate,
    Check,
    Pinned(&'a str),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    path: String,
    digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: String,
    package: String,
    #[serde(default)]
    imports: Vec<String>,
    #[serde(default)]
    artifacts: Vec<Artifact>,
    #[serde(default)]
    targets: Vec<Target>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    selector: String,
    path: Option<String>,
    source_digest: String,
    dependencies: BTreeSet<String>,
    artifacts: Vec<Artifact>,
    targets: Vec<Target>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Closure {
    source_digest: String,
    imports: BTreeMap<String, String>,
    packages: Vec<Package>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    schema: String,
    closure: Closure,
    closure_digest: String,
}

impl Lock {
    fn new(closure: Closure) -> Self {
        let encoded = serde_json::to_string(&closure).expect("closure serializes");
        let closure_digest = digest(format!("{LOCK_SCHEMA}\n{encoded}").as_bytes());
        Self {
            schema: LOCK_SCHEMA.into(),
            closure,
            closure_digest,
        }
    }
}

type Result<T> = std::result::Result<T, LoadError>;

#[derive(Debug)]
pub enum LoadError {
    Source(io::Error),
    Package(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(error) => write!(f, "cannot read AFL source: {error}"),
            Self::Package(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LoadError {}

fn package_error(message: impl Into<String>) -> LoadError {
    LoadError::Package(message.into())
}

pub struct LoadedSource {
    source: String,
    resolved_imports: BTreeMap<String, String>,
    lock: Lock,
}

impl LoadedSource {
    pub fn compile(
        &self,
        file: &str,
        owners: Option<&OwnerGroups>,
    ) -> std::result::Result<Compilation, Diagnostics> {
        compile_resolved(file, &self.source, owners, &self.resolved_imports)
    }

    /// Check a provided integer against the workflow's declared policy bound.
    pub fn check_policy_integer(&self, key: &str, value: i64) -> std::result::Result<(), String> {
        let Ok(program) = afl_lang::parse(&self.source) else {
            // A malformed source is reported by the compiler.
            return Ok(());
        };
        for declaration in program.declarations {
            let DeclarationKind::Workflow { body, .. } = declaration.kind else {
                continue;
            };
            for header in body.headers {
                let HeaderKind::Policy(fields) = header.kind else {
                    continue;
                };
                for field in fields.iter().filter(|field| field.kind.name.kind == key) {
                    if let Ok(Some((min, max))) = crate::compiler::type_range(&field.kind.ty)
                        && !(min..=max).contains(&value)
                    {
                        return Err(format!("policy.{key} must be in {min}..={max}"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn lock_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(&self.lock).expect("lock serializes");
        bytes.push(b'\n');
        bytes
    }

    pub fn closure_digest(&self) -> &str {
        &self.lock.closure_digest
    }
}

/// Load the exact source and package bytes from the directory that contains the workflow.
/// Owner trust is supplied separately to compilation by an authenticated caller.
pub fn load(file: &Path, mode: LockMode<'_>) -> Result<LoadedSource> {
    let (root, name) = descriptor::entry(file).map_err(LoadError::Source)?;
    let source = root.text(&name).map_err(LoadError::Source)?;
    let loaded = resolve(Some(&root), source, matches!(mode, LockMode::Generate))?;
    if !matches!(mode, LockMode::Generate) {
        let lock_path = Relative::name(LOCK);
        let required = !loaded.resolved_imports.is_empty() || matches!(mode, LockMode::Pinned(_));
        match root.text(&lock_path) {
            Ok(bytes) => {
                let lock: Lock = serde_json::from_str(&bytes)
                    .map_err(|error| package_error(format!("invalid {LOCK}: {error}")))?;
                // Compare the reserialized closed shape as well as its digest.
                let document: serde_json::Value = serde_json::from_str(&bytes)
                    .map_err(|error| package_error(format!("invalid {LOCK}: {error}")))?;
                if document != serde_json::to_value(&lock).expect("lock serializes")
                    || lock != loaded.lock
                    || matches!(mode, LockMode::Pinned(expected) if expected != lock.closure_digest)
                {
                    return Err(package_error(format!(
                        "{LOCK} does not match the resolved closure"
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !required => {}
            Err(error) => return Err(package_error(format!("cannot read {LOCK}: {error}"))),
        }
    }
    Ok(loaded)
}

/// Resolve an embedded source independently of its original directory or lock.
/// The IR's directory anchors local package paths. The declared closure binds
/// the exact source and package bytes resolved at that destination.
pub fn load_embedded(file: &Path, source: String, expected: &str) -> Result<LoadedSource> {
    digest_hex(expected)?;
    let (root, _) = descriptor::entry(file).map_err(LoadError::Source)?;
    let loaded = resolve(Some(&root), source, false)?;
    if loaded.closure_digest() != expected {
        return Err(package_error(
            "IR package closure digest does not match the resolved closure",
        ));
    }
    Ok(loaded)
}

/// Resolve the shipped quickstart before scaffold files exist.
pub fn starter_lock(source: &str) -> Result<Vec<u8>> {
    Ok(resolve(None, source.into(), true)?.lock_bytes())
}

fn resolve(root: Option<&Directory>, source: String, generating: bool) -> Result<LoadedSource> {
    let mut resolver = Resolver {
        root,
        packages: BTreeMap::new(),
        paths: BTreeMap::new(),
        visiting: BTreeSet::new(),
    };
    // Identity lowering uses the embedded compiler catalog, including implicit agent
    // calls and domain types in operation signatures, even without explicit imports.
    for selector in catalog::PACKAGES {
        resolver.builtin(selector);
    }
    let mut imports = BTreeMap::new();
    let mut resolved_imports = BTreeMap::new();
    match afl_lang::parse(&source) {
        Ok(program) => {
            for decl in program.declarations {
                let DeclarationKind::Import { specifier, .. } = decl.kind else {
                    continue;
                };
                let spec: String = serde_json::from_str(specifier.kind)
                    .map_err(|error| package_error(format!("invalid import: {error}")))?;
                if spec.starts_with("./") {
                    let selector = resolver.local(&Relative::import(&spec)?)?;
                    imports.insert(spec.clone(), selector.clone());
                    resolved_imports.insert(spec, selector);
                } else if spec.starts_with("@ext/") {
                    let selector = resolver.by_selector(&spec)?;
                    imports.insert(spec.clone(), selector.clone());
                    resolved_imports.insert(spec, selector);
                } else if catalog::known_package(&spec) {
                    resolver.builtin(&spec);
                    imports.insert(spec.clone(), spec);
                } else if generating {
                    return Err(package_error(format!("unknown package selector `{spec}`")));
                }
                // Built-in static diagnostics are owned by the compiler in Check mode.
            }
        }
        Err(error) if generating => return Err(package_error(error.message)),
        Err(_) => {}
    }
    let lock = Lock::new(Closure {
        source_digest: digest(source.as_bytes()),
        imports,
        packages: resolver.packages.into_values().collect(),
    });
    Ok(LoadedSource {
        source,
        resolved_imports,
        lock,
    })
}

struct Resolver<'a> {
    root: Option<&'a Directory>,
    packages: BTreeMap<String, Package>,
    paths: BTreeMap<Relative, String>,
    visiting: BTreeSet<Relative>,
}

impl Resolver<'_> {
    fn builtin(&mut self, selector: &str) {
        self.packages
            .entry(selector.into())
            .or_insert_with(|| Package {
                selector: selector.into(),
                path: None,
                source_digest: digest(
                    format!(
                        "{selector}\n{}\n{}",
                        include_str!("catalog.rs"),
                        include_str!("steps.rs")
                    )
                    .as_bytes(),
                ),
                dependencies: BTreeSet::new(),
                artifacts: Vec::new(),
                targets: Vec::new(),
            });
    }

    fn by_selector(&mut self, selector: &str) -> Result<String> {
        let (name, version) = local_selector(selector)
            .ok_or_else(|| package_error(format!("invalid package selector `{selector}`")))?;
        let path = Relative::parse(&format!("packages/{name}/{version}/afl-package.toml"))?;
        let actual = self.local(&path)?;
        if actual != selector {
            return Err(package_error(format!(
                "package {path} declares `{actual}`, expected `{selector}`"
            )));
        }
        Ok(actual)
    }

    fn local(&mut self, path: &Relative) -> Result<String> {
        if let Some(selector) = self.paths.get(path) {
            return Ok(selector.clone());
        }
        if self.visiting.len() == 64 || !self.visiting.insert(path.clone()) {
            return Err(package_error(format!(
                "cyclic or too deep package imports at {path}"
            )));
        }

        let root = self
            .root
            .ok_or_else(|| package_error("a starter cannot import local packages"))?;
        let text = root
            .text(path)
            .map_err(|error| package_error(format!("cannot read package {path}: {error}")))?;
        let manifest: Manifest = toml::from_str(&text)
            .map_err(|error| package_error(format!("invalid package {path}: {error}")))?;
        let selector = manifest.package;
        if manifest.schema != "afl-package/1" || local_selector(&selector).is_none() {
            return Err(package_error(format!(
                "invalid schema or local selector in {path}"
            )));
        }

        let mut dependencies = BTreeSet::new();
        for spec in manifest.imports {
            let dependency = if spec.starts_with("./") {
                self.local(&path.sibling(&Relative::import(&spec)?))?
            } else if spec.starts_with("@ext/") {
                self.by_selector(&spec)?
            } else if catalog::known_package(&spec) {
                self.builtin(&spec);
                spec
            } else {
                return Err(package_error(format!(
                    "unknown package selector `{spec}` in {path}"
                )));
            };
            if !dependencies.insert(dependency) {
                return Err(package_error(format!("duplicate dependency in {path}")));
            }
        }

        let mut artifacts = BTreeMap::new();
        for artifact in manifest.artifacts {
            let relative = Relative::parse(&artifact.path)?;
            verify(root, &path.sibling(&relative), &artifact.digest)?;
            if artifacts.insert(artifact.path, artifact.digest).is_some() {
                return Err(package_error(format!("duplicate artifact in {path}")));
            }
        }
        let mut targets = BTreeMap::new();
        for target in manifest.targets {
            let key = target.key()?;
            for expected in target.cas_digests() {
                let hex = digest_hex(expected)?;
                let artifact_path = format!("cas/{hex}");
                match artifacts.entry(artifact_path) {
                    Entry::Vacant(entry) => {
                        verify(
                            root,
                            &path.sibling(&Relative::parse(entry.key())?),
                            expected,
                        )?;
                        entry.insert(expected.into());
                    }
                    Entry::Occupied(entry) if entry.get() != expected => {
                        return Err(package_error(format!("inconsistent CAS digest in {path}")));
                    }
                    Entry::Occupied(_) => {}
                }
            }
            if targets.insert(key, target).is_some() {
                return Err(package_error(format!(
                    "duplicate extension target in {path}"
                )));
            }
        }

        let entry = Package {
            selector: selector.clone(),
            path: Some(path.to_string()),
            source_digest: digest(text.as_bytes()),
            dependencies,
            artifacts: artifacts
                .into_iter()
                .map(|(path, digest)| Artifact { path, digest })
                .collect(),
            targets: targets.into_values().collect(),
        };
        if self.packages.insert(selector.clone(), entry).is_some() {
            return Err(package_error(format!(
                "multiple package paths for `{selector}`"
            )));
        }
        self.visiting.remove(path);
        self.paths.insert(path.clone(), selector.clone());
        Ok(selector)
    }
}

fn verify(root: &Directory, path: &Relative, expected: &str) -> Result<()> {
    digest_hex(expected)?;
    let actual = (|| -> io::Result<String> {
        let mut bytes: File = root.file(path)?;
        let mut hash = Sha256::new();
        io::copy(&mut bytes, &mut hash)?;
        Ok(format!("sha256:{:x}", hash.finalize()))
    })()
    .map_err(|error| package_error(format!("cannot read artifact {path}: {error}")))?;
    if actual != expected {
        return Err(package_error(format!("artifact digest mismatch at {path}")));
    }
    Ok(())
}

fn local_selector(selector: &str) -> Option<(&str, &str)> {
    let (name, version) = selector.strip_prefix("@ext/")?.split_once('@')?;
    (name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
        && version
            .parse::<u32>()
            .is_ok_and(|v| v > 0 && v.to_string() == version))
    .then_some((name, version))
}

fn digest_hex(digest: &str) -> Result<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or_else(|| package_error(format!("invalid SHA-256 digest `{digest}`")))
}
