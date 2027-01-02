use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const RECIPE: &str = "@af/review/quick_pr_check";
const SOURCE: &str = include_str!("../../../afl-lang/tests/fixtures/quickstart.afl");
const SIMULATION: &str = include_str!("quickstart/quick-pr-check.sim.json");

pub(super) fn directory(file: &Path) -> &Path {
    file.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(super) fn init(file: &Path, recipe: &str) -> Result<Vec<PathBuf>, String> {
    if recipe != RECIPE {
        return Err(format!("unknown AFL recipe `{recipe}`"));
    }
    if file.extension().and_then(|extension| extension.to_str()) != Some("afl") {
        return Err("quickstart destination must have an .afl extension".into());
    }
    let parent = directory(file);
    let mut suite = OsString::from(file.file_name().expect("validated filename"));
    suite.push(".sim.json");

    let lock = afl_ir::package::starter_lock(SOURCE).map_err(|error| error.to_string())?;
    let mut simulation: serde_json::Value =
        serde_json::from_str(SIMULATION).expect("embedded quickstart suite parses");
    simulation["scenario"] = serde_json::json!(
        file.file_name()
            .and_then(|name| name.to_str())
            .ok_or("quickstart filename must be UTF-8")?
    );
    let mut simulation = serde_json::to_vec_pretty(&simulation).expect("suite serializes");
    simulation.push(b'\n');
    let files = [
        (file.to_path_buf(), SOURCE.as_bytes()),
        (parent.join(suite), simulation.as_slice()),
        (
            parent.join("afl.env.example.toml"),
            include_bytes!("quickstart/afl.env.example.toml").as_slice(),
        ),
        (
            parent.join("afl-policy.example.toml"),
            include_bytes!("quickstart/afl-policy.example.toml").as_slice(),
        ),
        (
            parent.join("afl-trust.example.toml"),
            include_bytes!("quickstart/afl-trust.example.toml").as_slice(),
        ),
        (parent.join("afl.lock"), lock.as_slice()),
    ];
    for (path, _) in &files {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(format!("destination already exists: {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        }
    }
    // Stage all bytes before publishing any file. Each publish independently
    // refuses concurrent conflicts and never overwrites an existing destination.
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let staged = files
        .iter()
        .map(|(_, bytes)| stage(parent, bytes))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|error| format!("cannot stage quickstart in {}: {error}", parent.display()))?;
    let mut created = Vec::new();
    for ((path, _), staged) in files.into_iter().zip(staged) {
        staged
            .persist_noclobber(&path)
            .map_err(|error| format!("cannot create {}: {}", path.display(), error.error))?;
        created.push(path);
    }
    Ok(created)
}

pub(super) fn init_autonomous(
    root: &Path,
    repository: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    let repo_slug = repository.unwrap_or("example/my-service");
    let project_toml = format!(
        "schema = \"af/project@1\"\n\
project_id = \"{repo_slug}\"\n\
repository = \"{repo_slug}\"\n\
default_branch = \"main\"\n\
trust_file = \".af/trust.toml\"\n\
schedules_file = \".af/schedules.toml\"\n\
workflows_dir = \".af/workflows\"\n\
canary_enabled = false\n"
    );
    afl_engine::scheduler::ProjectConfig::parse_toml(&project_toml)
        .map_err(|err| format!("invalid repository `{repo_slug}`: {err}"))?;

    let schedules_toml = "\
# Generic Self-Improving SDLC schedule template (af/schedules@1).
# Confirm initial rolling budget ceilings with the repository owner before signing `.af/trust.toml`.
schema = \"af/schedules@1\"

[defaults]
max_concurrent = 1
cooldown = \"15m\"

[[triggers]]
id = \"green-ci\"
workflow = \".af/workflows/green_ci.afl\"
cron = \"*/20 * * * *\"
timezone = \"UTC\"
events = [\"check_suite.completed:failure\"]
max_concurrent = 1
cooldown = \"10m\"
rolling_budget = { window = \"24h\", max_runs = 24, max_cost_usd = 25 }
circuit_breaker = { consecutive_failures = 3, pause_for = \"2h\", notify_owner = true }

[[triggers]]
id = \"flaky-test-autofixer\"
workflow = \".af/workflows/flaky_test_autofixer.afl\"
cron = \"0 */4 * * *\"
timezone = \"UTC\"
max_concurrent = 2
cooldown = \"30m\"
rolling_budget = { window = \"24h\", max_runs = 6, max_cost_usd = 40 }
circuit_breaker = { consecutive_failures = 3, pause_for = \"12h\", notify_owner = true }

[[triggers]]
id = \"bugfix\"
workflow = \".af/workflows/bugfix.afl\"
cron = \"*/30 * * * *\"
timezone = \"UTC\"
events = [\"issues.labeled:bug+af-auto\"]
max_concurrent = 3
cooldown = \"15m\"
rolling_budget = { window = \"24h\", max_runs = 15, max_cost_usd = 80 }
circuit_breaker = { consecutive_failures = 4, pause_for = \"6h\", notify_owner = true }

[[triggers]]
id = \"implement\"
workflow = \".af/workflows/implement.afl\"
cron = \"0 */2 * * *\"
timezone = \"UTC\"
events = [\"issues.labeled:feature+af-auto\"]
max_concurrent = 2
cooldown = \"30m\"
rolling_budget = { window = \"24h\", max_runs = 8, max_cost_usd = 120 }
circuit_breaker = { consecutive_failures = 3, pause_for = \"12h\", notify_owner = true }

[[triggers]]
id = \"workflow-meta-improve\"
workflow = \".af/workflows/workflow_meta_improve.afl\"
cron = \"0 3 * * *\"
timezone = \"UTC\"
max_concurrent = 1
cooldown = \"12h\"
rolling_budget = { window = \"7d\", max_runs = 7, max_cost_usd = 100 }
circuit_breaker = { consecutive_rollbacks = 2, pause_for = \"7d\", notify_owner = true }
";
    afl_engine::scheduler::SchedulesConfig::parse_toml(schedules_toml)
        .map_err(|err| format!("internal error: template schedules invalid: {err}"))?;

    let trust_example = format!(
        "# Example afl-trust/2 Standing Autonomy Grant template.\n\
# Owner must confirm exact rolling budget caps (TBD) and sign this file offline\n\
# before copying to `.af/trust.toml`.\n\
schema = \"afl-trust/2\"\n\
serial = 1\n\
expires_at = \"2099-12-01T00:00:00Z\"\n\
\n\
[standing_autonomy.green_ci]\n\
repositories = [\"{repo_slug}\"]\n\
allowed_ops = [\"@af/git@1.merge@1\", \"@af/github@2.merge_cas@2\"]\n\
ring0_protected_paths = [\".af/trust.toml\", \".github/workflows/**\"]\n\
allow_auto_merge = true\n\
allow_ring1_self_edit = false\n\
max_token_ttl_secs = 900\n\
\n\
[standing_autonomy.green_ci.rolling_budget]\n\
window_secs = 86400\n\
max_runs = 24\n\
max_tokens = 2000000\n\
max_cost_microusd = 25000000\n\
\n\
[standing_autonomy.green_ci.circuit_breaker]\n\
consecutive_failures = 3\n\
consecutive_rollbacks = 1\n\
pause_secs = 7200\n\
notify_owner = true\n"
    );

    let af_dir = root.join(".af");
    let wf_dir = af_dir.join("workflows");
    let wf_stub = |name: &str, role: &str| -> Vec<u8> {
        format!(
            "// Starter autonomous SDLC workflow template: {name}\n\
// Role: {role}\n\
// Customize steps and run `af lang check` + `af lang test` before enabling triggers.\n"
        )
        .into_bytes()
    };

    let files: Vec<(PathBuf, Vec<u8>)> = vec![
        (af_dir.join("project.toml"), project_toml.into_bytes()),
        (
            af_dir.join("schedules.toml"),
            schedules_toml.as_bytes().to_vec(),
        ),
        (
            af_dir.join("trust.example.toml"),
            trust_example.into_bytes(),
        ),
        (
            wf_dir.join("green_ci.afl"),
            wf_stub(
                "green_ci",
                "Keep default branch CI green via minimal fix or revert PRs",
            ),
        ),
        (
            wf_dir.join("flaky_test_autofixer.afl"),
            wf_stub(
                "flaky_test_autofixer",
                "Reproduce, isolate, and fix recurring flaky tests",
            ),
        ),
        (
            wf_dir.join("bugfix.afl"),
            wf_stub(
                "bugfix",
                "Claim bug+af-auto issues, add failing regression test, fix, and open PR",
            ),
        ),
        (
            wf_dir.join("implement.afl"),
            wf_stub(
                "implement",
                "Claim feature+af-auto issues and implement incrementally with tests",
            ),
        ),
        (
            wf_dir.join("workflow_meta_improve.afl"),
            wf_stub(
                "workflow_meta_improve",
                "Ring-2 workflow optimizer gated by sealed HoldoutCorpus Pareto checks",
            ),
        ),
    ];

    for (path, _) in &files {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(format!("destination already exists: {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        }
    }
    fs::create_dir_all(&wf_dir)
        .map_err(|error| format!("cannot create {}: {error}", wf_dir.display()))?;
    let mut staged_files = Vec::with_capacity(files.len());
    for (path, bytes) in &files {
        let parent = directory(path);
        staged_files.push((
            path.clone(),
            stage(parent, bytes)
                .map_err(|error| format!("cannot stage {}: {error}", path.display()))?,
        ));
    }
    let mut created = Vec::with_capacity(staged_files.len());
    for (path, staged) in staged_files {
        staged
            .persist_noclobber(&path)
            .map_err(|error| format!("cannot create {}: {}", path.display(), error.error))?;
        created.push(path);
    }
    Ok(created)
}

pub(super) fn write_lock(file: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let parent = directory(file);
    let lock = parent.join("afl.lock");
    stage(parent, bytes)?.persist(&lock)?;
    Ok(lock)
}

fn stage(parent: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_autonomous_scaffolds_valid_project_and_schedules_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let created = init_autonomous(dir.path(), Some("acme/service")).unwrap();
        assert_eq!(created.len(), 8);

        let proj_raw = fs::read_to_string(dir.path().join(".af/project.toml")).unwrap();
        let proj = afl_engine::scheduler::ProjectConfig::parse_toml(&proj_raw).unwrap();
        assert_eq!(proj.project_id, "acme/service");

        let sched_raw = fs::read_to_string(dir.path().join(".af/schedules.toml")).unwrap();
        let sched = afl_engine::scheduler::SchedulesConfig::parse_toml(&sched_raw).unwrap();
        assert_eq!(sched.triggers.len(), 5);

        let err = init_autonomous(dir.path(), Some("acme/service")).unwrap_err();
        assert!(err.contains("destination already exists"));
    }
}
