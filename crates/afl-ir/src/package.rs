//! Offline package resolution shared by source compilation and Pin admission.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    io::{self, Read},
    path::Path,
};

use afl_lang::ast::{DeclarationKind, HeaderKind};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Compilation, Diagnostics, OwnerGroups, catalog, compile_resolved, digest};

mod descriptor;
mod target;
use descriptor::{Directory, Relative};
use target::Target;

const MAX_PACKAGE_BYTES: usize = 32 * 1024 * 1024;
const LOCK: &str = "afl.lock";
const LOCK_SCHEMA: &str = "afl-lock/1";

/// Select how to resolve source and enforce its lock.
pub enum LockMode<'a> {
    Generate,
    Check,
    Compile,
    /// Require a matching lock for signed admission before a Pin exists.
    Require,
    /// Require a matching lock and the closure digest recorded in the Pin.
    Pinned(&'a str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    tool_contract: Option<String>,
    #[serde(default)]
    imports: Vec<String>,
    #[serde(default)]
    artifacts: Vec<Artifact>,
    #[serde(default)]
    targets: Vec<Target>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    selector: String,
    path: Option<String>,
    source_digest: String,
    dependencies: BTreeSet<String>,
    artifacts: Vec<Artifact>,
    targets: Vec<Target>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Closure {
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
    Package(PackageError),
    Diagnostics(Diagnostics),
}

#[derive(Debug)]
pub struct PackageError {
    message: String,
    io_error: Option<io::Error>,
}

impl std::fmt::Display for PackageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::ops::Deref for PackageError {
    type Target = str;

    fn deref(&self) -> &str {
        &self.message
    }
}

impl From<String> for PackageError {
    fn from(message: String) -> Self {
        Self {
            message,
            io_error: None,
        }
    }
}

impl From<&str> for PackageError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl LoadError {
    /// The underlying file error, when loading failed while accessing a file.
    pub fn io_error(&self) -> Option<&io::Error> {
        match self {
            Self::Source(error) => Some(error),
            Self::Package(error) => error.io_error.as_ref(),
            Self::Diagnostics(_) => None,
        }
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(error) => write!(f, "cannot read AFL source: {error}"),
            Self::Package(error) => write!(f, "{error}"),
            Self::Diagnostics(diagnostics) => diagnostics.diagnostics[0].fmt(f),
        }
    }
}

impl std::error::Error for LoadError {}

fn package_error(message: impl Into<String>) -> LoadError {
    LoadError::Package(PackageError {
        message: message.into(),
        io_error: None,
    })
}

fn package_io(context: impl std::fmt::Display, error: io::Error) -> LoadError {
    LoadError::Package(PackageError {
        message: format!("{context}: {error}"),
        io_error: Some(error),
    })
}

fn lock_mismatch() -> LoadError {
    package_error(format!(
        "tools.contract_mismatch: {LOCK} does not match the resolved closure"
    ))
}

pub struct LoadedSource {
    source: String,
    resolved_imports: BTreeMap<String, String>,
    lock: Lock,
    package_files: BTreeMap<String, String>,
}

impl LoadedSource {
    pub fn compile(
        &self,
        file: &str,
        owners: Option<&OwnerGroups>,
    ) -> std::result::Result<Compilation, Diagnostics> {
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
        let Ok(program) = afl_lang::parse(&self.source) else {
            // A malformed source is reported by the compiler.
            return Ok(());
        };
        let mut bounded = false;
        for declaration in program.declarations {
            let DeclarationKind::Workflow { body, .. } = declaration.kind else {
                continue;
            };
            for header in body.headers {
                let HeaderKind::Policy(fields) = header.kind else {
                    continue;
                };
                for field in fields.iter().filter(|field| field.kind.name.kind == key) {
                    if let Ok(Some((min, max))) = crate::compiler::type_range(&field.kind.ty) {
                        bounded = true;
                        if !(min..=max).contains(&value) {
                            return Err(format!("policy.{key} must be in {min}..={max}"));
                        }
                    }
                }
            }
        }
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

    pub fn source_digest(&self) -> String {
        self.lock.closure.source_digest.clone()
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn lock_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(&self.lock).expect("lock serializes");
        bytes.push(b'\n');
        bytes
    }

    /// Check a portable source's closure against the required adjacent on-disk lock.
    pub fn require_adjacent_lock(&self, file: &Path) -> Result<()> {
        let (root, _) = descriptor::entry(file).map_err(LoadError::Source)?;
        let bytes = root
            .text(&Relative::name(LOCK))
            .map_err(|error| package_error(format!("cannot read {LOCK}: {error}")))?;
        self.verify_lock(&bytes)
    }

    fn verify_lock(&self, bytes: &str) -> Result<()> {
        let lock: Lock = serde_json::from_str(bytes)
            .map_err(|error| package_error(format!("invalid {LOCK}: {error}")))?;
        // Refuse incomplete representations in addition to differing closures.
        let document: serde_json::Value = serde_json::from_str(bytes)
            .map_err(|error| package_error(format!("invalid {LOCK}: {error}")))?;
        if document != serde_json::to_value(&lock).expect("lock serializes") || lock != self.lock {
            return Err(lock_mismatch());
        }
        Ok(())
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
    let label = file.to_string_lossy();
    load_from_root(root, source, &label, mode)
}

/// Load an AFL workflow streamed on stdin, resolving relative packages and `afl.lock` from `cwd`.
pub fn load_stdin(cwd: &Path, source: String, mode: LockMode<'_>) -> Result<LoadedSource> {
    let (root, _) = descriptor::entry(&cwd.join("stdin.afl")).map_err(LoadError::Source)?;
    load_from_root(root, source, "<stdin>", mode)
}

fn load_from_root(
    root: Directory,
    source: String,
    label: &str,
    mode: LockMode<'_>,
) -> Result<LoadedSource> {
    let files = if matches!(mode, LockMode::Compile) {
        Files::Capture(&root)
    } else {
        Files::Directory(&root)
    };
    let lock = (!matches!(mode, LockMode::Generate)).then(|| root.text(&Relative::name(LOCK)));
    let source_mode = match mode {
        LockMode::Compile | LockMode::Check => SourceMode::Verify {
            file: label,
            lock_absent: matches!(&lock, Some(Err(error)) if error.kind() == io::ErrorKind::NotFound),
        },
        LockMode::Generate => SourceMode::Generate,
        LockMode::Require | LockMode::Pinned(_) => SourceMode::Closure,
    };
    let loaded = resolve(files, source, source_mode)?;
    if let Some(lock) = lock {
        let required = !loaded.resolved_imports.is_empty()
            || matches!(mode, LockMode::Require | LockMode::Pinned(_));
        match lock {
            Ok(bytes) => {
                loaded.verify_lock(&bytes)?;
                if let LockMode::Pinned(expected) = mode
                    && expected != loaded.closure_digest()
                {
                    return Err(lock_mismatch());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !required => {}
            Err(error) => return Err(package_io(format_args!("cannot read {LOCK}"), error)),
        }
    }
    Ok(loaded)
}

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
        SourceMode::Closure,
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
    Ok(resolve(Files::Builtin, source.into(), SourceMode::Generate)?.lock_bytes())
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

#[derive(Clone, Copy)]
enum SourceMode<'a> {
    Generate,
    Verify { file: &'a str, lock_absent: bool },
    Closure,
}

fn resolve(files: Files<'_>, source: String, mode: SourceMode<'_>) -> Result<LoadedSource> {
    let generating = matches!(mode, SourceMode::Generate);
    let diagnose = |file, error| {
        LoadError::Diagnostics(crate::source_diagnostics(
            file,
            &source,
            crate::source_digest(&source),
            error,
        ))
    };
    let mut resolver = Resolver {
        files,
        captured: BTreeMap::new(),
        remaining: MAX_PACKAGE_BYTES,
        packages: BTreeMap::new(),
        paths: BTreeMap::new(),
        visiting: BTreeSet::new(),
        tools_selected: false,
    };
    let mut imports = BTreeMap::new();
    let mut resolved_imports = BTreeMap::new();
    match afl_lang::parse(&source) {
        Ok(program) => {
            resolver.tools_selected = program.tool_contract.is_some();
            // Without a lock to verify, a deferred workflow needs no local
            // package descriptors. Configuration admission and compilation
            // still run, and compilation emits the Stage 1 diagnostic.
            let skip_local_imports = matches!(
                mode,
                SourceMode::Verify {
                    lock_absent: true,
                    ..
                }
            ) && matches!(crate::compiler::check_rc1(&program), Err(error) if error.code == "E0901");
            for decl in &program.declarations {
                let DeclarationKind::Import { specifier, .. } = &decl.kind else {
                    continue;
                };
                let spec: String = serde_json::from_str(specifier.kind)
                    .map_err(|error| package_error(format!("invalid import: {error}")))?;
                if spec.starts_with("./") || spec.starts_with("@ext/") {
                    if skip_local_imports {
                        continue;
                    }
                    let selector = if spec.starts_with("./") {
                        resolver.local(&Relative::import(&spec)?)?
                    } else {
                        resolver.by_selector(&spec)?
                    };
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
        Err(error) => {
            let error = crate::parse_error(error);
            if let SourceMode::Verify { file, .. } = mode {
                return Err(diagnose(file, error));
            }
            return Err(package_error(format!("{}: {}", error.code, error.message)));
        }
    }
    if matches!(&resolver.files, Files::Embedded { files, .. } if !files.is_empty()) {
        return Err(package_error("unexpected file in embedded package closure"));
    }
    // Identity lowering also uses the embedded compiler catalog for implicit
    // operations. An imported external package takes its identity from its
    // descriptor, even when its operation signatures are known to the compiler.
    for selector in catalog::PACKAGES {
        resolver.builtin(selector);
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
        package_files: resolver.captured,
    })
}

struct Resolver<'a> {
    files: Files<'a>,
    captured: BTreeMap<String, String>,
    remaining: usize,
    packages: BTreeMap<String, Package>,
    paths: BTreeMap<Relative, String>,
    visiting: BTreeSet<Relative>,
    tools_selected: bool,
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
                        "{selector}\n{}\n{}\n{}",
                        include_str!("catalog.rs"),
                        include_str!("steps.rs"),
                        include_str!("tools.rs")
                    )
                    .as_bytes(),
                ),
                dependencies: BTreeSet::new(),
                artifacts: Vec::new(),
                targets: Vec::new(),
            });
    }

    fn selector_path(selector: &str) -> Result<Relative> {
        let (name, version) = local_selector(selector)
            .ok_or_else(|| package_error(format!("invalid package selector `{selector}`")))?;
        Relative::parse(&format!("packages/{name}/{version}/afl-package.toml"))
    }

    fn by_selector(&mut self, selector: &str) -> Result<String> {
        let path = Self::selector_path(selector)?;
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

        let text = match self.files {
            Files::Directory(root) => root
                .text(path)
                .map_err(|error| package_io(format_args!("cannot read package {path}"), error))?,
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
        let manifest: Manifest = toml::from_str(&text)
            .map_err(|error| package_error(format!("invalid package {path}: {error}")))?;
        let selector = manifest.package;
        let manifest_matches = if self.tools_selected {
            manifest.schema == "afl-package/2"
                && manifest.tool_contract.as_deref() == Some(crate::tools::CONTRACT)
        } else {
            manifest.schema == "afl-package/1" && manifest.tool_contract.is_none()
        };
        if !manifest_matches {
            return Err(package_error(format!(
                "tools.contract_mismatch: local package {path} must declare the entry point's tool contract"
            )));
        }
        if local_selector(&selector).is_none() {
            return Err(package_error(format!(
                "invalid schema or local selector in {path}"
            )));
        }
        if catalog::known_package(&selector) && *path != Self::selector_path(&selector)? {
            return Err(package_error(format!(
                "package `{selector}` must use its canonical descriptor path"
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
            self.verify(&path.sibling(&relative), &artifact.digest)?;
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
                        self.verify(&path.sibling(&Relative::parse(entry.key())?), expected)?;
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
                        package_io(format_args!("cannot read package file {path}"), error)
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
            .map_err(|error| package_io(format_args!("cannot read artifact {path}"), error))?,
            _ => digest(&self.portable_bytes(path, MAX_PACKAGE_BYTES)?),
        };
        if actual != expected {
            return Err(package_error(format!("artifact digest mismatch at {path}")));
        }
        Ok(())
    }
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
