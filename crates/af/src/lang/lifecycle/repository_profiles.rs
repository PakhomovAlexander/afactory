//! Root-controlled local repository drop-in profiles (`/etc/af/repositories.d/*.toml`).
//!
//! Decouples per-repository local Git admission (`repository`, `git`, `branches`,
//! `changed_paths`, `patch_directory`, `profiles`) from monolithic edits to
//! `/etc/af/host-admission.toml` while preserving identical root-ownership, non-symlink,
//! and fail-closed duplicate-slug checks.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

use af_connector::CheckProfile;
use serde::{Deserialize, Serialize};

use super::{Result, local_git, readonly_connectors, refused, text};

pub(crate) const REPOSITORY_PROFILE_SCHEMA: &str = "af/repository-profile@1";
const SYSTEM_REPOSITORIES_DIR: &str = "/etc/af/repositories.d";

/// Ownership and ancestor enforcement policy for drop-in repository directories/files.
///
/// Production always uses [`OwnershipPolicy::root`]; unit tests exercise both
/// [`OwnershipPolicy::root`] (against non-root fixtures to prove root checks fail closed)
/// and [`OwnershipPolicy::current_user`] (for positive drop-in loading in tempdir fixtures).
#[derive(Clone, Copy, Debug)]
struct OwnershipPolicy {
    required_uid: u32,
    check_ancestors_root: bool,
}

impl OwnershipPolicy {
    const fn root() -> Self {
        Self {
            required_uid: 0,
            check_ancestors_root: true,
        }
    }

    #[cfg(test)]
    fn current_user() -> Self {
        Self {
            required_uid: nix::unistd::geteuid().as_raw(),
            check_ancestors_root: false,
        }
    }
}

/// One root-controlled local Git repository admission drop-in under `/etc/af/repositories.d/`.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepositoryProfile {
    pub(crate) schema: String,
    pub(crate) slug: String,
    pub(crate) repository: PathBuf,
    pub(crate) git: PathBuf,
    #[serde(default)]
    pub(crate) branches: BTreeSet<String>,
    #[serde(default)]
    pub(crate) changed_paths: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) patch_directory: Option<PathBuf>,
    #[serde(default)]
    pub(crate) profiles: BTreeMap<String, CheckProfile>,
}

impl RepositoryProfile {
    fn into_local_git(self) -> (String, local_git::Configuration) {
        (
            self.slug,
            local_git::Configuration::from_parts(
                self.repository,
                self.git,
                self.branches,
                self.changed_paths,
                self.patch_directory,
                self.profiles,
            ),
        )
    }
}

pub(in crate::lang::lifecycle) fn load_system_repositories()
-> Result<BTreeMap<String, local_git::Configuration>> {
    #[cfg(test)]
    if let Some(dir) = std::env::var_os("AF_TEST_AFL_REPOSITORIES_DIR") {
        return load_repositories_at(Path::new(&dir), OwnershipPolicy::current_user());
    }
    load_repositories_at(Path::new(SYSTEM_REPOSITORIES_DIR), OwnershipPolicy::root())
}

#[cfg(target_os = "macos")]
fn resolve_macos_system_alias(
    candidate: &Path,
    meta: &fs::Metadata,
    component: &OsStr,
    policy: OwnershipPolicy,
) -> Result<Option<PathBuf>> {
    let target_name = match component.as_encoded_bytes() {
        b"etc" => "etc",
        b"var" => "var",
        b"tmp" => "tmp",
        _ => return Ok(None),
    };
    let expected_abs = format!("/private/{target_name}");
    let expected_rel = format!("private/{target_name}");
    let link_target = fs::read_link(candidate).map_err(refused)?;
    if meta.uid() != 0
        || (link_target != OsStr::new(&expected_abs) && link_target != OsStr::new(&expected_rel))
    {
        return Err(refused(format!(
            "system repository profiles ancestor `{}` is an untrusted macOS alias",
            candidate.display()
        )));
    }
    for physical in [Path::new("/private"), Path::new(&expected_abs)] {
        let phys_meta = fs::symlink_metadata(physical).map_err(refused)?;
        if phys_meta.file_type().is_symlink() || !phys_meta.is_dir() {
            return Err(refused(format!(
                "system repository profiles ancestor `{}` must be a real directory",
                physical.display()
            )));
        }
        if policy.check_ancestors_root && (phys_meta.uid() != 0 || phys_meta.mode() & 0o022 != 0) {
            return Err(refused(format!(
                "system repository profiles ancestor `{}` must be root-owned and non-group/world-writable",
                physical.display()
            )));
        }
    }
    Ok(Some(PathBuf::from(expected_abs)))
}

#[cfg(not(target_os = "macos"))]
fn resolve_macos_system_alias(
    _candidate: &Path,
    _meta: &fs::Metadata,
    _component: &OsStr,
    _policy: OwnershipPolicy,
) -> Result<Option<PathBuf>> {
    Ok(None)
}

fn validate_root_ancestor(path: &Path, uid: u32, mode: u32) -> Result<()> {
    if uid != 0 {
        return Err(refused(format!(
            "system repository profiles ancestor `{}` is owned by uid {uid}, expected uid 0",
            path.display()
        )));
    }
    if mode & 0o022 != 0 {
        return Err(refused(format!(
            "system repository profiles ancestor `{}` has mode {:04o} (must not be group/world-writable)",
            path.display(),
            mode & 0o7777
        )));
    }
    Ok(())
}

/// Validate the configured directory and its entire original ancestor chain BEFORE
/// canonicalization. Returns `Ok(None)` ONLY when the optional directory (or a
/// genuinely absent real parent directory) does not exist (`ErrorKind::NotFound`).
/// Dangling symlinks, symlinked ancestors, symlink loops, non-directories, `EACCES`,
/// wrong ownership, and group/world-writable modes all fail closed.
fn resolve_admitted_dir(dir: &Path, policy: OwnershipPolicy) -> Result<Option<PathBuf>> {
    if !dir.is_absolute() {
        return Err(refused(format!(
            "system repository profiles path `{}` must be an absolute path",
            dir.display()
        )));
    }
    let mut components: Vec<&OsStr> = Vec::new();
    for component in dir.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => components.push(part),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(refused(format!(
                    "system repository profiles path `{}` must not contain relative or non-canonical components",
                    dir.display()
                )));
            }
        }
    }
    if components.is_empty() {
        return Err(refused(format!(
            "system repository profiles path `{}` cannot be filesystem root",
            dir.display()
        )));
    }

    if policy.check_ancestors_root {
        let root_meta = fs::symlink_metadata("/").map_err(refused)?;
        if root_meta.file_type().is_symlink()
            || !root_meta.is_dir()
            || root_meta.uid() != 0
            || root_meta.mode() & 0o022 != 0
        {
            return Err(refused(
                "system repository profiles root `/` must be root-owned and non-group/world-writable",
            ));
        }
    }

    let mut walked = PathBuf::from("/");
    for (idx, component) in components.iter().enumerate() {
        let is_final = idx + 1 == components.len();
        let candidate = walked.join(component);
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(refused(format!(
                    "cannot inspect system repository profiles path `{}`: {err}",
                    candidate.display()
                )));
            }
        };

        if meta.file_type().is_symlink() {
            if !is_final
                && idx == 0
                && let Some(alias_target) =
                    resolve_macos_system_alias(&candidate, &meta, component, policy)?
            {
                walked = alias_target;
                continue;
            }
            return Err(refused(format!(
                "system repository profiles path `{}` must be a real directory, not a symlink",
                candidate.display()
            )));
        }

        if !meta.is_dir() {
            return Err(refused(format!(
                "system repository profiles path `{}` must be a real directory",
                candidate.display()
            )));
        }

        if is_final {
            if meta.uid() != policy.required_uid {
                return Err(refused(format!(
                    "system repository profiles directory `{}` is owned by uid {}, expected uid {}",
                    candidate.display(),
                    meta.uid(),
                    policy.required_uid
                )));
            }
            if meta.mode() & 0o022 != 0 {
                return Err(refused(format!(
                    "system repository profiles directory `{}` has mode {:04o} (must not be group/world-writable)",
                    candidate.display(),
                    meta.mode() & 0o7777
                )));
            }
        } else if policy.check_ancestors_root {
            validate_root_ancestor(&candidate, meta.uid(), meta.mode())?;
        }

        walked = candidate;
    }

    Ok(Some(walked))
}

fn load_repositories_at(
    dir: &Path,
    policy: OwnershipPolicy,
) -> Result<BTreeMap<String, local_git::Configuration>> {
    let Some(admitted_dir) = resolve_admitted_dir(dir, policy)? else {
        return Ok(BTreeMap::new());
    };
    load_repositories_from_dir(&admitted_dir, policy)
}

fn validate_slug(slug: &str, path: &Path) -> Result<()> {
    if !readonly_connectors::valid_repo_slug(slug) {
        return Err(refused(format!(
            "repository profile `{}` has invalid slug `{slug}` (expected `owner/repo`)",
            path.display()
        )));
    }
    Ok(())
}

fn open_owned_regular_file(path: &Path, policy: OwnershipPolicy) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
        .open(path)
        .map_err(|err| {
            refused(format!(
                "opening repository profile `{}`: {err}",
                path.display()
            ))
        })?;
    let meta = file.metadata().map_err(|err| {
        refused(format!(
            "stat repository profile `{}`: {err}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(refused(format!(
            "repository profile `{}` must be a regular non-symlink file",
            path.display()
        )));
    }
    if meta.uid() != policy.required_uid {
        return Err(refused(format!(
            "repository profile `{}` is owned by uid {}, expected uid {}",
            path.display(),
            meta.uid(),
            policy.required_uid
        )));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "repository profile `{}` has mode {:04o} (must have no group/other write bits)",
            path.display(),
            meta.mode() & 0o7777
        )));
    }
    Ok(file)
}

fn collect_toml_paths(
    entries: impl IntoIterator<Item = io::Result<PathBuf>>,
) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(|err| {
            refused(format!(
                "reading repository profiles directory entry failed: {err}"
            ))
        })?;
        if path.extension().is_some_and(|ext| ext == "toml") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn load_repositories_from_entries(
    entries: impl IntoIterator<Item = io::Result<PathBuf>>,
    policy: OwnershipPolicy,
) -> Result<BTreeMap<String, local_git::Configuration>> {
    let entries = collect_toml_paths(entries)?;

    let mut loaded: BTreeMap<String, local_git::Configuration> = BTreeMap::new();
    let mut sources: BTreeMap<String, PathBuf> = BTreeMap::new();
    for path in entries {
        let raw = text(open_owned_regular_file(&path, policy)?)?;
        let profile: RepositoryProfile = toml::from_str(&raw).map_err(|err| {
            refused(format!(
                "invalid repository profile `{}`: {err}",
                path.display()
            ))
        })?;
        if profile.schema != REPOSITORY_PROFILE_SCHEMA {
            return Err(refused(format!(
                "repository profile `{}` has unsupported schema `{}` (expected `{REPOSITORY_PROFILE_SCHEMA}`)",
                path.display(),
                profile.schema
            )));
        }
        validate_slug(&profile.slug, &path)?;
        if let Some(previous) = sources.get(&profile.slug) {
            return Err(refused(format!(
                "duplicate repository profile slug `{}` in `{}` and `{}`",
                profile.slug,
                previous.display(),
                path.display()
            )));
        }
        sources.insert(profile.slug.clone(), path);
        let (slug, cfg) = profile.into_local_git();
        loaded.insert(slug, cfg);
    }
    Ok(loaded)
}

fn load_repositories_from_dir(
    dir: &Path,
    policy: OwnershipPolicy,
) -> Result<BTreeMap<String, local_git::Configuration>> {
    let iter = fs::read_dir(dir)
        .map_err(|err| {
            refused(format!(
                "reading repository profiles directory `{}`: {err}",
                dir.display()
            ))
        })?
        .map(|entry| entry.map(|e| e.path()));
    load_repositories_from_entries(iter, policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn write_profile(dir: &Path, file: &str, body: &str) -> PathBuf {
        let path = dir.join(file);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    }

    #[test]
    fn loads_multiple_repository_drop_ins_and_rejects_duplicates_and_bad_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repositories.d");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let policy = OwnershipPolicy::current_user();

        write_profile(
            &dir,
            "01-alpha.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/alpha"
repository = "/tmp/alpha"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
        );
        write_profile(
            &dir,
            "02-beta.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/beta"
repository = "/tmp/beta"
git = "/usr/bin/git"
branches = ["main", "release"]
changed_paths = ["crates/"]
"#,
        );

        let loaded = load_repositories_at(&dir, policy).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["org/alpha"].repository(), Path::new("/tmp/alpha"));
        assert_eq!(loaded["org/beta"].repository(), Path::new("/tmp/beta"));

        // Duplicate slug across two files is refused fail-closed.
        let dup = write_profile(
            &dir,
            "03-dup.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/alpha"
repository = "/tmp/shadow"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
        );
        let err = load_repositories_at(&dir, policy)
            .err()
            .expect("expected duplicate slug refusal");
        assert!(
            err.message.contains("duplicate repository profile slug"),
            "{}",
            err.message
        );
        fs::remove_file(dup).unwrap();

        // Group-writable drop-in file is refused fail-closed.
        let writable = write_profile(
            &dir,
            "04-writable.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/writable"
repository = "/tmp/writable"
git = "/usr/bin/git"
"#,
        );
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o664)).unwrap();
        let perm_err = load_repositories_at(&dir, policy)
            .err()
            .expect("expected writable drop-in refusal");
        assert!(
            perm_err.message.contains("no group/other write bits"),
            "{}",
            perm_err.message
        );
        fs::remove_file(writable).unwrap();

        // Invalid schema is refused.
        let bad_schema = write_profile(
            &dir,
            "05-bad.toml",
            r#"
schema = "af/repository-profile@99"
slug = "org/bad"
repository = "/tmp/bad"
git = "/usr/bin/git"
"#,
        );
        let schema_err = load_repositories_at(&dir, policy)
            .err()
            .expect("expected bad schema refusal");
        assert!(
            schema_err.message.contains("unsupported schema"),
            "{}",
            schema_err.message
        );
        fs::remove_file(bad_schema).unwrap();

        // Unknown fields are refused fail-closed (`deny_unknown_fields`).
        let unknown = write_profile(
            &dir,
            "06-unknown.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/unknown"
repository = "/tmp/unknown"
git = "/usr/bin/git"
unexpected_flag = true
"#,
        );
        let unknown_err = load_repositories_at(&dir, policy)
            .err()
            .expect("expected unknown field refusal");
        assert!(
            unknown_err.message.contains("unknown field"),
            "{}",
            unknown_err.message
        );
        fs::remove_file(unknown).unwrap();
    }

    #[test]
    fn rejects_symlinks_dangling_links_linked_ancestors_writable_dirs_and_eacces() {
        let temp = tempfile::tempdir().unwrap();
        let policy = OwnershipPolicy::current_user();

        // 1. Genuinely absent directory returns empty map.
        let absent = temp.path().join("does-not-exist/repositories.d");
        assert!(load_repositories_at(&absent, policy).unwrap().is_empty());

        // 2. Dangling repositories.d symlink fails closed (never treated as absent).
        let dangling = temp.path().join("dangling.d");
        symlink(temp.path().join("nonexistent-target"), &dangling).unwrap();
        let err = load_repositories_at(&dangling, policy)
            .err()
            .expect("dangling symlink must be refused");
        assert!(err.message.contains("not a symlink"), "{}", err.message);

        // 3. Symlink loop fails closed.
        let loop_a = temp.path().join("loop-a");
        let loop_b = temp.path().join("loop-b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();
        let err = load_repositories_at(&loop_a, policy)
            .err()
            .expect("symlink loop must be refused");
        assert!(err.message.contains("not a symlink"), "{}", err.message);

        // 4. Live symlinked repositories.d directory fails closed.
        let real_dir = temp.path().join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let live_link = temp.path().join("linked.d");
        symlink(&real_dir, &live_link).unwrap();
        let err = load_repositories_at(&live_link, policy)
            .err()
            .expect("symlinked repositories.d must be refused");
        assert!(err.message.contains("not a symlink"), "{}", err.message);

        // 5. Symlinked ancestor directory (even pointing to a valid real dir) fails closed.
        let real_parent = temp.path().join("real-parent");
        let nested_repos = real_parent.join("repositories.d");
        fs::create_dir_all(&nested_repos).unwrap();
        fs::set_permissions(&real_parent, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&nested_repos, fs::Permissions::from_mode(0o755)).unwrap();
        let linked_parent = temp.path().join("linked-parent");
        symlink(&real_parent, &linked_parent).unwrap();
        let err = load_repositories_at(&linked_parent.join("repositories.d"), policy)
            .err()
            .expect("symlinked ancestor must be refused");
        assert!(err.message.contains("not a symlink"), "{}", err.message);

        // 6. Dangling symlinked ancestor fails closed (never swallowed as NotFound).
        let dangling_parent = temp.path().join("dangling-parent");
        symlink(temp.path().join("missing-parent-target"), &dangling_parent).unwrap();
        let err = load_repositories_at(&dangling_parent.join("repositories.d"), policy)
            .err()
            .expect("dangling ancestor symlink must be refused");
        assert!(err.message.contains("not a symlink"), "{}", err.message);

        // 7. Group/world-writable repositories.d directory fails closed.
        let writable_dir = temp.path().join("writable.d");
        fs::create_dir(&writable_dir).unwrap();
        fs::set_permissions(&writable_dir, fs::Permissions::from_mode(0o775)).unwrap();
        let err = load_repositories_at(&writable_dir, policy)
            .err()
            .expect("group-writable repositories.d must be refused");
        assert!(
            err.message.contains("group/world-writable"),
            "{}",
            err.message
        );
        fs::set_permissions(&writable_dir, fs::Permissions::from_mode(0o755)).unwrap();

        // 8. Symlinked .toml file inside repositories.d fails closed (O_NOFOLLOW).
        let outside = write_profile(
            temp.path(),
            "outside.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/outside"
repository = "/tmp/outside"
git = "/usr/bin/git"
"#,
        );
        symlink(&outside, writable_dir.join("01-link.toml")).unwrap();
        let err = load_repositories_at(&writable_dir, policy)
            .err()
            .expect("symlinked .toml drop-in must be refused");
        assert!(
            err.message.contains("opening repository profile"),
            "{}",
            err.message
        );
        fs::remove_file(writable_dir.join("01-link.toml")).unwrap();

        // 9. EACCES on unreadable parent directory fails closed (not treated as absent),
        //    and production OwnershipPolicy::root() enforces uid 0 on dir & file.
        let root = OwnershipPolicy::root();
        assert_eq!(root.required_uid, 0);
        assert!(root.check_ancestors_root);
        let parent = temp.path().canonicalize().unwrap();
        // Exercise the ancestor check with a root-owned sticky, world-writable mode
        // even when the host places its temporary directory under a private parent.
        let err = validate_root_ancestor(&parent, 0, 0o1777).unwrap_err();
        assert_eq!(
            err.message,
            format!(
                "system repository profiles ancestor `{}` has mode 1777 (must not be group/world-writable)",
                parent.display()
            )
        );

        let uid = nix::unistd::geteuid().as_raw();
        if uid != 0 {
            let locked_parent = temp.path().join("locked-parent");
            fs::create_dir(&locked_parent).unwrap();
            fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).unwrap();
            let err = load_repositories_at(&locked_parent.join("repositories.d"), policy)
                .err()
                .expect("EACCES lookup must fail closed");
            assert!(err.message.contains("cannot inspect"), "{}", err.message);
            fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700)).unwrap();

            // The full root policy refuses the first untrusted ancestor. A sticky
            // temporary directory can precede the fixture's non-root owner.
            let subject = parent.join("writable.d");
            let ancestors: Vec<_> = parent.ancestors().collect();
            let expected = ancestors
                .into_iter()
                .rev()
                .find_map(|ancestor| {
                    let metadata = fs::symlink_metadata(ancestor).unwrap();
                    let owner = metadata.uid();
                    let mode = metadata.mode() & 0o7777;
                    if ancestor == Path::new("/") && (owner != 0 || mode & 0o022 != 0) {
                        Some("system repository profiles root `/` must be root-owned and non-group/world-writable".to_owned())
                    } else if owner != 0 {
                        Some(format!(
                            "system repository profiles ancestor `{}` is owned by uid {owner}, expected uid 0",
                            ancestor.display()
                        ))
                    } else if mode & 0o022 != 0 {
                        Some(format!(
                            "system repository profiles ancestor `{}` has mode {mode:04o} (must not be group/world-writable)",
                            ancestor.display()
                        ))
                    } else {
                        None
                    }
                })
                .expect("a non-root fixture must have an untrusted ancestor");
            let err = load_repositories_at(&subject, root)
                .err()
                .expect("production root policy must refuse an untrusted ancestor");
            assert_eq!(err.message, expected);

            // Isolate the subject check while retaining the production uid requirement.
            let dir_err = load_repositories_at(
                &subject,
                OwnershipPolicy {
                    check_ancestors_root: false,
                    ..root
                },
            )
            .err()
            .expect("root uid requirement must refuse a non-root directory");
            assert_eq!(
                dir_err.message,
                format!(
                    "system repository profiles directory `{}` is owned by uid {uid}, expected uid 0",
                    subject.display()
                )
            );
            let file_path = write_profile(
                &writable_dir,
                "01-nonroot.toml",
                r#"
schema = "af/repository-profile@1"
slug = "org/nonroot"
repository = "/tmp/nonroot"
git = "/usr/bin/git"
"#,
            );
            let file_err = open_owned_regular_file(&file_path, root)
                .expect_err("production root policy must refuse non-root file");
            assert_eq!(
                file_err.message,
                format!(
                    "repository profile `{}` is owned by uid {uid}, expected uid 0",
                    file_path.display()
                )
            );
        }
    }

    #[test]
    fn rejects_invalid_slugs_and_propagates_read_dir_errors_and_matches_adapter_digest() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repositories.d");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let policy = OwnershipPolicy::current_user();

        for bad_slug in [
            "",
            "no-slash",
            "/repo",
            "owner/",
            "a/b/c",
            "org/team/repo",
            "org//repo",
            "../etc",
            "owner/..",
            "./repo",
            "owner/.",
            "owner/repo?x=1",
            "a:b/c",
            "owner/re po",
            "owner/repo\n",
        ] {
            let file = write_profile(
                &dir,
                "bad.toml",
                &format!(
                    "schema = \"af/repository-profile@1\"\nslug = {bad_slug:?}\nrepository = \"/tmp/r\"\ngit = \"/usr/bin/git\"\n"
                ),
            );
            let err = load_repositories_at(&dir, policy)
                .err()
                .unwrap_or_else(|| panic!("slug `{bad_slug}` must be refused"));
            assert!(
                err.message.contains("invalid slug"),
                "slug `{bad_slug}`: {}",
                err.message
            );
            fs::remove_file(file).unwrap();
        }

        // Failing directory-entry iterator after a valid entry must fail closed (no partial load).
        let valid = write_profile(
            &dir,
            "01-valid.toml",
            r#"
schema = "af/repository-profile@1"
slug = "org/valid"
repository = "/tmp/valid"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
        );
        let partial_err = load_repositories_from_entries(
            [
                Ok(valid.clone()),
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected read_dir failure",
                )),
            ],
            policy,
        )
        .err()
        .expect("read_dir error must fail closed without returning partial results");
        assert!(
            partial_err.message.contains("injected read_dir failure"),
            "{}",
            partial_err.message
        );

        // Adapter digest parity: drop-in configuration produces the exact same OperationPin
        // and adapter_digest as an identical `[execution.local_repositories]` entry.
        let loaded = load_repositories_at(&dir, policy).unwrap();
        let inline: local_git::Configuration = toml::from_str(
            r#"
repository = "/tmp/valid"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/"]
"#,
        )
        .unwrap();
        let dropin_pin = loaded["org/valid"]
            .declaration("org/valid", local_git::CHECKOUT)
            .unwrap();
        let inline_pin = inline
            .declaration("org/valid", local_git::CHECKOUT)
            .unwrap();
        assert_eq!(dropin_pin, inline_pin);
    }
}
