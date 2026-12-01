use super::*;
use crate::{KimiWorker, configured_models};
use af_runner::task::{WorkerModelAdapter, WorkerRequest};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

struct Fixture {
    _root: tempfile::TempDir,
    auth_dir: PathBuf,
    workdir: PathBuf,
    worker: KimiWorker,
    cas: Cas,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let auth_dir = root.path().join("auth");
        fs::create_dir_all(auth_dir.join("credentials")).unwrap();
        fs::create_dir(auth_dir.join("oauth")).unwrap();
        fs::write(auth_dir.join("device_id"), "device").unwrap();
        fs::write(
            auth_dir.join("credentials/selected.json"),
            r#"{"access_token":"old","refresh_token":"one"}"#,
        )
        .unwrap();
        fs::write(
            auth_dir.join("config.toml"),
            "[providers.fixture]\ntype = 'kimi'\noauth = { storage = 'file', key = 'oauth/selected' }\n[models.'kimi-code/k3.1-pro']\nprovider = 'fixture'\nmodel = 'k3.1-pro'\n",
        )
        .unwrap();
        let program = root.path().join("kimi");
        fs::write(&program, include_bytes!("fixture.py")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let workdir = root.path().join("workspace");
        fs::create_dir(&workdir).unwrap();
        fs::write(workdir.join("tracked.txt"), "original").unwrap();
        fs::write(root.path().join("outside"), "outside").unwrap();
        symlink(root.path(), workdir.join("escape")).unwrap();
        let profile = Profile::stage(&auth_dir).unwrap();
        let model = configured_models(&profile).unwrap().models.remove(0).id;
        let worker = KimiWorker::new(program.to_str().unwrap().into(), auth_dir.clone(), model);
        let cas = Cas::open(root.path().join("cas")).unwrap();
        Self {
            _root: root,
            auth_dir,
            workdir,
            worker,
            cas,
        }
    }

    fn invoke(
        &self,
        access: WorkerAccess,
        case: &str,
        timeout: Duration,
        cancellation: Option<&AtomicBool>,
    ) -> ModelWorkerReturn {
        let request = WorkerRequest::new(
            "Run the fixture.",
            Default::default(),
            Vec::new(),
            [("report".into(), json!({"type": "string"}))].into(),
        );
        self.worker.invoke(
            &self.cas,
            &self.workdir,
            request.rendered().unwrap(),
            timeout,
            access,
            cancellation,
            &[
                ("HOME".into(), "/must-not-use".into()),
                ("KIMI_CODE_HOME".into(), "/must-not-use".into()),
                ("AF_FIXTURE_CASE".into(), case.into()),
            ],
        )
    }
}

#[test]
fn worker_approves_only_admitted_tools_and_paths() {
    for (access, case, edited, checked) in [
        (WorkerAccess::WriteSource, "write", true, false),
        (WorkerAccess::ExecuteChecks, "checks", false, true),
        (WorkerAccess::WriteSourceWithShell, "both", true, true),
    ] {
        let fixture = Fixture::new();
        let result = fixture.invoke(access, case, Duration::from_secs(15), None);
        assert_eq!(
            result.message.unwrap(),
            br#"{"schema":"af.worker-reply/1","outputs":{"report":["answer"]}}"#,
            "{case}"
        );
        assert_eq!(
            result.usage.map(|usage| usage.chargeable_tokens),
            (checked && edited).then_some(8_u128.into())
        );
        assert_eq!(
            fs::read_to_string(fixture.workdir.join("tracked.txt")).unwrap(),
            if edited { "edited" } else { "original" }
        );
        assert_eq!(fixture.workdir.join("checks-ran").exists(), checked);
        assert_eq!(
            fs::read_to_string(fixture.workdir.join("../outside")).unwrap(),
            "outside"
        );
        assert!(!fixture.auth_dir.join("sessions").exists());
    }
}

#[test]
fn worker_classifies_authentication_errors_without_native_payload() {
    let fixture = Fixture::new();
    let result = fixture.invoke(
        WorkerAccess::WriteSource,
        "auth",
        Duration::from_secs(15),
        None,
    );
    assert_eq!(result.native_failure, Some(NativeFailureKind::AuthRejected));
    assert_eq!(result.notes.native_failure, result.native_failure);
    assert_eq!(result.message.unwrap_err(), AUTH_REJECTED.message);
    assert_eq!(result.raw_artifact_ids.len(), 1);
    assert_eq!(
        fixture.cas.get(&result.raw_artifact_ids[0]).unwrap(),
        AUTH_REJECTED.message.as_bytes()
    );
    assert!(result.usage.is_none());
}

#[test]
fn worker_times_out_and_notifies_the_session() {
    let fixture = Fixture::new();
    let result = fixture.invoke(
        WorkerAccess::ExecuteChecks,
        "timeout",
        Duration::from_secs(2),
        None,
    );
    assert_eq!(result.message.unwrap_err(), TIMED_OUT.message);
    assert!(fixture.workdir.join("received-cancel").is_file());
}

#[test]
fn worker_cancel_notifies_the_session_before_reaping() {
    let fixture = Fixture::new();
    let cancellation = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            fixture.invoke(
                WorkerAccess::ExecuteChecks,
                "cancel",
                Duration::from_secs(15),
                Some(&cancellation),
            )
        });
        let ready = fixture.workdir.join("ready");
        while !ready.is_file() && !worker.is_finished() {
            std::thread::sleep(POLL);
        }
        cancellation.store(true, Ordering::Release);
        worker.join().unwrap()
    });
    assert_eq!(result.message.unwrap_err(), CANCELLED.message);
    assert!(fixture.workdir.join("received-cancel").is_file());
}
