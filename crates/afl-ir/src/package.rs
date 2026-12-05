//! Offline package resolution shared by source compilation and Pin admission.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    fs::File,
    io,
=======
    io::{self, Read},
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    path::Path,
};

use afl_lang::ast::{DeclarationKind, HeaderKind};
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
use base64::{Engine, engine::general_purpose::STANDARD};
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Compilation, Diagnostics, OwnerGroups, catalog, compile_resolved, digest};

mod descriptor;
mod target;
use descriptor::{Directory, Relative};
use target::Target;

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
const MAX_PACKAGE_BYTES: usize = 32 * 1024 * 1024;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
const LOCK: &str = "afl.lock";
const LOCK_SCHEMA: &str = "afl-lock/1";

/// Select whether to build a new lock, check a source file, or verify a Pin's lock identity.
pub enum LockMode<'a> {
    Generate,
    Check,
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    Require,
    Pinned(&'a str),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
=======
    Compile,
    Pinned(&'a str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
=======
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
#[serde(deny_unknown_fields)]
struct Package {
    selector: String,
    path: Option<String>,
    source_digest: String,
    dependencies: BTreeSet<String>,
    artifacts: Vec<Artifact>,
    targets: Vec<Target>,
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Closure {
=======
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Closure {
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
pub(crate) fn check_standard_policy_integer(
    key: &str,
    value: i64,
) -> std::result::Result<(), String> {
    let max = match key {
        "max_dev_rounds" => 3,
        "max_research_experiments" => 6,
        _ => return Ok(()),
    };
    if !(1..=max).contains(&value) {
        return Err(format!("policy.{key} must be in 1..={max}"));
    }
    Ok(())
}

=======
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
pub struct LoadedSource {
    source: String,
    resolved_imports: BTreeMap<String, String>,
    lock: Lock,
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
    package_files: BTreeMap<String, String>,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

impl LoadedSource {
    pub fn compile(
        &self,
        file: &str,
        owners: Option<&OwnerGroups>,
    ) -> std::result::Result<Compilation, Diagnostics> {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        compile_resolved(file, &self.source, owners, &self.resolved_imports)
    }

    /// Check a provided integer against the workflow's declared policy bound.
    pub fn check_policy_integer(&self, key: &str, value: i64) -> std::result::Result<(), String> {
        check_standard_policy_integer(key, value)?;
=======
        compile_resolved(file, &self.source, owners, &self.resolved_imports, None)
    }

    pub fn compile_with_trust(
        &self,
        file: &str,
        trust: &crate::trust::VerifiedTrust,
    ) -> std::result::Result<Compilation, Diagnostics> {
        compile_resolved(
            file,
            &self.source,
            Some(trust.owners()),
            &self.resolved_imports,
            Some(trust),
        )
    }

    /// Check a simulation integer when its workflow declares a bound for the key.
    pub fn check_policy_integer(&self, key: &str, value: i64) -> std::result::Result<(), String> {
        self.check_integer(key, value, false)
    }

    /// Check a standalone policy key, which must name a declared bounded integer.
    pub fn check_declared_policy_integer(
        &self,
        key: &str,
        value: i64,
    ) -> std::result::Result<(), String> {
        self.check_integer(key, value, true)
    }

    fn check_integer(
        &self,
        key: &str,
        value: i64,
        require_declaration: bool,
    ) -> std::result::Result<(), String> {
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        let Ok(program) = afl_lang::parse(&self.source) else {
            // A malformed source is reported by the compiler.
            return Ok(());
        };
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
        let mut bounded = false;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        for declaration in program.declarations {
            let DeclarationKind::Workflow { body, .. } = declaration.kind else {
                continue;
            };
            for header in body.headers {
                let HeaderKind::Policy(fields) = header.kind else {
                    continue;
                };
                for field in fields.iter().filter(|field| field.kind.name.kind == key) {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
                    if let Ok(Some((min, max))) = crate::compiler::type_range(&field.kind.ty)
                        && !(min..=max).contains(&value)
                    {
                        return Err(format!("policy.{key} must be in {min}..={max}"));
=======
                    if let Ok(Some((min, max))) = crate::compiler::type_range(&field.kind.ty) {
                        bounded = true;
                        if !(min..=max).contains(&value) {
                            return Err(format!("policy.{key} must be in {min}..={max}"));
                        }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
                    }
                }
            }
        }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        Ok(())
    }

    pub fn source_digest(&self) -> String {
        crate::source_digest(&self.source)
=======
        if require_declaration && !bounded {
            return Err(format!(
                "unknown field `{key}`: policy integers require a bounded workflow declaration"
            ));
        }
        Ok(())
    }

    pub fn closure(&self) -> &Closure {
        &self.lock.closure
    }

    pub fn package_files(&self) -> &BTreeMap<String, String> {
        &self.package_files
    }

    pub fn source(&self) -> &str {
        &self.source
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    let loaded = resolve(Some(&root), source, matches!(mode, LockMode::Generate))?;
    if !matches!(mode, LockMode::Generate) {
        let lock_path = Relative::name(LOCK);
        let required = !loaded.resolved_imports.is_empty()
            || matches!(mode, LockMode::Require | LockMode::Pinned(_));
=======
    let files = if matches!(mode, LockMode::Compile) {
        Files::Capture(&root)
    } else {
        Files::Directory(&root)
    };
    let loaded = resolve(files, source, matches!(mode, LockMode::Generate))?;
    if !matches!(mode, LockMode::Generate) {
        let lock_path = Relative::name(LOCK);
        let required = !loaded.resolved_imports.is_empty() || matches!(mode, LockMode::Pinned(_));
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
/// Resolve the shipped quickstart before scaffold files exist.
pub fn starter_lock(source: &str) -> Result<Vec<u8>> {
    Ok(resolve(None, source.into(), true)?.lock_bytes())
}

fn resolve(root: Option<&Directory>, source: String, generating: bool) -> Result<LoadedSource> {
    let mut resolver = Resolver {
        root,
=======
/// Verify a portable closure without reading packages or locks from disk.
pub fn load_embedded(
    source: String,
    expected: &str,
    closure: &Closure,
    package_files: BTreeMap<String, String>,
) -> Result<LoadedSource> {
    digest_hex(expected)?;
    if source.len() > descriptor::MAX_TEXT_BYTES {
        return Err(package_error("embedded source exceeds 8 MiB"));
    }
    if Lock::new(closure.clone()).closure_digest != expected
        || closure.source_digest != digest(source.as_bytes())
    {
        return Err(package_error(
            "IR package closure digest or source binding mismatch",
        ));
    }
    let mut descriptors = BTreeMap::new();
    for package in &closure.packages {
        if let Some(path) = &package.path {
            Relative::parse(path)?;
            digest_hex(&package.source_digest)?;
            if descriptors
                .insert(path.clone(), package.source_digest.clone())
                .is_some()
            {
                return Err(package_error(format!(
                    "duplicate embedded descriptor {path}"
                )));
            }
        }
    }
    let loaded = resolve(
        Files::Embedded {
            files: package_files,
            descriptors,
        },
        source,
        false,
    )?;
    if loaded.closure() != closure {
        return Err(package_error(
            "IR package closure digest does not match the resolved closure",
        ));
    }
    Ok(loaded)
}

/// Resolve the shipped quickstart before scaffold files exist.
pub fn starter_lock(source: &str) -> Result<Vec<u8>> {
    Ok(resolve(Files::Builtin, source.into(), true)?.lock_bytes())
}

enum Files<'a> {
    Builtin,
    Directory(&'a Directory),
    Capture(&'a Directory),
    Embedded {
        files: BTreeMap<String, String>,
        descriptors: BTreeMap<String, String>,
    },
}

fn resolve(files: Files<'_>, source: String, generating: bool) -> Result<LoadedSource> {
    let mut resolver = Resolver {
        files,
        captured: BTreeMap::new(),
        remaining: MAX_PACKAGE_BYTES,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
    if matches!(&resolver.files, Files::Embedded { files, .. } if !files.is_empty()) {
        return Err(package_error("unexpected file in embedded package closure"));
    }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    let lock = Lock::new(Closure {
        source_digest: digest(source.as_bytes()),
        imports,
        packages: resolver.packages.into_values().collect(),
    });
    Ok(LoadedSource {
        source,
        resolved_imports,
        lock,
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
        package_files: resolver.captured,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    })
}

struct Resolver<'a> {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    root: Option<&'a Directory>,
=======
    files: Files<'a>,
    captured: BTreeMap<String, String>,
    remaining: usize,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        let root = self
            .root
            .ok_or_else(|| package_error("a starter cannot import local packages"))?;
        let text = root
            .text(path)
            .map_err(|error| package_error(format!("cannot read package {path}: {error}")))?;
=======
        let text = match self.files {
            Files::Directory(root) => root
                .text(path)
                .map_err(|error| package_error(format!("cannot read package {path}: {error}")))?,
            _ => String::from_utf8(self.portable_bytes(path, descriptor::MAX_TEXT_BYTES)?)
                .map_err(|error| package_error(format!("invalid package {path}: {error}")))?,
        };
        if let Files::Embedded { descriptors, .. } = &self.files
            && descriptors.get(&path.to_string()) != Some(&digest(text.as_bytes()))
        {
            return Err(package_error(format!(
                "embedded package descriptor digest mismatch at {path}"
            )));
        }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
            verify(root, &path.sibling(&relative), &artifact.digest)?;
=======
            self.verify(&path.sibling(&relative), &artifact.digest)?;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
                        verify(
                            root,
                            &path.sibling(&Relative::parse(entry.key())?),
                            expected,
                        )?;
=======
                        self.verify(&path.sibling(&Relative::parse(entry.key())?), expected)?;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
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
=======
    fn portable_bytes(&mut self, path: &Relative, limit: usize) -> Result<Vec<u8>> {
        let key = path.to_string();
        let decoding = |encoded: &str, limit: usize| {
            if encoded.len() > limit.div_ceil(3) * 4 {
                return Err(package_error(format!(
                    "package byte limit exceeded at {path}"
                )));
            }
            let bytes = STANDARD.decode(encoded).map_err(|error| {
                package_error(format!("invalid embedded package file {path}: {error}"))
            })?;
            if bytes.len() > limit {
                return Err(package_error(format!(
                    "package byte limit exceeded at {path}"
                )));
            }
            Ok(bytes)
        };
        if let Some(encoded) = self.captured.get(&key) {
            return decoding(encoded, limit);
        }
        let limit = limit.min(self.remaining);
        let bytes = match &mut self.files {
            Files::Capture(root) => {
                let mut bytes = Vec::new();
                root.file(path)
                    .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut bytes))
                    .map_err(|error| {
                        package_error(format!("cannot read package file {path}: {error}"))
                    })?;
                bytes
            }
            Files::Embedded { files, .. } => {
                let encoded = files.remove(&key).ok_or_else(|| {
                    package_error(format!("missing embedded package file {path}"))
                })?;
                decoding(&encoded, limit)?
            }
            _ => return Err(package_error("a starter cannot import local packages")),
        };
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .filter(|_| bytes.len() <= limit)
            .ok_or_else(|| package_error(format!("package byte limit exceeded at {path}")))?;
        self.captured.insert(key, STANDARD.encode(&bytes));
        Ok(bytes)
    }

    fn verify(&mut self, path: &Relative, expected: &str) -> Result<()> {
        digest_hex(expected)?;
        let actual = match self.files {
            Files::Directory(root) => (|| -> io::Result<String> {
                let mut bytes = root.file(path)?;
                let mut hash = Sha256::new();
                io::copy(&mut bytes, &mut hash)?;
                Ok(format!("sha256:{:x}", hash.finalize()))
            })()
            .map_err(|error| package_error(format!("cannot read artifact {path}: {error}")))?,
            _ => digest(&self.portable_bytes(path, MAX_PACKAGE_BYTES)?),
        };
        if actual != expected {
            return Err(package_error(format!("artifact digest mismatch at {path}")));
        }
        Ok(())
    }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
