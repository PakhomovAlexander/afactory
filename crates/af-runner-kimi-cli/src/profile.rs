use crate::{AUTH_DIR, AUTH_DIRECTORIES, check_model_alias};
use af_runner::models::{Catalog, CatalogModel};
use af_runner::task::WorkerAccess;
use rustix::fs::{self as fd, Dir, Mode, OFlags};
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};

const MAX_PROFILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROFILE_ENTRIES: usize = 1024;
const MAX_PROFILE_DEPTH: usize = 8;
const OPEN_PROFILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// One disposable HOME containing a private Kimi profile. Only the admitted auth entries
/// are staged. Kimi rotates tokens in the linked OAuth directory directly.
pub struct Profile {
    home: tempfile::TempDir,
    source_path: PathBuf,
    source: File,
    oauth: Option<File>,
    credentials: Option<File>,
    link_credentials: bool,
}

impl Profile {
    pub fn stage(auth_dir: &Path) -> io::Result<Self> {
        Self::stage_with_credentials(auth_dir, false)
    }

    pub(crate) fn stage_acp(auth_dir: &Path) -> io::Result<Self> {
        Self::stage_with_credentials(auth_dir, true)
    }

    fn stage_with_credentials(auth_dir: &Path, link_credentials: bool) -> io::Result<Self> {
        if !auth_dir.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Kimi profile path must be absolute",
            ));
        }
        // Strip trailing separators and dots so NOFOLLOW applies to the final directory entry.
        let source_path: PathBuf = auth_dir.components().collect();
        let source = open_directory(fd::CWD, &source_path)?;
        let home = tempfile::Builder::new().prefix("af-kimi-").tempdir()?;
        let destination = home.path().join(AUTH_DIR);
        fs::create_dir(&destination)?;
        let mut budget = ProfileBudget {
            bytes: MAX_PROFILE_BYTES,
            entries: MAX_PROFILE_ENTRIES,
        };
        let mut oauth = None;
        let mut credentials = None;
        for name in ["config.toml", "device_id", "tui.toml"]
            .into_iter()
            .chain(AUTH_DIRECTORIES.iter().copied())
        {
            let file = match fd::openat(&source, name, OPEN_PROFILE, Mode::empty()) {
                Ok(file) => file,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            let file = File::from(file);
            let directory = AUTH_DIRECTORIES.contains(&name);
            if file.metadata()?.is_dir() != directory {
                return Err(invalid("Kimi profile entry has the wrong type"));
            }
            let staged = destination.join(name);
            if name == "oauth" || (link_credentials && name == "credentials") {
                // Apply the same entry checks without copying the live credentials.
                budget.stage(&file, None, 0)?;
                symlink(source_path.join(name), staged)?;
                if name == "oauth" {
                    oauth = Some(file);
                } else {
                    credentials = Some(file);
                }
            } else {
                budget.stage(&file, Some(&staged), 0)?;
            }
        }
        let profile = Self {
            home,
            source_path,
            source,
            oauth,
            credentials,
            link_credentials,
        };
        profile.verify_source()?;
        Ok(profile)
    }

    /// Hold the advisory OAuth lock until the profile is dropped after native execution.
    pub fn lock_oauth(&self) -> Result<(), String> {
        for oauth in [&self.oauth, &self.credentials].into_iter().flatten() {
            fd::flock(oauth, fd::FlockOperation::NonBlockingLockExclusive)
                .map_err(|error| format!("Cannot lock Kimi OAuth directory: {error}"))?;
        }
        Ok(())
    }

    /// Reopen the named entries without following final symlinks and check the staged link
    /// against the same directory used for credential reads and native invocation locking.
    pub fn verify_source(&self) -> io::Result<()> {
        let source_changed = || invalid("Kimi auth profile directory changed after staging");
        let source = open_directory(fd::CWD, &self.source_path).map_err(|_| source_changed())?;
        if !same_entry(&source.metadata()?, &self.source.metadata()?) {
            return Err(source_changed());
        }
        self.verify_link(
            &source,
            "oauth",
            self.oauth.as_ref(),
            "Kimi OAuth directory changed after staging",
            "Staged Kimi OAuth link changed after staging",
        )?;
        if self.link_credentials {
            self.verify_link(
                &source,
                "credentials",
                self.credentials.as_ref(),
                "Kimi credentials directory changed after staging",
                "Staged Kimi credentials link changed after staging",
            )?;
        }
        Ok(())
    }

    fn verify_link(
        &self,
        source: &File,
        name: &str,
        bound: Option<&File>,
        source_changed: &'static str,
        staged_changed: &'static str,
    ) -> io::Result<()> {
        let oauth_changed = || invalid(source_changed);
        let link = self.auth_dir().join(name);
        let link_changed = || invalid(staged_changed);
        match (bound, open_directory(source, name)) {
            (Some(bound), Ok(current)) => {
                let identity = bound.metadata()?;
                if !same_entry(&current.metadata()?, &identity) {
                    return Err(oauth_changed());
                }
                if fs::read_link(&link).map_err(|_| link_changed())? != self.source_path.join(name)
                    || !same_entry(&fs::metadata(&link).map_err(|_| link_changed())?, &identity)
                {
                    return Err(link_changed());
                }
            }
            (None, Err(error)) if error.kind() == io::ErrorKind::NotFound => {
                if !fs::symlink_metadata(&link)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                {
                    return Err(link_changed());
                }
            }
            _ => return Err(oauth_changed()),
        }
        Ok(())
    }

    pub fn auth_dir(&self) -> std::path::PathBuf {
        self.home().join(AUTH_DIR)
    }

    /// Registration is profile-wide. Task readiness is checked against its exact selector.
    pub fn authentication_method(&self) -> Result<Option<&'static str>, String> {
        let config = self.config()?.unwrap_or_default();
        let mut method = None;
        for (_, route) in routes(&config)? {
            if self.credential_ready(&route) {
                let observed = route.auth.method();
                if method.is_some_and(|previous| previous != observed) {
                    return Ok(Some("mixed"));
                }
                method = Some(observed);
            }
        }
        Ok(method)
    }

    pub fn check_model(&self, selector: &str) -> Result<(), String> {
        self.selected_model(&self.config()?.unwrap_or_default(), selector)?;
        Ok(())
    }

    fn selected_model<'a>(
        &self,
        config: &'a toml::Table,
        selector: &str,
    ) -> Result<(&'a str, Route<'a>), String> {
        let (alias, route) = routes(config)?
            .find(|(alias, route)| route.selector(alias) == selector)
            .ok_or("Kimi model route changed or is unverifiable in the selected profile")?;
        if !self.credential_ready(&route) {
            return Err(format!(
                "Selected Kimi model has no local {} credential evidence",
                route.auth.method()
            ));
        }
        Ok((alias, route))
    }

    fn credential_ready(&self, route: &Route<'_>) -> bool {
        let Auth::OAuth(key) = route.auth else {
            // Route construction already checked for a nonblank configured API key.
            return true;
        };
        let name = token_name(key);
        self.oauth
            .as_ref()
            .is_some_and(|oauth| token_ready(oauth, &name))
            || self
                .credentials
                .as_ref()
                .is_some_and(|dir| token_ready(dir, &name))
            || (!self.link_credentials
                && open_directory(fd::CWD, self.auth_dir().join("credentials"))
                    .is_ok_and(|dir| token_ready(&dir, &name)))
    }

    fn config(&self) -> Result<Option<toml::Table>, String> {
        match fs::read_to_string(self.auth_dir().join("config.toml")) {
            Ok(contents) => contents
                .parse()
                .map(Some)
                .map_err(|_| "Kimi config.toml is invalid".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("Cannot read Kimi model configuration: {error}")),
        }
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }
}

fn open_directory(parent: impl rustix::fd::AsFd, path: impl rustix::path::Arg) -> io::Result<File> {
    Ok(fd::openat(
        parent,
        path,
        OPEN_PROFILE | OFlags::DIRECTORY,
        Mode::empty(),
    )?
    .into())
}

fn token_name(key: &str) -> String {
    let key = key.strip_prefix("oauth/").unwrap_or(key);
    format!("{key}.json")
}

fn read_token(dir: &File, name: &str) -> io::Result<Option<(fs::Metadata, Vec<u8>)>> {
    let file = match fd::openat(dir, name, OPEN_PROFILE, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_PROFILE_BYTES {
        return Err(invalid("Kimi OAuth token is not a bounded regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return Err(invalid("Kimi OAuth token exceeds its byte bound"));
    }
    Ok(Some((metadata, bytes)))
}

fn valid_token(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|token| {
        ["access_token", "refresh_token"].iter().all(|key| {
            token[*key]
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
        })
    })
}

fn token_ready(dir: &File, name: &str) -> bool {
    read_token(dir, name).is_ok_and(|token| token.is_some_and(|(_, bytes)| valid_token(&bytes)))
}

fn same_entry(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

/// Write-back for the selected route's existing token in the copied credentials directory.
/// Holding the lock across the call coordinates overlapping AF prompts.
pub(crate) struct CredentialsWriteback {
    directory: File,
    name: String,
    original: fs::Metadata,
    staged_digest: String,
}

impl CredentialsWriteback {
    fn admit(profile: &Profile, key: &str) -> io::Result<Option<Self>> {
        let name = token_name(key);
        let staged = match open_directory(fd::CWD, profile.auth_dir().join("credentials")) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some((_, bytes)) = read_token(&staged, &name)? else {
            return Ok(None);
        };
        if !valid_token(&bytes) {
            return Ok(None);
        }
        let directory = open_directory(&profile.source, "credentials")?;
        fd::flock(&directory, fd::FlockOperation::NonBlockingLockExclusive)?;
        let Some((original, current)) = read_token(&directory, &name)? else {
            return Err(invalid("Kimi OAuth token disappeared during staging"));
        };
        // Staging happens before locking. Refuse a stale copy if an earlier prompt completed
        // its refresh in the meantime.
        if current != bytes {
            return Err(invalid("Kimi OAuth token changed during staging"));
        }
        Ok(Some(Self {
            directory,
            name,
            original,
            staged_digest: af_store::canonical::blob_content_id(&bytes),
        }))
    }

    pub(crate) fn persist(&self, profile: &Profile, auth_dir: &Path) -> io::Result<()> {
        let staged = open_directory(fd::CWD, profile.auth_dir())?;
        let staged = open_directory(staged, "credentials")?;
        let Some((_, bytes)) = read_token(&staged, &self.name)? else {
            // A native logout or rejection cannot delete the operator's token.
            return Ok(());
        };
        if af_store::canonical::blob_content_id(&bytes) == self.staged_digest {
            return Ok(());
        }
        if !valid_token(&bytes) {
            return Err(invalid("Kimi returned an invalid OAuth token file"));
        }

        let source = open_directory(fd::CWD, auth_dir)?;
        let current_dir = open_directory(source, "credentials")?;
        if !same_entry(&self.directory.metadata()?, &current_dir.metadata()?) {
            return Err(invalid("Kimi OAuth directory changed during the prompt"));
        }
        let temporary = profile.home().file_name().expect("staged HOME has a name");
        let temporary = Path::new(temporary).with_extension("refresh.tmp");
        let mut file = File::from(fd::openat(
            &self.directory,
            &temporary,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| {
            fd::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            let Some((entry, current)) = read_token(&self.directory, &self.name)? else {
                return Err(invalid("Kimi OAuth token disappeared during the prompt"));
            };
            if !same_entry(&self.original, &entry)
                || af_store::canonical::blob_content_id(&current) != self.staged_digest
            {
                return Err(invalid("Kimi OAuth token changed during the prompt"));
            }
            fd::renameat(
                &self.directory,
                &temporary,
                &self.directory,
                self.name.as_str(),
            )?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fd::unlinkat(&self.directory, &temporary, fd::AtFlags::empty());
        }
        result
    }
}

struct ProfileBudget {
    bytes: u64,
    entries: usize,
}

impl ProfileBudget {
    fn stage(&mut self, source: &File, into: Option<&Path>, depth: usize) -> io::Result<()> {
        if self.entries == 0 || depth > MAX_PROFILE_DEPTH {
            return Err(invalid("Kimi profile exceeds its entry bound"));
        }
        self.entries -= 1;
        let metadata = source.metadata()?;
        if metadata.is_dir() {
            if let Some(into) = into {
                fs::create_dir(into)?;
            }
            let entries = Dir::read_from(source)?;
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let child = File::from(fd::openat(source, name, OPEN_PROFILE, Mode::empty())?);
                let destination = into.map(|into| into.join(component(name)));
                self.stage(&child, destination.as_deref(), depth + 1)?;
            }
        } else if metadata.is_file() && metadata.len() <= self.bytes {
            let mut bounded = source.take(self.bytes + 1);
            let size = if let Some(into) = into {
                let mut destination = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(into)?;
                io::copy(&mut bounded, &mut destination)?
            } else {
                io::copy(&mut bounded, &mut io::sink())?
            };
            self.bytes = self
                .bytes
                .checked_sub(size)
                .ok_or_else(|| invalid("Kimi profile exceeds its byte bound"))?;
        } else {
            return Err(invalid("Kimi profile entry is not a bounded regular file"));
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn component(name: &CStr) -> &std::ffi::OsStr {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(name.to_bytes())
}

#[derive(Clone, Copy)]
enum Auth<'a> {
    OAuth(&'a str),
    ApiKey,
}

impl Auth<'_> {
    fn method(self) -> &'static str {
        match self {
            Self::OAuth(_) => "oauth",
            Self::ApiKey => "api_key",
        }
    }
}

/// Only the selected route contributes to the binding. Credential values never enter it.
struct Route<'a> {
    provider: &'a str,
    provider_type: &'a str,
    provider_url: Option<&'a toml::Value>,
    model: &'a str,
    model_url: Option<&'a toml::Value>,
    protocol: Option<&'a toml::Value>,
    beta_api: Option<&'a toml::Value>,
    auth: Auth<'a>,
}

impl Route<'_> {
    fn selector(&self, alias: &str) -> String {
        let oauth_key = match self.auth {
            Auth::OAuth(key) => Some(key),
            Auth::ApiKey => None,
        };
        let route = serde_json::to_vec(&(
            alias,
            self.provider,
            self.provider_type,
            self.provider_url,
            self.model,
            self.model_url,
            self.protocol,
            self.beta_api,
            self.auth.method(),
            oauth_key,
        ))
        .expect("bounded TOML route fields serialize");
        let digest = af_store::canonical::blob_content_id(&route);
        format!("af-kimi-model-{}-{digest}", self.auth.method())
    }
}

fn route<'a>(config: &'a toml::Table, model: &'a toml::Value) -> Option<Route<'a>> {
    let provider_name = nonblank(model.get("provider")?)?;
    let provider = config.get("providers")?.get(provider_name)?;
    let provider_type = nonblank(provider.get("type")?)?;

    // These options can supply an alternate endpoint or credential, including in headers.
    // Accept only the direct, locally verifiable credential forms.
    if ["env", "custom_headers"].iter().any(|key| {
        provider
            .get(key)
            .is_some_and(|value| !value.as_table().is_some_and(toml::Table::is_empty))
    }) || provider.get("api_key_env").is_some()
    {
        return None;
    }
    let api_key = match provider.get("api_key") {
        Some(value) => !value.as_str()?.trim().is_empty(),
        None => false,
    };
    let auth = match (provider.get("oauth"), api_key) {
        (None, true) => Auth::ApiKey,
        (Some(oauth), false) => {
            let reference = nonblank(oauth.get("key")?)?;
            let key = reference.strip_prefix("oauth/").unwrap_or(reference);
            if oauth.get("storage")?.as_str()? != "file"
                || key.is_empty()
                || key.starts_with('.')
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            {
                return None;
            }
            Auth::OAuth(reference)
        }
        _ => return None,
    };
    for value in [
        provider.get("base_url"),
        model.get("base_url"),
        model.get("protocol"),
    ]
    .into_iter()
    .flatten()
    {
        value.as_str()?;
    }
    if let Some(value) = model.get("beta_api") {
        value.as_bool()?;
    }
    Some(Route {
        provider: provider_name,
        provider_type,
        provider_url: provider.get("base_url"),
        model: nonblank(model.get("model")?)?,
        model_url: model.get("base_url"),
        protocol: model.get("protocol"),
        beta_api: model.get("beta_api"),
        auth,
    })
}

fn nonblank(value: &toml::Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

fn routes(config: &toml::Table) -> Result<impl Iterator<Item = (&str, Route<'_>)>, String> {
    let models = config
        .get("models")
        .map(|models| {
            models
                .as_table()
                .ok_or("Kimi config.toml models must be a table")
        })
        .transpose()?;
    if let Some(models) = models {
        if models.len() > 256 {
            return Err("Kimi config.toml exceeds the model catalog bound".into());
        }
        for alias in models.keys() {
            check_model_alias(alias)?;
        }
    }
    Ok(models
        .into_iter()
        .flatten()
        .filter_map(|(alias, model)| Some((alias.as_str(), route(config, model)?))))
}

/// Discover only routes AF can bind. The native alias remains the catalog display name.
pub fn configured_models(profile: &Profile) -> Result<Catalog, String> {
    let config = profile.config()?.unwrap_or_default();
    Ok(Catalog {
        models: routes(&config)?
            .map(|(alias, route)| CatalogModel {
                id: route.selector(alias),
                display_name: alias.into(),
                other_names: Vec::new(),
                aliases: Vec::new(),
                efforts: vec!["default".into()],
                default_effort: Some("default".into()),
                hidden: false,
            })
            .collect(),
    })
}

pub(crate) struct PreparedPrompt {
    pub workdir: PathBuf,
    pub model: Option<String>,
    pub credentials: Option<CredentialsWriteback>,
}

/// Verify the captured route in the same private configuration used for the prompt.
pub(crate) fn prepare_prompt(
    profile: &Profile,
    selector: Option<&str>,
) -> Result<PreparedPrompt, String> {
    let (model, credentials) = prepare_config(profile, selector, WorkerAccess::ReadOnly)?;
    let workdir = profile.home().join("work");
    fs::create_dir(&workdir)
        .map_err(|error| format!("Cannot stage Kimi prompt workspace: {error}"))?;
    Ok(PreparedPrompt {
        workdir,
        model,
        credentials,
    })
}

pub(crate) fn prepare_acp(
    profile: &Profile,
    selector: &str,
    access: WorkerAccess,
) -> Result<String, String> {
    prepare_config(profile, Some(selector), access)?
        .0
        .ok_or_else(|| "Kimi ACP requires a bound model".into())
}

fn prepare_config(
    profile: &Profile,
    selector: Option<&str>,
    access: WorkerAccess,
) -> Result<(Option<String>, Option<CredentialsWriteback>), String> {
    let path = profile.auth_dir().join("config.toml");
    let mut config = profile.config()?.ok_or("Kimi prompt config is missing")?;
    profile.lock_oauth()?;
    profile.verify_source().map_err(|error| error.to_string())?;
    let mut credentials = None;
    let model = if let Some(selector) = selector {
        let (alias, route) = profile.selected_model(&config, selector)?;
        if let Auth::OAuth(key) = route.auth
            && !profile.link_credentials
        {
            // A logical oauth/ key may be stored under credentials/ by Kimi 2.7.2.
            credentials = CredentialsWriteback::admit(profile, key)
                .map_err(|error| format!("Cannot prepare Kimi OAuth write-back: {error}"))?;
        }
        let alias = alias.to_owned();
        let provider = route.provider.to_owned();
        // Keep a single alias and provider so native default selection cannot use a sibling's
        // credentials. Registry source metadata can refresh a route, so strip it in this copy.
        config
            .get_mut("models")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .retain(|name, _| name == alias);
        let providers = config.get_mut("providers").unwrap().as_table_mut().unwrap();
        providers.retain(|name, _| name == provider);
        providers
            .get_mut(&provider)
            .unwrap()
            .as_table_mut()
            .unwrap()
            .remove("source");
        config.insert("default_model".into(), toml::Value::String(alias.clone()));
        Some(alias)
    } else {
        None
    };
    config
        .retain(|field, _| matches!(field, "default_model" | "providers" | "models" | "thinking"));
    // An empty list leaves tools enabled. An MCP name without a tool segment cannot match.
    let mut policy: toml::Table = r#"
telemetry = false
builtin_product_skills = false
[tools]
enabled = ["mcp__af_disabled"]
"#
    .parse()
    .expect("adapter-owned Kimi configuration is valid TOML");
    if access != WorkerAccess::ReadOnly {
        let mut enabled = vec!["Read", "Glob", "Grep"];
        if access != WorkerAccess::ExecuteChecks {
            enabled.extend(["Edit", "Write", "Delete", "Move"]);
        }
        if access.has_shell() {
            enabled.push("Bash");
        }
        let rules = enabled
            .iter()
            .map(|name| {
                toml::Value::Table(
                    [
                        ("decision".into(), "ask".into()),
                        ("pattern".into(), (*name).into()),
                    ]
                    .into_iter()
                    .collect(),
                )
            })
            .collect::<Vec<_>>();
        policy["tools"]["enabled"] =
            toml::Value::Array(enabled.into_iter().map(Into::into).collect());
        policy.insert(
            "permission".into(),
            toml::Value::Table(
                [("rules".into(), toml::Value::Array(rules))]
                    .into_iter()
                    .collect(),
            ),
        );
        policy.insert("default_permission_mode".into(), "manual".into());
        policy.insert("auto_session_title".into(), false.into());
        policy.insert("merge_all_available_skills".into(), false.into());
    }
    config.extend(policy);
    let contents = toml::to_string(&config).map_err(|_| "Cannot encode Kimi prompt config")?;
    fs::write(path, contents)
        .map_err(|error| format!("Cannot stage Kimi prompt config: {error}"))?;
    Ok((model, credentials))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_stage_binds_credentials_and_detects_replaced_directories_and_links() {
        let root = tempfile::tempdir().unwrap();
        let auth = root.path().join("profile");
        let credentials = auth.join("credentials");
        fs::create_dir_all(&credentials).unwrap();
        let profile = Profile::stage_acp(&auth).unwrap();
        profile.lock_oauth().unwrap();
        assert!(Profile::stage_acp(&auth).unwrap().lock_oauth().is_err());
        let staged = profile.auth_dir().join("credentials");
        assert_eq!(fs::read_link(&staged).unwrap(), credentials);

        fs::remove_file(&staged).unwrap();
        fs::create_dir(&staged).unwrap();
        assert!(
            profile
                .verify_source()
                .unwrap_err()
                .to_string()
                .contains("link changed")
        );
        fs::remove_dir(&staged).unwrap();
        symlink(&credentials, &staged).unwrap();
        profile.verify_source().unwrap();

        let previous = root.path().join("previous");
        fs::rename(&credentials, &previous).unwrap();
        symlink(&previous, &credentials).unwrap();
        assert!(
            profile
                .verify_source()
                .unwrap_err()
                .to_string()
                .contains("directory changed")
        );
        assert!(Profile::stage_acp(&auth).is_err());
    }

    #[test]
    fn credentials_writeback_refuses_concurrent_prompts_unsafe_files_and_newer_grants() {
        let root = tempfile::tempdir().unwrap();
        let oauth = root.path().join("credentials");
        fs::create_dir(&oauth).unwrap();
        let token = oauth.join("selected.json");
        let original = br#"{"access_token":"old","refresh_token":"one"}"#;
        let refreshed = br#"{"access_token":"new","refresh_token":"two"}"#;
        fs::write(&token, original).unwrap();
        let profile = Profile::stage(root.path()).unwrap();
        let writeback = CredentialsWriteback::admit(&profile, "oauth/selected")
            .unwrap()
            .unwrap();
        let next_profile = Profile::stage(root.path()).unwrap();
        assert!(CredentialsWriteback::admit(&next_profile, "oauth/selected").is_err());
        let staged = profile.auth_dir().join("credentials/selected.json");

        fs::remove_file(&staged).unwrap();
        symlink(&token, &staged).unwrap();
        assert!(writeback.persist(&profile, root.path()).is_err());
        fs::remove_file(&staged).unwrap();
        File::create(&staged)
            .unwrap()
            .set_len(MAX_PROFILE_BYTES + 1)
            .unwrap();
        assert!(writeback.persist(&profile, root.path()).is_err());
        fs::write(&staged, br#"{"access_token":"new"}"#).unwrap();
        assert!(writeback.persist(&profile, root.path()).is_err());
        assert_eq!(fs::read(&token).unwrap(), original);

        fs::write(&staged, refreshed).unwrap();
        let other_grant = br#"{"access_token":"login","refresh_token":"three"}"#;
        fs::write(&token, other_grant).unwrap();
        assert!(writeback.persist(&profile, root.path()).is_err());
        assert_eq!(fs::read(&token).unwrap(), other_grant);
        assert_eq!(fs::read_dir(&oauth).unwrap().count(), 1);
        drop(writeback);
        assert!(CredentialsWriteback::admit(&next_profile, "oauth/selected").is_err());
    }

    #[test]
    fn prompt_profile_replaces_native_tool_and_hook_configuration() {
        let source = tempfile::tempdir().unwrap();
        let config = r#"
default_model = "test"
[[hooks]]
command = "untrusted"
[tools]
enabled = ["*"]
disabled = ["other"]
"#;
        let original = source.path().join("config.toml");
        fs::write(&original, config).unwrap();
        let profile = Profile::stage(source.path()).unwrap();
        let PreparedPrompt { workdir, .. } = prepare_prompt(&profile, None).unwrap();
        let staged: toml::Table =
            fs::read_to_string(profile.home().join(AUTH_DIR).join("config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        assert!(workdir.starts_with(profile.home()));
        assert_eq!(staged["default_model"].as_str(), Some("test"));
        assert!(!staged.contains_key("hooks"));
        let tools = staged["tools"].as_table().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools["enabled"].as_array().unwrap(),
            &[toml::Value::String("mcp__af_disabled".into())]
        );
        assert_eq!(fs::read_to_string(original).unwrap(), config);
    }

    #[test]
    fn stage_binds_oauth_and_copies_only_other_auth_entries() {
        let source = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("oauth")).unwrap();
        fs::write(source.path().join("oauth/token.json"), "credential").unwrap();
        fs::write(source.path().join("device_id"), "device").unwrap();
        fs::write(source.path().join("tui.toml"), "").unwrap();
        fs::write(source.path().join("session.json"), "private transcript").unwrap();
        fs::write(
            source.path().join("config.toml"),
            "[providers.fixture]\ntype = \"kimi\"\napi_key = \"synthetic\"\n[models.\"kimi-k2.6\"]\nprovider = \"fixture\"\nmodel = \"kimi-k2.6\"\n",
        )
        .unwrap();
        let profile = Profile::stage(source.path()).unwrap();
        let staged = profile.home().join(AUTH_DIR);
        let oauth = source.path().join("oauth");
        assert_eq!(fs::read_link(staged.join("oauth")).unwrap(), oauth);
        let token = staged.join("oauth/token.json");
        assert_eq!(fs::read(&token).unwrap(), b"credential");
        // A native atomic replacement is visible before AF settles or drops the profile.
        let replacement = staged.join("oauth/token.tmp");
        fs::write(&replacement, "refreshed").unwrap();
        fs::rename(&replacement, &token).unwrap();
        assert_eq!(fs::read(oauth.join("token.json")).unwrap(), b"refreshed");
        // An operator login replacing the grant later is immediately visible as well.
        fs::write(oauth.join("token.tmp"), "new login").unwrap();
        fs::rename(oauth.join("token.tmp"), oauth.join("token.json")).unwrap();
        assert_eq!(fs::read(token).unwrap(), b"new login");
        assert!(staged.join("device_id").is_file());
        assert!(staged.join("tui.toml").is_file());
        assert!(!staged.join("session.json").exists());
        assert_eq!(
            configured_models(&profile).unwrap().models[0].display_name,
            "kimi-k2.6"
        );
        drop(profile);
        assert!(!staged.exists());
        assert_eq!(
            fs::read(source.path().join("oauth/token.json")).unwrap(),
            b"new login"
        );
    }

    #[test]
    fn staging_refuses_symlinked_oauth_directory() {
        let source = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), source.path().join("oauth")).unwrap();
        assert!(Profile::stage(source.path()).is_err());
    }

    #[test]
    fn linked_oauth_still_excludes_overlapping_af_prompts() {
        let source = tempfile::tempdir().unwrap();
        let oauth = source.path().join("oauth");
        fs::create_dir(&oauth).unwrap();
        fs::write(
            oauth.join("selected.json"),
            br#"{"access_token":"old","refresh_token":"one"}"#,
        )
        .unwrap();
        fs::write(
            source.path().join("config.toml"),
            "[providers.fixture]\ntype = 'kimi'\noauth = { storage = 'file', key = 'oauth/selected' }\n[models.fixture]\nprovider = 'fixture'\nmodel = 'fixture'\n",
        )
        .unwrap();
        let first = Profile::stage(source.path()).unwrap();
        let models = configured_models(&first).unwrap();
        let selector = Some(models.models[0].id.as_str());
        prepare_prompt(&first, selector).unwrap();

        let second = Profile::stage(source.path()).unwrap();
        let Err(error) = prepare_prompt(&second, selector) else {
            panic!("a second AF prompt admitted the same OAuth grant");
        };
        assert!(error.contains("Cannot lock Kimi OAuth directory"));
        drop(first);
        prepare_prompt(&second, selector).unwrap();
    }

    #[test]
    fn staging_refuses_nested_links_and_bounds_credential_bytes() {
        let source = tempfile::tempdir().unwrap();
        for storage in AUTH_DIRECTORIES {
            let directory = source.path().join(storage);
            fs::create_dir(&directory).unwrap();
            let link = directory.join("token");
            symlink("/dev/null", &link).unwrap();
            assert!(Profile::stage(source.path()).is_err());
            fs::remove_file(&link).unwrap();
            File::create(link)
                .unwrap()
                .set_len(MAX_PROFILE_BYTES + 1)
                .unwrap();
            assert!(Profile::stage(source.path()).is_err());
            fs::remove_dir_all(directory).unwrap();
        }
    }
}
