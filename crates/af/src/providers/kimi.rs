//! Token-free Kimi profile readiness and model discovery.

use super::installation::{BoundedRun, run_bounded_checked};
use super::login_probe::{AuthenticationProbe, LoginAnswer, LoginProbe};
use super::{
    PROBE_TIMEOUT, ProviderSpec, check_task_probe_control, models, validate_private_auth_directory,
};
use af_runner_kimi_cli::{Profile, configured_models};
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

pub(super) fn profile(spec: &ProviderSpec) -> Result<Profile, String> {
    let auth = spec
        .auth_dir
        .as_deref()
        .ok_or("Kimi auth directory missing")?;
    validate_private_auth_directory(auth)?;
    Profile::stage(auth).map_err(|error| {
        let detail = error.to_string();
        if detail.contains(&auth.display().to_string()) {
            format!("Cannot stage Kimi profile: {detail}")
        } else {
            format!("Cannot stage Kimi profile {}: {detail}", auth.display())
        }
    })
}

pub(super) fn probe_login(probe: &LoginProbe<'_>) -> Result<LoginAnswer, AuthenticationProbe> {
    let deadline = probe.cap.and_then(|cap| Instant::now().checked_add(cap));
    if probe.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Kimi profile check cancelled".to_owned().into());
    }
    check_task_probe_control(deadline, probe.cancelled)?;
    let auth_type = profile(probe.spec)?.authentication_method()?;
    check_task_probe_control(deadline, probe.cancelled)?;
    Ok(LoginAnswer::Session {
        auth_type,
        subscription: "-".into(),
    })
}

pub(super) fn catalog(
    program: &Path,
    spec: &ProviderSpec,
    probe_path: &OsStr,
    cancelled: &AtomicBool,
) -> Result<models::CatalogReport, String> {
    check_task_probe_control(None, cancelled)?;
    let profile = profile(spec)?;
    let mut catalog = configured_models(&profile)?;
    let skipped = catalog
        .models
        .len()
        .saturating_sub(models::MAX_CATALOG_MODELS);
    catalog.models.truncate(models::MAX_CATALOG_MODELS);
    let staged = ProviderSpec {
        auth_dir: Some(profile.auth_dir()),
        explicit_selector: true,
        ..spec.clone()
    };
    profile.lock_oauth()?;
    match run_bounded_checked(
        program,
        &["provider", "list"],
        &staged,
        probe_path,
        cancelled,
        None,
        PROBE_TIMEOUT,
        || profile.verify_source(),
    ) {
        BoundedRun::Exited { status, .. } if status.success() => Ok(models::CatalogReport {
            source: spec.kind.descriptor().catalog_source,
            version: None,
            fetched_at: None,
            catalog,
            skipped,
        }),
        BoundedRun::GaveUp(reason) => Err(format!("Kimi provider list {reason}")),
        BoundedRun::Unstartable(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            Err(error.to_string())
        }
        _ => Err("Kimi provider list failed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{ProviderKind, fixture_fs, installation::BEFORE_BOUNDED_SPAWN};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn catalog_refuses_oauth_replacement_at_spawn_admission() {
        let fixture = fixture_fs::tempdir().unwrap();
        let auth = fixture.path().join("profile");
        let oauth = auth.join("oauth");
        fixture_fs::create_dir_all(&oauth).unwrap();
        let program = fixture.path().join("kimi");
        // Put the marker outside the disposable profile so its cleanup cannot hide a launch.
        let marker = fixture.path().join("launched");
        fixture_fs::write(
            &program,
            "#!/bin/sh\n[ \"$*\" = 'provider list' ] || exit 1\nprintf launched > \"${0%/*}/launched\"\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let spec = ProviderSpec {
            id: "kimi-catalog-fixture".into(),
            kind: ProviderKind::Kimi,
            auth_dir: Some(auth.clone()),
            explicit_selector: true,
            registry_declared: true,
            source: "fixture".into(),
            pi: None,
        };
        BEFORE_BOUNDED_SPAWN.with(|hook| {
            hook.replace(Some(Box::new(move || {
                let competing = Profile::stage(&auth).unwrap();
                assert!(competing.lock_oauth().is_err());
                fs::rename(&oauth, auth.join("previous-oauth")).unwrap();
                fixture_fs::create_dir(&oauth).unwrap();
            })));
        });
        let probe_path = OsStr::new("/usr/bin:/bin");
        let cancelled = AtomicBool::new(false);
        let error = catalog(&program, &spec, probe_path, &cancelled)
            .err()
            .unwrap();
        assert!(
            error.contains("OAuth directory changed after staging"),
            "{error}"
        );
        assert!(!marker.exists());
        assert!(catalog(&program, &spec, probe_path, &cancelled).is_ok());
        assert!(marker.exists());
    }
}
