//! Exercise the public CLI against the broker wire format and an authorized native Task Store.
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{common, schemas};

struct Machine {
    root: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for name in ["config", "state", "home", "bin", "tmp", "cache", "data"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn af(&self, args: &[&str]) -> Command {
        self.af_using(None, args)
    }

    fn af_using(&self, binary: Option<&Path>, args: &[&str]) -> Command {
        let default = common::af();
        let mut command = if let Some(binary) = binary {
            assert!(binary.is_absolute());
            let mut alternate = Command::new(binary);
            for (name, value) in default.get_envs() {
                if let Some(value) = value {
                    alternate.env(name, value);
                } else {
                    alternate.env_remove(name);
                }
            }
            alternate
        } else {
            default
        };
        let path = std::env::join_paths(
            std::iter::once(self.path("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        command
            .current_dir(self.root.path())
            .env("HOME", self.path("home"))
            .env("AF_TEST_WAKE_ACCOUNT_HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("TMPDIR", self.path("tmp"))
            .env("PATH", path)
            .args(args);
        command
    }

    fn origin_reader(&self, project: &Value) -> Command {
        self.origin_reader_using(None, project)
    }

    fn origin_reader_using(&self, binary: Option<&Path>, project: &Value) -> Command {
        self.af_using(
            binary,
            &[
                "cluster",
                "origin-read",
                "--scope",
                "fleet-fixture",
                "--origin",
                "project",
                "--project",
                project["project_id"].as_str().unwrap(),
                "--workspace",
                project["workspaces"][0]["label"].as_str().unwrap(),
                "--principal",
                "owner",
                "--allow-plan-decisions",
                "--state-home",
                path(&self.path("state")),
            ],
        )
    }

    fn json(&self, args: &[&str]) -> Value {
        as_json(self.af(args).output().unwrap())
    }

    fn write(&self, name: &str, value: &Value) {
        fs::write(self.path(name), serde_json::to_vec(value).unwrap()).unwrap();
    }
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn as_json(output: Output) -> Value {
    serde_json::from_str(&success(output)).unwrap()
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn require_failure(output: Output, message: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{output:?}"
    );
}

fn sqlite_bytes(file: &Path) -> Vec<u8> {
    // POSIX byte locks belong to the process. Opening and closing these files here
    // would drop any locks SQLite is holding on the same files in this test process.
    let output = Command::new("/bin/cat").arg(file).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

fn sqlite_files(state: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = fs::read_dir(state)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().unwrap();
            name.starts_with("events.sqlite")
                .then(|| (name, sqlite_bytes(&entry.path())))
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn project_for(machine: &Machine, repo: &Path) -> Value {
    as_json(
        machine
            .af(&["project", "show", "--json"])
            .current_dir(repo)
            .output()
            .unwrap(),
    )
}

// Keep a read transaction on the planned state so the later waiting transition must
// be obtained from committed WAL frames, even if the Task writer checkpoints.
fn pin_planned_database(database: &Path) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    connection
        .execute_batch("PRAGMA wal_autocheckpoint=0; BEGIN; SELECT count(*) FROM events;")
        .unwrap();
    connection
}

#[test]
fn fresh_install_and_offline_standalone() {
    let machine = Machine::new();
    let validator = schemas::validator("fleet-briefing-v3.json");
    let linked = machine.json(&["infra", "status", "--credential-ref", "inspector", "--json"]);
    schemas::valid(&schemas::validator("infra-observation-v2.json"), &linked);
    assert!(linked["lifecycle"].is_null());
    assert!(
        linked["lifecycle_unavailable"]
            .as_str()
            .unwrap()
            .contains("connected context")
    );
    assert_eq!(linked["inventory"]["discovery"], "unconfigured");
    let infra = machine.json(&["infra", "--json"]);
    schemas::valid(&validator, &infra);
    assert!(serde_json::from_value::<af_contracts::fleet::BriefingV3>(infra.clone()).is_ok());
    let mut invalid = infra.clone();
    invalid.as_object_mut().unwrap().remove("inventory");
    assert!(!validator.is_valid(&invalid));
    assert!(serde_json::from_value::<af_contracts::fleet::BriefingV3>(invalid).is_err());
    assert_eq!(infra["configured_contexts"], json!([]));
    assert_eq!(infra["discovery"], "unconfigured");
    assert_eq!(infra["next_action"]["action"], "ask_owner");
    assert!(
        infra["next_action"]["reason"]
            .as_str()
            .unwrap()
            .contains("credential reference")
    );
    let text = success(machine.af(&["infra"]).output().unwrap());
    assert!(text.contains("Next ask_owner"), "{text}");
    let cluster = machine.json(&["cluster", "--json"]);
    assert_eq!(cluster["cluster"], "unknown");
    assert_eq!(cluster["distributed_execution_ready"], false);
    let missing = machine.json(&["infra", "status", "--context", "unknown", "--json"]);
    assert_eq!(missing["context"], "unknown");
    assert!(missing["inventory"].is_null());
    assert!(machine.path("config").read_dir().unwrap().next().is_none());
    assert!(machine.path("state").read_dir().unwrap().next().is_none());

    let (repo, _) = crate::task_cli::fixture_named(machine.root.path(), "pagination");
    let planned = as_json(
        machine
            .af(&["task", "plan", "--file", "ticket.json", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    let shown = as_json(
        machine
            .af(&["task", "show", "pagination-cli", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    assert_eq!(shown["plan_id"], planned["plan_id"]);
    assert!(shown["plan_id"].is_string());

    let grant = machine.path("absent-grant");
    let wake = |host| {
        let mut command = machine.af(&[
            "task",
            "wake",
            "grant",
            "--host",
            host,
            "--session",
            "original",
            "--executable",
            "/bin/sh",
            "--grant-file",
            path(&grant),
            "pagination-cli",
        ]);
        command.current_dir(&repo);
        command
    };
    let claude = wake("claude").output().unwrap();
    if cfg!(target_os = "linux") {
        require_failure(
            claude,
            "Claude automatic wake unavailable; original-session live tests deferred; no login attempted",
        );
        #[cfg(debug_assertions)]
        require_failure(
            wake("codex")
                .env("AF_TEST_WAKE_ACCOUNT_HOME", "/")
                .output()
                .unwrap(),
            "Wake unavailable: requires Linux and an OS account with an absolute, non-root home",
        );
    } else {
        require_failure(claude, "Task wake routes currently require Linux");
    }
    assert!(!grant.exists());
}

fn planned_origin(machine: &Machine) -> (Value, PathBuf) {
    let (repo, _, _) = crate::task_planning::setup(machine.root.path(), false, false);
    as_json(
        machine
            .af(&["task", "plan", "--file", "ticket.json", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    let project = project_for(machine, &repo);
    let directory = af_project::store_directory(
        &machine.path("state"),
        project["project_id"].as_str().unwrap(),
    );
    (project, directory.join("events.sqlite"))
}

fn origin_workspace_state(project: &Value) -> &Path {
    Path::new(project["workspaces"][0]["state"].as_str().unwrap())
}

fn origin_inventory_bytes(project: &Value, database: &Path) -> u64 {
    let store = database.parent().unwrap();
    let workspace = origin_workspace_state(project);
    let project_bytes = af_sandbox::storage::allocated_bytes(store).unwrap();
    let workspace_bytes = if workspace.starts_with(store) {
        0
    } else {
        af_sandbox::storage::allocated_bytes(workspace).unwrap()
    };
    project_bytes + workspace_bytes
}

#[cfg(debug_assertions)]
fn destination_allocation_unit(machine: &Machine) -> u64 {
    let volume = nix::sys::statvfs::statvfs(&machine.path("tmp")).unwrap();
    #[allow(clippy::useless_conversion)]
    let unit = u64::from(volume.fragment_size());
    unit
}

fn require_snapshot_budget_refusal(output: Output, database: &Path) {
    assert!(output.stdout.is_empty(), "{output:?}");
    require_failure(
        output,
        &format!(
            "cannot observe {}: observation snapshot exceeds the available storage budget",
            database.display()
        ),
    );
}

#[cfg(debug_assertions)]
fn use_small_sqlite_pages(database: &Path, unit: u64) {
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA page_size=1024; VACUUM;
             CREATE TABLE fixture_padding (bytes BLOB);",
        )
        .unwrap();
    let page_size: i64 = connection
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap();
    assert_eq!(page_size, 1024);
    if fs::metadata(database).unwrap().len() % unit == 0 {
        connection
            .execute_batch("CREATE TABLE fixture_extra_page (value INTEGER);")
            .unwrap();
    }
}

fn assert_no_observation_files(machine: &Machine) {
    assert!(!af_sandbox::stale::observation_root(&machine.path("tmp")).exists());
    assert!(
        !machine
            .path("home/.local/state/af-observation-admission")
            .exists()
    );
}

#[cfg(debug_assertions)]
#[test]
fn origin_admits_small_sqlite_pages_at_independent_disk_limits() {
    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    let unit = destination_allocation_unit(&machine);
    use_small_sqlite_pages(&database, unit);
    let source = fs::metadata(&database).unwrap();
    let logical = source.len();
    let allocated = source.blocks() * 512;
    let used = origin_inventory_bytes(&project, &database);
    let before = fs::read(&database).unwrap();
    let runtime = machine.path("tmp/not-created");
    let free = 4 * 1024 * 1024;
    eprintln!(
        "Project logical={logical} allocated={allocated} unit={unit} inventory={used} free={free}"
    );
    assert_ne!(logical % unit, 0);
    assert!(allocated > logical);
    let command = |max: u64, floor: u64| {
        machine
            .origin_reader(&project)
            .env("AF_STORAGE__SANDBOX_ROOT", &runtime)
            .env("AF_TEST_FREE_BYTES", free.to_string())
            .env("AF_STORAGE__MAX_BYTES", format!("{max}B"))
            .env("AF_STORAGE__MIN_FREE_BYTES", format!("{floor}B"))
            .output()
            .unwrap()
    };
    let above_max = command(used - 1, unit);
    let below_floor = command(u64::MAX, free + 1);
    let exact_max = command(used, unit);
    let exact_floor = command(u64::MAX, free);
    let exact = command(used, free);
    let ample = command(used + free, unit);
    for (label, output) in [
        ("one byte over owned limit", &above_max),
        ("one byte below free floor", &below_floor),
        ("owned limit exact", &exact_max),
        ("free floor exact", &exact_floor),
        ("both limits exact", &exact),
        ("ample disk", &ample),
    ] {
        eprintln!(
            "{label}: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    require_snapshot_budget_refusal(above_max, &database);
    require_failure(below_floor, "free bytes below the configured floor");
    for accepted in [exact_max, exact_floor, exact, ample] {
        assert_eq!(as_json(accepted)["origin"]["tasks"], json!([]));
    }
    assert_eq!(fs::read(&database).unwrap(), before);
    assert_eq!(origin_inventory_bytes(&project, &database), used);
    assert!(!runtime.exists());
    assert_no_observation_files(&machine);
}

#[cfg(debug_assertions)]
#[test]
fn origin_needs_no_clusters_mapping_or_external_acl_blocks() {
    const BLOCK: u64 = 4096;
    const CLUSTER: u64 = 65_536;
    // The actual allocation witnesses are in fleet-observation-allocation.md.
    const EXT2_DATA: u64 = 53_248;
    const EXT2_WITH_MAPPING: u64 = 57_344;
    const EXT2_DATA_WITH_ACL: u64 = 20_480;
    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    use_small_sqlite_pages(&database, BLOCK);
    let connection = rusqlite::Connection::open(&database).unwrap();
    while fs::metadata(&database).unwrap().len() < EXT2_DATA {
        connection
            .execute("INSERT INTO fixture_padding VALUES (zeroblob(900))", [])
            .unwrap();
    }
    let integrity: String = connection
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    drop(connection);
    let source = fs::metadata(&database).unwrap();
    assert_eq!(source.len(), EXT2_DATA);
    let used = origin_inventory_bytes(&project, &database);
    let workspace = fs::metadata(origin_workspace_state(&project).join("events.sqlite")).unwrap();
    eprintln!(
        "Project logical={} allocated={} Workspace logical={} allocated={} inventory={used}",
        source.len(),
        source.blocks() * 512,
        workspace.len(),
        workspace.blocks() * 512,
    );
    for (label, headroom) in [
        ("external ACL", EXT2_DATA_WITH_ACL - 1),
        ("indirect mapping", EXT2_WITH_MAPPING - 1),
        ("larger cluster", CLUSTER - 1),
    ] {
        let free = 4 * CLUSTER;
        let output = machine
            .origin_reader(&project)
            .env("AF_TEST_FREE_BYTES", free.to_string())
            .env("AF_STORAGE__MAX_BYTES", format!("{}B", used + headroom))
            .env(
                "AF_STORAGE__MIN_FREE_BYTES",
                format!("{}B", free - headroom),
            )
            .output()
            .unwrap();
        eprintln!(
            "{label}, headroom={headroom}: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(as_json(output)["origin"]["tasks"], json!([]));
        assert_no_observation_files(&machine);
    }
}

// Measure the first budget of a complete reader so overlap and concurrent inventory tests
// can exercise exact boundaries independently of the destination reservation formula.
fn first_origin_budget(command: impl Fn(u64) -> Output, mut low: u64, mut high: u64) -> u64 {
    as_json(command(high));
    while low < high {
        let mid = low + (high - low) / 2;
        let result = command(mid);
        if result.status.success() {
            high = mid;
        } else {
            require_failure(
                result,
                "observation snapshot exceeds the available storage budget",
            );
            low = mid + 1;
        }
    }
    low
}

#[test]
fn origin_counts_telemetry_inside_a_registered_external_store_once() {
    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    let external = machine.path("external-store");
    as_json(
        machine
            .af(&[
                "task",
                "plan",
                "--file",
                "ticket.json",
                "--state",
                path(&external),
                "--json",
            ])
            .current_dir(machine.path("repo"))
            .output()
            .unwrap(),
    );
    assert!(
        fs::read_to_string(machine.path("state/af/stores.toml"))
            .unwrap()
            .contains(path(&fs::canonicalize(&external).unwrap()))
    );
    let telemetry = external.join("cas/telemetry");
    fs::create_dir_all(&telemetry).unwrap();
    let command = |root: &Path, max: u64| {
        let mut reader = machine.origin_reader(&project);
        reader
            .env("AF_TELEMETRY__DIR", root)
            .env("AF_STORAGE__MAX_BYTES", format!("{max}B"))
            .env("AF_STORAGE__MIN_FREE_BYTES", "0B");
        reader.output().unwrap()
    };
    let project_bytes = origin_inventory_bytes(&project, &database);
    let empty_store_bytes = af_sandbox::storage::allocated_bytes(&external).unwrap();
    let baseline = first_origin_budget(
        |max| command(&telemetry, max),
        project_bytes + empty_store_bytes,
        project_bytes + empty_store_bytes + 2 * 1024 * 1024,
    );
    fs::write(telemetry.join("retained"), vec![1_u8; 1024 * 1024]).unwrap();
    let store_bytes = af_sandbox::storage::allocated_bytes(&external).unwrap();
    let telemetry_bytes = af_sandbox::storage::allocated_bytes(&telemetry).unwrap();
    assert_eq!(store_bytes, empty_store_bytes + telemetry_bytes);
    let exact = baseline + telemetry_bytes;
    eprintln!(
        "Project and Workspace inventory={project_bytes} external Store inventory={store_bytes} \
         included telemetry={telemetry_bytes} first empty budget={baseline} exact budget={exact}"
    );
    let foreign = external.join("unowned");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("retained"), vec![2_u8; 1024 * 1024]).unwrap();

    assert_eq!(
        as_json(command(&telemetry, exact + telemetry_bytes))["origin"]["tasks"],
        json!([])
    );
    assert_eq!(
        as_json(command(&telemetry, exact))["origin"]["tasks"],
        json!([])
    );
    assert_eq!(baseline, project_bytes + empty_store_bytes);
    require_snapshot_budget_refusal(command(&telemetry, exact - 1), &database);

    // A telemetry subtree below an unowned Store entry still needs its own charge.
    require_snapshot_budget_refusal(command(&foreign, exact), &database);
    let foreign_bytes = af_sandbox::storage::allocated_bytes(&foreign).unwrap();
    assert_eq!(
        as_json(command(&foreign, exact + foreign_bytes))["origin"]["tasks"],
        json!([])
    );
}

#[test]
fn origin_refuses_excess_or_unknown_inventory() {
    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    let limit = origin_inventory_bytes(&project, &database);
    let command = || {
        let mut reader = machine.origin_reader(&project);
        reader
            .env("AF_STORAGE__MAX_BYTES", format!("{limit}B"))
            .env("AF_STORAGE__MIN_FREE_BYTES", "0B");
        reader
    };
    assert_eq!(
        as_json(command().output().unwrap())["origin"]["tasks"],
        json!([])
    );

    let unrelated = machine.path("state/af/fleet-cache/unrelated");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("retained"), b"also counted").unwrap();
    require_snapshot_budget_refusal(command().output().unwrap(), &database);
    fs::remove_dir_all(unrelated).unwrap();

    let registry = machine.path("state/af/stores.toml");
    fs::write(&registry, "invalid store registry").unwrap();
    require_failure(
        command().output().unwrap(),
        "cannot determine the observation storage budget",
    );
    assert_no_observation_files(&machine);
}

#[cfg(debug_assertions)]
#[test]
fn origin_serializes_memory_use_and_releases_lock_on_exit_or_kill() {
    use nix::fcntl::{Flock, FlockArg};

    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    let limit = origin_inventory_bytes(&project, &database);
    let command = || {
        let mut reader = machine.origin_reader(&project);
        reader
            .env("AF_STORAGE__MAX_BYTES", format!("{limit}B"))
            .env("AF_STORAGE__MIN_FREE_BYTES", "0B");
        reader
    };
    let runtime = machine.path("different-runtime");
    let marker = machine.path("budget-snapshot-ready");
    let inventory = origin_inventory_bytes(&project, &database);
    for kill in [false, true] {
        let mut first = paused_reader(command(), &marker);
        assert_no_observation_files(&machine);
        let home = fs::File::open(machine.path("home")).unwrap();
        let (_, error) = Flock::lock(home, FlockArg::LockExclusiveNonblock).unwrap_err();
        assert_eq!(error, nix::errno::Errno::EWOULDBLOCK);
        let sibling = command()
            .env("TMPDIR", &runtime)
            .env("AF_STORAGE__SANDBOX_ROOT", &runtime)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut sibling = crate::task_interrupt::ChildGuard(Some(sibling));
        let mut first = first.0.take().unwrap();
        if kill {
            first.kill().unwrap();
        } else {
            fs::remove_file(&marker).unwrap();
        }
        assert_eq!(first.wait().unwrap().success(), !kill);
        assert_eq!(
            as_json(sibling.0.take().unwrap().wait_with_output().unwrap())["origin"]["tasks"],
            json!([])
        );
        if kill {
            fs::remove_file(&marker).unwrap();
        }
        assert_eq!(origin_inventory_bytes(&project, &database), inventory);
        assert!(!runtime.exists());
        assert_no_observation_files(&machine);
    }
}

#[test]
fn origin_refuses_rollback_journal_and_oversized_sparse_sources() {
    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    let reader = || machine.origin_reader(&project).output().unwrap();
    let original = fs::read(&database).unwrap();

    let journal = database.with_file_name("events.sqlite-journal");
    fs::write(&journal, b"journal must be left in place").unwrap();
    require_failure(reader(), "events.sqlite-journal is present");
    assert_eq!(
        fs::read(&journal).unwrap(),
        b"journal must be left in place"
    );
    fs::remove_file(journal).unwrap();

    let oversized = 65 * 1024 * 1024;
    let sparse = fs::OpenOptions::new().write(true).open(&database).unwrap();
    sparse.set_len(oversized).unwrap();
    require_failure(
        reader(),
        "observation snapshot exceeds the in-memory input limit",
    );
    assert_eq!(sparse.metadata().unwrap().len(), oversized);
    sparse.set_len(original.len() as u64).unwrap();
    drop(sparse);
    assert_eq!(fs::read(&database).unwrap(), original);

    let wal = database.with_file_name("events.sqlite-wal");
    let sparse = fs::File::create(&wal).unwrap();
    sparse.set_len(oversized).unwrap();
    require_failure(
        reader(),
        "observation snapshot exceeds the in-memory input limit",
    );
    assert_eq!(sparse.metadata().unwrap().len(), oversized);
    fs::remove_file(wal).unwrap();
    assert_eq!(as_json(reader())["origin"]["tasks"], json!([]));
    assert_no_observation_files(&machine);
}

#[test]
fn origin_replays_near_limit_project_and_task_images_within_one_snapshot_budget() {
    const MIB: u64 = 1024 * 1024;
    let machine = Machine::new();
    let (project, project_db) = planned_origin(&machine);
    let task_db = origin_workspace_state(&project).join("events.sqlite");
    let mut live = Vec::new();
    for db in [&project_db, &task_db] {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint=0;
             CREATE TABLE padding(bytes BLOB);
             INSERT INTO padding VALUES (zeroblob(62 * 1024 * 1024));
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO padding VALUES (NULL);",
        )
        .unwrap();
        let db_bytes = fs::metadata(db).unwrap().len();
        let wal_bytes = fs::metadata(db.with_file_name("events.sqlite-wal"))
            .unwrap()
            .len();
        assert!(db_bytes > 62 * MIB && wal_bytes > 32 && db_bytes + wal_bytes <= 64 * MIB);
        live.push(conn);
    }

    #[cfg(target_os = "linux")]
    let mut reader = {
        // Linux applies the data limit to anonymous allocations and excludes
        // executable code mappings. Two image allocations cannot fit.
        let wrapper = machine.path("bin/limited-reader");
        let command = machine.origin_reader(&project);
        executable(
            &wrapper,
            &format!(
                "#!/bin/sh\nulimit -d 122880 || exit 1\nexec {} \"$@\"\n",
                quoted(Path::new(command.get_program()))
            ),
        );
        machine.origin_reader_using(Some(&wrapper), &project)
    };
    #[cfg(not(target_os = "linux"))]
    let mut reader = machine.origin_reader(&project);
    let response = as_json(reader.output().unwrap());
    assert_eq!(response["origin"]["project_id"], project["project_id"]);
    assert_eq!(response["origin"]["tasks"], json!([]));
    drop(live);
    assert_no_observation_files(&machine);
}

#[cfg(debug_assertions)]
fn paused_reader(mut command: Command, marker: &Path) -> crate::task_interrupt::ChildGuard {
    let child = command
        .env("AF_TEST_FLEET_SNAPSHOT_PAUSE", marker)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = crate::task_interrupt::ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(
            Instant::now() < deadline && guard.0.as_mut().unwrap().try_wait().unwrap().is_none(),
            "first observation never held a snapshot"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    guard
}

#[test]
fn origin_refuses_unmeasurable_overlapping_telemetry() {
    const MIB: u64 = 1024 * 1024;
    let machine = Machine::new();
    let (project, database) = planned_origin(&machine);
    let telemetry = machine.path("telemetry");
    let warm = telemetry.join("warm");
    let key = warm.join("a".repeat(64)).join("b".repeat(64));
    fs::create_dir_all(&key).unwrap();
    fs::write(key.join("build"), vec![1_u8; (3 * MIB) as usize]).unwrap();
    fs::write(telemetry.join("retained"), vec![1_u8; MIB as usize]).unwrap();
    let baseline = af_sandbox::storage::allocated_bytes(&machine.path("state/af")).unwrap();
    let telemetry_bytes = af_sandbox::storage::allocated_bytes(&telemetry).unwrap();
    let command = |max_bytes| {
        let mut reader = machine.origin_reader(&project);
        reader
            .env("AF_STORAGE__BUILD_CACHE_ROOT", &warm)
            .env("AF_TELEMETRY__DIR", &telemetry)
            .env("AF_STORAGE__MAX_BYTES", format!("{max_bytes}B"))
            .env("AF_STORAGE__MIN_FREE_BYTES", "0B");
        reader
    };
    let enough = baseline + telemetry_bytes + MIB;
    assert_eq!(
        as_json(command(enough).output().unwrap())["origin"]["tasks"],
        json!([])
    );
    let denied = command(telemetry_bytes).output().unwrap();
    require_failure(
        denied,
        &format!(
            "cannot observe {}: observation snapshot exceeds the available storage budget",
            database.display()
        ),
    );

    // A nested entry outside the warm cache exceeds the storage walk's depth bound.
    // This makes part of the overlapping telemetry tree unmeasurable under any uid.
    let outside_cache = telemetry.join("outside-cache");
    let too_deep = (0..257).fold(outside_cache.clone(), |path, _| path.join("d"));
    fs::create_dir_all(&too_deep).unwrap();
    fs::write(too_deep.join("retained"), b"unmeasurable data").unwrap();
    let refused = command(enough).output().unwrap();
    assert!(refused.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains(&telemetry.display().to_string()) && stderr.contains("nested deeper"),
        "{stderr}"
    );
    require_failure(refused, "cannot determine the observation storage budget");
    assert_no_observation_files(&machine);
}

#[test]
fn native_origin_observes_clean_and_live_stores_without_writing_sidecars() {
    let machine = Machine::new();
    let (repo, _, _) = crate::task_planning::setup(machine.root.path(), false, false);
    as_json(
        machine
            .af(&["task", "plan", "--file", "ticket.json", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    let project = project_for(&machine, &repo);
    let workspace = &project["workspaces"][0];
    let state = Path::new(workspace["state"].as_str().unwrap());
    let database = state.join("events.sqlite");
    let command = || machine.origin_reader(&project);
    let reader = || command().output().unwrap();
    let anchor = pin_planned_database(&database);
    let planned_database = sqlite_bytes(&database);
    assert_eq!(as_json(reader())["origin"]["tasks"], json!([]));
    let waiting = as_json(
        machine
            .af(&["task", "run", "--execute", "pagination-cli", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    assert_eq!(waiting["phase"]["reason"], "needs_plan_review");
    assert_eq!(sqlite_bytes(&database), planned_database);
    let live_files = sqlite_files(state);
    assert_eq!(live_files.len(), 3);
    let live_permissions: Vec<_> = live_files
        .iter()
        .map(|(name, _)| {
            let file = state.join(name);
            let permissions = fs::metadata(&file).unwrap().permissions();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
            (file, permissions)
        })
        .collect();
    let dir_permissions = fs::metadata(state).unwrap().permissions();
    fs::set_permissions(state, fs::Permissions::from_mode(0o555)).unwrap();
    let live = reader();
    fs::set_permissions(state, dir_permissions.clone()).unwrap();
    for (file, permissions) in live_permissions {
        fs::set_permissions(file, permissions).unwrap();
    }
    let live = as_json(live);
    let decision = &live["origin"]["tasks"][0]["decision"];
    assert_eq!(decision["plan_id"], waiting["plan_id"]);
    assert_eq!(decision["task_revision_id"], waiting["revision_id"]);
    assert_eq!(sqlite_files(state), live_files);

    let over_budget = command()
        .env("AF_STORAGE__MAX_BYTES", "1B")
        .output()
        .unwrap();
    require_failure(
        over_budget,
        "observation snapshot exceeds the available storage budget",
    );
    assert_eq!(sqlite_files(state), live_files);
    assert_no_observation_files(&machine);

    // A writer holding SQLite's WAL write lock makes this observation explicitly
    // unavailable. Its uncommitted update must never be projected.
    anchor
        .execute_batch("COMMIT; BEGIN IMMEDIATE; DELETE FROM events;")
        .unwrap();
    let busy_files = sqlite_files(state);
    let busy = reader();
    assert!(busy.stdout.is_empty(), "{busy:?}");
    require_failure(busy, "cannot observe");
    assert_eq!(sqlite_files(state), busy_files);
    anchor.execute_batch("ROLLBACK").unwrap();
    let recovered = as_json(reader());
    assert_eq!(recovered["origin"]["tasks"][0]["decision"], *decision);
    anchor
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    drop(anchor);

    // The index is disposable after the writer exits. The remaining committed WAL
    // must still be replayed, without rebuilding the index in the original Store.
    fs::remove_file(state.join("events.sqlite-shm")).unwrap();
    let cold_wal = sqlite_files(state);
    assert_eq!(cold_wal.len(), 2);
    assert_eq!(
        as_json(reader())["origin"]["tasks"][0]["decision"],
        *decision
    );
    assert_eq!(sqlite_files(state), cold_wal);

    let checkpoint = rusqlite::Connection::open(&database).unwrap();
    checkpoint
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(checkpoint);
    let clean_files = sqlite_files(state);
    assert_eq!(clean_files.len(), 1);
    let clean = as_json(reader());
    assert_eq!(clean["origin"]["tasks"][0]["decision"], *decision);
    assert_eq!(sqlite_files(state), clean_files);

    fs::set_permissions(&database, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(state, fs::Permissions::from_mode(0o555)).unwrap();
    let clean_read_only = reader();
    fs::set_permissions(state, dir_permissions).unwrap();
    assert_eq!(
        as_json(clean_read_only)["origin"]["tasks"][0]["decision"],
        *decision
    );
    assert_eq!(sqlite_files(state), clean_files);
}

#[test]
fn native_origin_respects_interrupted_live_wal_publication() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::process::Stdio;

    let machine = Machine::new();
    let (repo, _, _) = crate::task_planning::setup(machine.root.path(), false, false);
    as_json(
        machine
            .af(&["task", "plan", "--file", "ticket.json", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    let project = project_for(&machine, &repo);
    let state = origin_workspace_state(&project);
    let database = state.join("events.sqlite");
    let shm = state.join("events.sqlite-shm");
    let wal = state.join("events.sqlite-wal");
    let anchor = rusqlite::Connection::open(&database).unwrap();
    anchor
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0; PRAGMA application_id=1; BEGIN; SELECT count(*) FROM events;",
        )
        .unwrap();
    anchor
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    let count = |connection: &rusqlite::Connection| -> i64 {
        connection
            .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
            .unwrap()
    };
    let prior_count = count(&anchor);
    let prior_index = sqlite_bytes(&shm);
    let mx_frame = |index: &[u8]| u32::from_ne_bytes(index[16..20].try_into().unwrap());
    assert!(mx_frame(&prior_index) > 0);
    let prior_wal = sqlite_bytes(&wal);
    let page_size = u32::from_be_bytes(prior_wal[8..12].try_into().unwrap()) as usize;
    let prior_end = 32 + mx_frame(&prior_index) as usize * (page_size + 24);
    assert!(prior_wal.len() >= prior_end);

    let observe = || as_json(machine.origin_reader(&project).output().unwrap());
    assert_eq!(observe()["origin"]["tasks"], json!([]));
    let waiting = as_json(
        machine
            .af(&["task", "run", "--execute", "pagination-cli", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    assert_eq!(waiting["phase"]["reason"], "needs_plan_review");
    let published = observe();
    let decision = &published["origin"]["tasks"][0]["decision"];
    assert_eq!(decision["plan_id"], waiting["plan_id"]);
    assert_eq!(decision["task_revision_id"], waiting["revision_id"]);

    let later_index = sqlite_bytes(&shm);
    assert!(mx_frame(&later_index) > mx_frame(&prior_index));
    let later_wal = sqlite_bytes(&wal);
    assert_eq!(later_wal[..prior_end], prior_wal[..prior_end]);

    // Preserve SQLite's own checksum-valid frames and restore the old published pair
    // to represent a writer stopping before walIndexWriteHdr. A separate process
    // writes the fixture so closing its descriptor cannot drop the anchor's locks.
    let mut patch = Command::new("/bin/dd")
        .arg(format!("of={}", shm.display()))
        .args(["bs=96", "count=1", "conv=notrunc"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    patch
        .stdin
        .take()
        .unwrap()
        .write_all(&prior_index[..96])
        .unwrap();
    success(patch.wait_with_output().unwrap());
    assert_eq!(sqlite_bytes(&shm)[..96], prior_index[..96]);
    assert_eq!(sqlite_bytes(&wal), later_wal);

    let native_count = || {
        let reader = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        count(&reader)
    };
    let witness = || {
        sqlite_files(state)
            .into_iter()
            .map(|(name, bytes)| {
                let meta = fs::metadata(state.join(&name)).unwrap();
                (
                    name,
                    Sha256::digest(&bytes),
                    meta.len(),
                    meta.blocks(),
                    meta.mode(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = witness();
    let live = observe();
    assert_eq!(witness(), before);
    assert_no_observation_files(&machine);
    assert_eq!(native_count(), prior_count);
    assert_eq!(live["origin"]["tasks"], json!([]), "{live}");

    // Closing the last SQLite connection releases the dead-man switch but leaves
    // the stale index bytes on disk. Cold recovery must ignore that header.
    drop(anchor);
    assert_eq!(sqlite_bytes(&shm)[..96], prior_index[..96]);
    let stale = witness();
    assert_eq!(observe()["origin"]["tasks"][0]["decision"], *decision);
    assert_eq!(witness(), stale);
    fs::remove_file(&shm).unwrap();
    let cold = witness();
    assert_eq!(observe()["origin"]["tasks"][0]["decision"], *decision);
    assert_eq!(witness(), cold);
    assert_no_observation_files(&machine);

    // Ordinary SQLite can now rebuild the index, recovering the same later commit.
    let recovered = rusqlite::Connection::open(&database).unwrap();
    assert!(count(&recovered) > prior_count);
}

fn executable(file: &Path, text: &str) {
    fs::write(file, text).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
}

fn connect_timeout_fixture(machine: &Machine) -> Command {
    let host_key = key(machine, "host-key");
    key(machine, "management");
    for reference in ["credentials/operator", "project-credentials/lab/project"] {
        link(
            machine,
            "management",
            &format!("config/af/fleet/{reference}"),
        );
    }
    let target = json!({
        "host": "fixture.invalid", "port": 22, "user": "reader", "host_key": host_key
    });
    let digest = format!("sha256:{}", "a".repeat(64));
    machine.write(
        "lab.afcontext",
        &json!({
            "schema": "af/fleet-context@1",
            "scope": "fleet-fixture",
            "management": target,
            "origins": {"project": {"target": target, "project_id": digest, "store_id": digest}}
        }),
    );
    executable(
        &machine.path("bin/ssh"),
        r#"#!/bin/sh
for arg do
  [ "$arg" != ConnectTimeout=5 ] || timeout=yes
  operation=$arg
done
[ "$timeout" = yes ] || exit 1
if [ "$AF_FIXTURE_SSH_TIMEOUT" = all ] || {
  [ "$AF_FIXTURE_SSH_TIMEOUT" = allocations ] &&
  [ "$operation" = 'control-api http://localhost/dynamic/allocations' ]
}; then
  printf '%s\r\n' "${AF_FIXTURE_SSH_TIMEOUT_DIAGNOSTIC:-Connection timed out during banner exchange}" >&2
  exit 255
fi
case "$operation" in
  'control-api http://localhost/pools')
    [ "$AF_FIXTURE_MIXED_READ" != stale ] || exit 75
    echo '{"static":[],"dynamic":[],"release":"explicit","available":[]}' ;;
  'control-api http://localhost/dynamic/allocations')
    [ "$AF_FIXTURE_MIXED_READ" != stale ] || exec /bin/sleep 90
    echo '[]' ;;
  *) exit 1 ;;
esac
"#,
    );
    machine.af(&[
        "infra",
        "connect",
        "--context",
        "lab",
        "--from",
        "lab.afcontext",
        "--credential-ref",
        "operator",
    ])
}

#[test]
fn openssh_connect_timeout_exit_255_is_reported_as_a_timeout() {
    for diagnostic in [
        "Connection timed out during banner exchange",
        "Connection to fixture.invalid port 22 timed out",
        "ssh: connect to host fixture.invalid port 22: Connection timed out",
        "ssh_dispatch_run_fatal: Connection to fixture.invalid port 22: Connection timed out",
        "ssh: connect to host fixture.invalid port 22: Operation timed out",
        "ssh_dispatch_run_fatal: Connection to fixture.invalid port 22: Operation timed out",
    ] {
        assert_openssh_timeout_diagnostic(diagnostic);
    }
}

fn assert_openssh_timeout_diagnostic(diagnostic: &str) {
    let machine = Machine::new();
    let mut connect = connect_timeout_fixture(&machine);
    let refused = connect
        .env("AF_FIXTURE_SSH_TIMEOUT", "all")
        .env("AF_FIXTURE_SSH_TIMEOUT_DIAGNOSTIC", diagnostic)
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = String::from_utf8(refused.stderr).unwrap();
    for capability in ["pools", "allocations"] {
        assert!(
            stderr.contains(&format!(
                "Management {capability} capability: reader exceeded the command deadline"
            )),
            "{diagnostic}: {stderr}"
        );
    }
    assert!(!stderr.contains("fixture.invalid"), "{stderr}");
    success(
        connect
            .env_remove("AF_FIXTURE_SSH_TIMEOUT")
            .output()
            .unwrap(),
    );
    for (args, field) in [
        (&["infra", "status", "--json"][..], "inventory"),
        (&["cluster", "inbox", "--json"][..], "origins"),
    ] {
        let brief = as_json(
            machine
                .af(args)
                .env("AF_FIXTURE_SSH_TIMEOUT", "all")
                .env("AF_FIXTURE_SSH_TIMEOUT_DIAGNOSTIC", diagnostic)
                .output()
                .unwrap(),
        );
        let reading = if field == "origins" {
            &brief[field][0]
        } else {
            &brief[field]
        };
        assert_eq!(reading["timed_out"], true, "{diagnostic}: {brief}");
        assert_eq!(reading["observation"]["freshness"], "unavailable");
        assert!(reading["data"].is_null());
    }
}

#[cfg(debug_assertions)]
#[test]
fn stalled_cache_persistence_releases_live_results_at_the_command_deadline() {
    use std::process::Stdio;

    let machine = Machine::new();
    success(connect_timeout_fixture(&machine).output().unwrap());
    let marker = machine.path("cache-inventory-paused");
    let start = Instant::now();
    let child = machine
        .af(&["infra", "--json"])
        .env("AF_FIXTURE_SSH_TIMEOUT", "allocations")
        .env("AF_TEST_FLEET_CACHE_PAUSE_BEFORE_INVENTORY", &marker)
        .env("AF_TEST_FLEET_COMMAND_DEADLINE_MS", "4000")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = crate::task_interrupt::ChildGuard(Some(child));
    while reader.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        // The pause holds for 30 seconds unless released. Leave it in place beyond
        // the production 20-second command deadline.
        assert!(
            start.elapsed() < Duration::from_secs(27),
            "cache delayed the briefing"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        marker.is_file(),
        "cache persistence never reached inventory"
    );
    let brief = as_json(reader.0.take().unwrap().wait_with_output().unwrap());
    assert_eq!(brief["inventory"]["observation"]["freshness"], "fresh");
    assert!(brief["inventory"]["data"].is_object());
    assert_eq!(brief["allocations"]["timed_out"], true);
    assert_eq!(brief["discovery"], "partial");
    assert!(!machine.path("state/af/fleet-cache/lab/pools.json").exists());
}

#[test]
fn a_stalled_allocation_read_does_not_starve_cached_pools() {
    let machine = Machine::new();
    success(connect_timeout_fixture(&machine).output().unwrap());
    let fresh = machine.json(&["infra", "status", "--json"]);
    let data = &fresh["inventory"]["data"];
    assert!(data.is_object());
    seed_cache(&machine, data);
    let record = "state/af/fleet-cache/lab/pools.json";
    let mut cached: Value =
        serde_json::from_slice(&fs::read(machine.path(record)).unwrap()).unwrap();
    let observed = cached["observed_unix_ms"].as_u64().unwrap() - 60_000;
    cached["observed_unix_ms"] = json!(observed);
    machine.write(record, &cached);

    let started = Instant::now();
    let brief = as_json(
        machine
            .af(&["infra", "--json"])
            .env("AF_FIXTURE_MIXED_READ", "stale")
            .env("AF_TEST_FLEET_COMMAND_DEADLINE_MS", "1500")
            .output()
            .unwrap(),
    );
    assert!(started.elapsed() < Duration::from_secs(27));
    let pools = &brief["inventory"];
    assert_eq!(pools["observation"]["freshness"], "stale", "{brief}");
    assert_eq!(&pools["data"], data);
    assert_eq!(pools["timed_out"], false);
    assert_eq!(
        pools["observation"]["observed_unix_ms"],
        cached["observed_unix_ms"]
    );
    let age = pools["observation"]["age_ms"].as_u64().unwrap();
    assert!((60_000..24 * 60 * 60 * 1000).contains(&age));
    assert_eq!(brief["allocations"]["timed_out"], true);
    assert_eq!(
        brief["allocations"]["observation"]["freshness"],
        "unavailable"
    );
    assert!(brief["allocations"]["data"].is_null());
}

#[test]
fn first_fleet_cache_write_accounts_for_multiple_large_trees_before_deadline() {
    let machine = Machine::new();
    if !cache_can_stage(&machine.path("state")) {
        return;
    }
    success(connect_timeout_fixture(&machine).output().unwrap());
    let warm_key = machine
        .path("cache/af/task-build-cache")
        .join("a".repeat(64))
        .join("b".repeat(64));
    let telemetry = machine.path("state/af/telemetry");
    let mut trees = vec![warm_key, telemetry];
    let mut registry = String::from("version = 2\n");
    for index in 0..4 {
        use std::fmt::Write as _;
        let store = machine.path(&format!("external-store-{index}"));
        fs::create_dir(&store).unwrap();
        fs::write(store.join("events.sqlite"), [1]).unwrap();
        let store = fs::canonicalize(store).unwrap();
        let quoted = serde_json::to_string(path(&store)).unwrap();
        writeln!(registry, "[[store]]\npath = {quoted}\nkind = \"task\"\nfirst_use_unix_ms = 1\nlast_use_unix_ms = 1").unwrap();
        trees.push(store.join("cas"));
    }
    fs::create_dir_all(machine.path("state/af")).unwrap();
    fs::write(machine.path("state/af/stores.toml"), registry).unwrap();
    for tree in trees {
        for dir in 0..16 {
            let directory = tree.join(dir.to_string());
            fs::create_dir_all(&directory).unwrap();
            for file in 0..128 {
                fs::write(directory.join(file.to_string()), [1; 4096]).unwrap();
            }
        }
    }

    let cache = machine.path("state/af/fleet-cache/lab");
    assert!(!cache.exists());
    let started = Instant::now();
    let brief = machine.json(&["infra", "--json"]);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "cache admission took {elapsed:?}"
    );
    for (field, subject) in [("inventory", "pools"), ("allocations", "allocations")] {
        let record: Value =
            serde_json::from_slice(&fs::read(cache.join(format!("{subject}.json"))).unwrap())
                .unwrap();
        assert_eq!(brief[field]["observation"]["freshness"], "fresh");
        assert_eq!(record["data"], brief[field]["data"]);
    }
}

#[test]
fn deadline_diagnostics_keep_sibling_outcomes_and_next_actions() {
    let machine = Machine::new();
    let host_key = key(&machine, "host-key");
    key(&machine, "management");
    link(
        &machine,
        "management",
        "config/af/fleet/credentials/operator",
    );
    let target = |host| json!({"host": host, "port": 22, "user": "reader", "host_key": host_key});
    let digest = format!("sha256:{}", "a".repeat(64));
    let origin = |host| json!({"target": target(host), "project_id": digest, "store_id": digest});
    machine.write(
        "lab.afcontext",
        &json!({
            "schema": "af/fleet-context@1",
            "scope": "fleet-fixture",
            "management": target("broker.invalid"),
            "origins": {
                "denied": origin("denied.invalid"),
                "offline": origin("offline.invalid"),
                "stalled": origin("stalled.invalid")
            }
        }),
    );
    for name in ["denied", "offline", "stalled"] {
        link(
            &machine,
            "management",
            &format!("config/af/fleet/project-credentials/lab/{name}"),
        );
    }
    // Stub SSH for deterministic scheduling and command outcomes. The pinned OpenSSH test
    // separately exercises authentication and the same shared-deadline supervisor.
    executable(
        &machine.path("bin/ssh"),
        r#"#!/bin/sh
for arg do
  case "$arg" in *.invalid) host=$arg ;; esac
  operation=$arg
done
case "$operation" in
  'control-api http://localhost/pools') capability=pools ;;
  'control-api http://localhost/dynamic/allocations') capability=allocations ;;
esac
if [ -n "$AF_FIXTURE_FIRST" ]; then
  if [ "$capability" != "$AF_FIXTURE_FIRST" ]; then
    while [ ! -e "first-$AF_FIXTURE_FIRST" ]; do /bin/sleep 0.05; done
  fi
  echo "$capability" >> "requests-$AF_FIXTURE_FIRST"
  : > "first-$AF_FIXTURE_FIRST"
  [ "$capability" != pools ] || exit 75
else
  case "$host" in
    denied.invalid) echo 'private-fixture-detail' >&2; exit 77 ;;
    offline.invalid) exit 75 ;;
    broker.invalid)
      if [ ! -e mixed ]; then
        case "$capability" in
          pools) echo '{"static":[],"dynamic":[],"release":"explicit","available":[]}' ;;
          allocations) echo '[]' ;;
        esac
        exit 0
      fi
      if [ "$capability" = pools ]; then echo 'private-fixture-detail'; exit 0; fi ;;
  esac
fi
echo 'private-fixture-detail' >&2
exec /bin/sleep 90
"#,
    );
    let connect = |alias| {
        let mut command = machine.af(&[
            "infra",
            "connect",
            "--context",
            alias,
            "--from",
            "lab.afcontext",
            "--credential-ref",
            "operator",
        ]);
        command.env("AF_TEST_FLEET_CONNECT_DEADLINE_MS", "1500");
        command
    };
    let started = Instant::now();
    let failed: Vec<_> = ["pools", "allocations"]
        .into_iter()
        .map(|first| {
            let child = connect(first)
                .env("AF_FIXTURE_FIRST", first)
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            (first, child)
        })
        .collect();
    for (first, child) in failed {
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            stderr.contains("Management pools capability: reader unavailable"),
            "{stderr}"
        );
        assert!(
            stderr.contains(
                "Management allocations capability: reader exceeded the command deadline"
            ),
            "{stderr}"
        );
        assert!(!stderr.contains("private-fixture-detail"), "{stderr}");
        assert!(
            !machine
                .path(&format!("config/af/fleet/contexts/{first}.json"))
                .exists()
        );
        let requests = fs::read_to_string(machine.path(&format!("requests-{first}"))).unwrap();
        assert_eq!(requests.lines().count(), 2);
        assert_eq!(requests.lines().next(), Some(first));
    }
    assert!(started.elapsed() < Duration::from_secs(45));

    success(connect("lab").output().unwrap());
    let fresh = machine.json(&["infra", "--json"]);
    assert_eq!(fresh["allocations"]["data"], json!([]));
    fs::write(machine.path("mixed"), "").unwrap();
    let validator = schemas::validator("fleet-briefing-v3.json");
    let started = Instant::now();
    let reads: Vec<_> = [&["infra"][..], &["cluster", "inbox"]]
        .into_iter()
        .flat_map(|args| {
            [true, false].map(|json| {
                let mut command = machine.af(args);
                command.env("AF_TEST_FLEET_COMMAND_DEADLINE_MS", "1500");
                if json {
                    command.arg("--json");
                }
                command
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
        })
        .collect();
    let mut output = reads.into_iter().map(|child| {
        let output = child.wait_with_output().unwrap();
        assert!(output.stderr.is_empty(), "{output:?}");
        output
    });
    let infra = as_json(output.next().unwrap());
    let infra_text = success(output.next().unwrap());
    let inbox = as_json(output.next().unwrap());
    let inbox_text = success(output.next().unwrap());
    assert!(started.elapsed() < Duration::from_secs(35));
    for brief in [&infra, &inbox] {
        schemas::valid(&validator, brief);
        assert!(serde_json::from_value::<af_contracts::fleet::BriefingV3>(brief.clone()).is_ok());
        assert!(!brief.to_string().contains("private-fixture-detail"));
    }
    let assert_read = |read: &Value, freshness, timed_out| {
        assert_eq!(read["observation"]["freshness"], freshness);
        assert_eq!(read["timed_out"], timed_out);
        assert!(read["data"].is_null());
        assert!(read["observation"]["age_ms"].is_null());
    };
    assert_read(&infra["inventory"], "invalid_response", false);
    assert_read(&infra["allocations"], "unavailable", true);
    assert_eq!(infra["next_action"]["action"], "repair");
    assert_read(&inbox["origins"][0], "denied", false);
    assert_read(&inbox["origins"][1], "unavailable", false);
    assert_read(&inbox["origins"][2], "unavailable", true);
    assert_eq!(inbox["next_action"]["action"], "ask_owner");
    for (text, timeout_row, siblings, next) in [
        (
            &infra_text,
            "fleet-fixture / allocations",
            &["fleet-fixture / pools · invalid_response"][..],
            "Next repair",
        ),
        (
            &inbox_text,
            "stalled / waiting_tasks",
            &[
                "denied / waiting_tasks · denied",
                "offline / waiting_tasks · unavailable",
            ][..],
            "Next ask_owner",
        ),
    ] {
        assert!(
            text.lines().any(|line| line.contains(timeout_row)
                && line.contains("reader exceeded the command deadline")),
            "{text}"
        );
        assert!(
            siblings.iter().all(|sibling| text.contains(sibling)),
            "{text}"
        );
        assert!(
            text.contains(next) && !text.contains("private-fixture-detail"),
            "{text}"
        );
    }
}

#[test]
fn storage_pool_inventory_survives_only_current_cache_format() {
    let machine = Machine::new();
    let host_key = key(&machine, "host-key");
    key(&machine, "management");
    link(
        &machine,
        "management",
        "config/af/fleet/credentials/operator",
    );
    machine.write(
        "lab.afcontext",
        &json!({
            "schema": "af/fleet-context@1",
            "scope": "fleet-fixture",
            "management": {
                "host": "broker.invalid", "port": 22, "user": "operator", "host_key": host_key
            }
        }),
    );
    // The real pinned OpenSSH fixture below covers authentication. Here, exit 75 makes
    // the outage deterministic and independent of the host's sshd setup.
    machine.write(
        "pool-response",
        &json!({
            "static": ["static-builder"],
            "dynamic": ["dynamic-worker"],
            "release": "explicit",
            "available": [
                {"node": "alpha", "cpu_ids": [], "ram_gib": 1, "ssd_gib": 1},
                {"node": "beta", "cpu_ids": [], "ram_gib": 2, "ssd_gib": 2},
                {"node": "gamma", "cpu_ids": [], "ram_gib": 3, "ssd_gib": 3}
            ]
        }),
    );
    executable(
        &machine.path("bin/ssh"),
        r#"#!/bin/sh
for operation do :; done
case "$operation" in
  'control-api http://localhost/pools')
    [ ! -e auth-denied ] || { echo 'Permission denied (publickey).' >&2; exit 255; }
    [ ! -e transport-lost ] || { echo 'Connection reset by peer' >&2; exit 255; }
    [ ! -e temporary ] || exit 75
    exec /bin/cat pool-response ;;
  'control-api http://localhost/dynamic/allocations') echo '[]' ;;
  *) exit 77 ;;
esac
"#,
    );
    success(
        machine
            .af(&[
                "infra",
                "connect",
                "--context",
                "lab",
                "--from",
                "lab.afcontext",
                "--credential-ref",
                "operator",
            ])
            .output()
            .unwrap(),
    );

    let status = || machine.json(&["infra", "status", "--context", "lab", "--json"]);
    let render = || {
        success(
            machine
                .af(&["infra", "status", "--context", "lab"])
                .output()
                .unwrap(),
        )
    };
    let briefing_schema = schemas::validator("fleet-briefing-v3.json");
    let cache_schema = schemas::validator("fleet-cache-v2.json");
    let cache = "state/af/fleet-cache/lab/pools.json";
    assert!(!machine.path(cache).exists());
    let fresh = status();
    schemas::valid(&briefing_schema, &fresh);
    let typed = serde_json::from_value::<af_contracts::fleet::BriefingV3>(fresh.clone()).unwrap();
    let inventory = typed.inventory.unwrap();
    assert!(!inventory.timed_out);
    let data = inventory.data.unwrap();
    assert!(data.pools.is_none());
    assert_eq!(data.hosts.len(), 3);
    let mut missing = fresh.clone();
    missing["inventory"]["data"]
        .as_object_mut()
        .unwrap()
        .remove("pools");
    assert!(!briefing_schema.is_valid(&missing));
    assert!(serde_json::from_value::<af_contracts::fleet::BriefingV3>(missing).is_err());
    let mut missing = fresh.clone();
    missing["inventory"]
        .as_object_mut()
        .unwrap()
        .remove("timed_out");
    assert!(!briefing_schema.is_valid(&missing));
    assert!(serde_json::from_value::<af_contracts::fleet::BriefingV3>(missing).is_err());
    let mut old_briefing = fresh.clone();
    old_briefing["schema"] = json!("af/fleet-briefing@2");
    assert!(!briefing_schema.is_valid(&old_briefing));
    assert!(serde_json::from_value::<af_contracts::fleet::BriefingV3>(old_briefing).is_err());

    let can_stage = cache_can_stage(&machine.path("state"));
    #[cfg(target_os = "macos")]
    if can_stage {
        let cache_root = machine.path("state/af/fleet-cache").canonicalize().unwrap();
        let key = af_telemetry::trace::sha256_digest(cache_root.as_os_str().as_encoded_bytes())
            .replace(':', "-");
        let registry = machine.path("home/.af-fleet-cache-roots.v1");
        let directory = fs::File::open(&registry).unwrap();
        let registration = registry.join(&key);
        let target = fs::metadata(&cache_root).unwrap();
        let original = fs::symlink_metadata(&registration).unwrap();
        let hide_registration = || {
            nix::sys::stat::fchmodat(
                &directory,
                key.as_str(),
                nix::sys::stat::Mode::empty(),
                nix::sys::stat::FchmodatFlags::NoFollowSymlink,
            )
            .unwrap();
            assert_eq!(
                fs::read_link(&registration).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        };
        let alternate = machine
            .root
            .path()
            .canonicalize()
            .unwrap()
            .join("alternate");
        let alternate_cache = alternate.join("af/fleet-cache");
        let sibling = |args: &[&str]| {
            as_json(
                machine
                    .af(args)
                    .env("XDG_STATE_HOME", &alternate)
                    .output()
                    .unwrap(),
            )
        };
        let measured = machine.json(&["storage", "--json"])["total_bytes"]
            .as_u64()
            .unwrap();
        assert!(measured > 0);
        assert_eq!(sibling(&["storage", "--json"])["total_bytes"], measured);

        hide_registration();
        let hidden = fs::symlink_metadata(&registration).unwrap();
        let inventory = sibling(&["storage", "--json"]);
        let problems = inventory["problems"].as_array().unwrap();
        assert!(
            problems.iter().any(|problem| {
                problem["path"] == path(&alternate_cache)
                    && problem["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("Permission denied"))
            }),
            "{inventory}"
        );
        let local = machine.json(&["storage", "--json"]);
        assert_eq!(local["total_bytes"], measured);
        assert!(!local["problems"].as_array().unwrap().is_empty());
        let preview = sibling(&["storage", "prune", "--json"]);
        assert_eq!(preview["applied"], false);
        assert!(
            preview["failures"]
                .as_array()
                .unwrap()
                .iter()
                .any(|failure| {
                    failure.as_str().is_some_and(|failure| {
                        failure.contains(path(&alternate_cache))
                            && failure.contains("Permission denied")
                    })
                }),
            "{preview}"
        );
        let after = fs::symlink_metadata(&registration).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.mode()),
            (hidden.dev(), hidden.ino(), hidden.mode())
        );
        let after = fs::symlink_metadata(&cache_root).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.mode()),
            (target.dev(), target.ino(), target.mode())
        );
        assert_eq!(
            fs::read_link(&registration).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let live = as_json(
            machine
                .af(&["infra", "status", "--context", "lab", "--json"])
                .env("AF_STORAGE__MAX_BYTES", "1B")
                .output()
                .unwrap(),
        );
        assert_eq!(live["inventory"]["data"], fresh["inventory"]["data"]);
        assert_eq!(fs::read_link(&registration).unwrap(), cache_root);
        assert_eq!(sibling(&["storage", "--json"])["total_bytes"], measured);
        let after = fs::metadata(&cache_root).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.mode()),
            (target.dev(), target.ino(), target.mode())
        );
        assert_eq!(
            fs::symlink_metadata(&registration).unwrap().ino(),
            original.ino()
        );
    }
    if !can_stage {
        assert!(
            std::env::var_os("AF_TEST_FLEET_REQUIRE_FIRST_USE").is_none(),
            "the fresh CLI read did not persist a first-use observation"
        );
        assert!(!machine.path(cache).exists());
        seed_cache(&machine, &fresh["inventory"]["data"]);
    }
    let record: Value = serde_json::from_slice(&fs::read(machine.path(cache)).unwrap()).unwrap();
    schemas::valid(&cache_schema, &record);
    assert_eq!(record["data"], fresh["inventory"]["data"]);
    if can_stage {
        assert_eq!(
            record["observed_unix_ms"],
            fresh["inventory"]["observation"]["observed_unix_ms"]
        );
    }
    fs::write(machine.path("temporary"), "").unwrap();
    let stale = status();
    assert_eq!(stale["inventory"]["observation"]["freshness"], "stale");
    assert_eq!(stale["inventory"]["data"], record["data"]);
    assert!(stale["inventory"]["observation"]["age_ms"].is_u64());
    assert_eq!(
        stale["inventory"]["observation"]["observed_unix_ms"],
        record["observed_unix_ms"]
    );
    assert!(render().contains("Storage pool inventory unknown"));
    for (fault, expected) in [("auth-denied", "denied"), ("transport-lost", "unavailable")] {
        fs::write(machine.path(fault), "").unwrap();
        let withheld = status();
        schemas::valid(&briefing_schema, &withheld);
        assert_eq!(withheld["inventory"]["observation"]["freshness"], expected);
        assert!(withheld["inventory"]["data"].is_null());
        fs::remove_file(machine.path(fault)).unwrap();
    }

    // Only the current-format synthetic observation has explicitly observed an empty list.
    let mut empty = record;
    empty["data"]["pools"] = json!([]);
    schemas::valid(&cache_schema, &empty);
    machine.write(cache, &empty);
    let known_empty = status();
    schemas::valid(&briefing_schema, &known_empty);
    assert_eq!(
        known_empty["inventory"]["observation"]["freshness"],
        "stale"
    );
    assert_eq!(known_empty["inventory"]["data"]["pools"], json!([]));
    let text = render();
    assert!(text.contains("No storage pools") && !text.contains("Storage pool inventory unknown"));

    // Simulate a previous release's record with the same binding, subject, and fresh timestamp.
    let mut obsolete = empty;
    obsolete["schema"] = json!("af/fleet-cache@1");
    obsolete["data"]["pools"] = json!([
        {"name":"static-builder","static_pool":true,"dynamic_pool":false,"available_gib":null},
        {"name":"dynamic-worker","static_pool":false,"dynamic_pool":true,"available_gib":null}
    ]);
    assert!(!cache_schema.is_valid(&obsolete));
    machine.write(cache, &obsolete);
    let unavailable = status();
    schemas::valid(&briefing_schema, &unavailable);
    assert_eq!(
        unavailable["inventory"]["observation"]["freshness"],
        "unavailable"
    );
    assert!(unavailable["inventory"]["data"].is_null());
    let text = render();
    assert!(
        text.contains("pools") && text.contains("unavailable"),
        "{text}"
    );
    for vm in ["static-builder", "dynamic-worker"] {
        assert!(!unavailable.to_string().contains(vm));
        assert!(!text.contains(vm), "{text}");
    }

    fs::remove_file(machine.path("temporary")).unwrap();
    let recovered = status();
    assert_eq!(recovered["inventory"]["observation"]["freshness"], "fresh");
    assert_eq!(recovered["inventory"]["data"], fresh["inventory"]["data"]);
    let refreshed: Value = serde_json::from_slice(&fs::read(machine.path(cache)).unwrap()).unwrap();
    if can_stage {
        schemas::valid(&cache_schema, &refreshed);
        assert_eq!(refreshed["data"], recovered["inventory"]["data"]);
    } else {
        assert_eq!(refreshed, obsolete);
    }

    // Drop the existing record so simultaneous processes compete for space for one
    // observation. The broker reads themselves must all still succeed.
    let stored = machine.json(&["storage", "--json"]);
    let storage_schema = schemas::validator("storage-v6.json");
    schemas::valid(&storage_schema, &stored);
    let cache_bytes = stored["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|kind| kind["kind"] == "fleet_cache")
        .unwrap()["bytes"]
        .as_u64()
        .unwrap();
    let budget = stored["total_bytes"].as_u64().unwrap();
    assert!(cache_bytes > 0);
    fs::remove_file(machine.path(cache)).unwrap();
    let admission_budget =
        budget - cache_bytes + cache_admission_small_record(&machine.path("state"), cache_bytes);
    let children: Vec<_> = (0..6)
        .map(|index| {
            let alias = format!("reader-{index}");
            success(
                machine
                    .af(&[
                        "infra",
                        "connect",
                        "--context",
                        &alias,
                        "--from",
                        "lab.afcontext",
                        "--credential-ref",
                        "operator",
                    ])
                    .output()
                    .unwrap(),
            );
            alias
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|alias| {
            machine
                .af(&["infra", "status", "--context", &alias, "--json"])
                .env("AF_STORAGE__MAX_BYTES", format!("{admission_budget}B"))
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let brief = as_json(child.wait_with_output().unwrap());
        assert_eq!(brief["inventory"]["observation"]["freshness"], "fresh");
    }
    let retained = machine.json(&["storage", "--json"]);
    schemas::valid(&storage_schema, &retained);
    let expected_total = if can_stage {
        budget
    } else {
        budget - cache_bytes
    };
    assert_eq!(retained["total_bytes"], expected_total);
    let actual: Vec<_> = retained["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "fleet_cache" && entry["bytes"] == cache_bytes)
        .collect();
    assert_eq!(actual.len(), usize::from(can_stage));
    if !can_stage {
        return;
    }
    let dir = Path::new(actual[0]["path"].as_str().unwrap());
    let expired = std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60);
    fs::File::open(dir.join("pools.json"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(expired))
        .unwrap();
    let pruned = machine.json(&["storage", "prune", "--apply", "--json"]);
    schemas::valid(&schemas::validator("storage-prune-v5.json"), &pruned);
    assert!(
        pruned["removals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|removal| {
                removal["kind"] == "fleet_cache"
                    && removal["bytes"] == cache_bytes
                    && removal["path"] == dir.to_str().unwrap()
            })
    );
    assert!(!dir.exists());
    assert_eq!(
        machine.json(&["storage", "--json"])["total_bytes"],
        budget - cache_bytes
    );
}

fn cache_can_stage(volume: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::statfs::{EXT4_SUPER_MAGIC, TMPFS_MAGIC, statfs};
        let fs = statfs(volume).unwrap().filesystem_type();
        fs == EXT4_SUPER_MAGIC
            || (fs == TMPFS_MAGIC
                && Path::new("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size").exists())
    }
    #[cfg(target_os = "macos")]
    {
        nix::sys::statfs::statfs(volume).is_ok_and(|fs| fs.filesystem_type_name() == "apfs")
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = volume;
        false
    }
}

/// Seed a current record for volumes that deliberately decline persistence.
/// The saved binding is already serialized in the field order used by the cache identity.
fn seed_cache(machine: &Machine, data: &Value) {
    let binding = fs::read_to_string(machine.path("config/af/fleet/contexts/lab.json")).unwrap();
    let identity =
        af_telemetry::trace::sha256_digest(format!("[\"lab\",{}]", binding.trim_end()).as_bytes());
    let observed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    fs::create_dir_all(machine.path("state/af/fleet-cache/lab")).unwrap();
    machine.write(
        "state/af/fleet-cache/lab/pools.json",
        &json!({
            "schema": "af/fleet-cache@2",
            "visibility": "infrastructure",
            "binding_id": identity,
            "source": "fleet-fixture",
            "subject": "pools",
            "observed_unix_ms": observed,
            "data": data,
        }),
    );
}

fn cache_admission_small_record(volume: &Path, unit: u64) -> u64 {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::statfs::{EXT4_SUPER_MAGIC, TMPFS_MAGIC, statfs};
        match statfs(volume).unwrap().filesystem_type() {
            EXT4_SUPER_MAGIC => {
                let cluster = std::env::var("AF_TEST_FLEET_EXPECT_CLUSTER_BYTES")
                    .ok()
                    .map_or(unit, |bytes| bytes.parse::<u64>().unwrap());
                let selinux =
                    match rustix::fs::getxattr(volume, c"security.selinux", &mut [0_u8; 0]) {
                        Err(rustix::io::Errno::NODATA | rustix::io::Errno::OPNOTSUPP) => 0,
                        _ => (16_u64 * 1024 * 1024).next_multiple_of(cluster),
                    };
                return 5 * cluster + (64_u64 * 1024).next_multiple_of(cluster) + selinux;
            }
            TMPFS_MAGIC => {
                return fs::read_to_string("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
            }
            _ => {}
        }
    }
    let _ = volume;
    unit
}

fn offer_cache_pools(machine: &Machine, node: &str) {
    machine.write(
        "pools",
        &json!({
            "static": [], "dynamic": [], "release": "explicit",
            "available": [{"node": node, "cpu_ids": [], "ram_gib": 1, "ssd_gib": 1}]
        }),
    );
}

fn connect_cache_broker(machine: &Machine, binary: Option<&Path>) {
    let host_key = key(machine, "host-key");
    key(machine, "management");
    link(
        machine,
        "management",
        "config/af/fleet/credentials/operator",
    );
    machine.write(
        "lab.afcontext",
        &json!({
            "schema": "af/fleet-context@1",
            "scope": "fleet-fixture",
            "management": {
                "host": "broker.invalid", "port": 22, "user": "operator", "host_key": host_key
            }
        }),
    );
    executable(
        &machine.path("bin/ssh"),
        r#"#!/bin/sh
for operation do :; done
case "$operation" in
  'control-api http://localhost/pools')
    [ ! -e offline ] || exit 75
    exec /bin/cat pools ;;
  'control-api http://localhost/dynamic/allocations') echo '[]' ;;
  *) exit 77 ;;
esac
"#,
    );

    offer_cache_pools(machine, "old-node");
    success(
        machine
            .af_using(
                binary,
                &[
                    "infra",
                    "connect",
                    "--context",
                    "lab",
                    "--from",
                    "lab.afcontext",
                    "--credential-ref",
                    "operator",
                ],
            )
            .output()
            .unwrap(),
    );
}

#[test]
fn fleet_cache_recalls_a_small_record_under_a_sub_gib_budget() {
    let machine = Machine::new();
    if !cache_can_stage(&machine.path("state")) {
        return;
    }
    connect_cache_broker(&machine, None);
    let status = || {
        as_json(
            machine
                .af(&["infra", "status", "--context", "lab", "--json"])
                .env("AF_STORAGE__MAX_BYTES", "128MiB")
                .output()
                .unwrap(),
        )
    };
    let fresh = status();
    assert_eq!(fresh["inventory"]["observation"]["freshness"], "fresh");
    assert!(
        machine
            .path("state/af/fleet-cache/lab/pools.json")
            .is_file()
    );
    fs::write(machine.path("offline"), []).unwrap();
    let stale = status();
    assert_eq!(stale["inventory"]["observation"]["freshness"], "stale");
    assert_eq!(stale["inventory"]["data"], fresh["inventory"]["data"]);
}

#[cfg(all(debug_assertions, target_os = "linux"))]
#[test]
fn fleet_cache_recalls_after_inline_ext4_staging_with_power_of_two_free_blocks() {
    let machine = Machine::new();
    use nix::sys::statfs::{EXT4_SUPER_MAGIC, statfs};
    if statfs(machine.path("state").as_path())
        .unwrap()
        .filesystem_type()
        != EXT4_SUPER_MAGIC
    {
        return;
    }
    connect_cache_broker(&machine, None);
    let status = || {
        as_json(
            machine
                .af(&["infra", "status", "--context", "lab", "--json"])
                .env("AF_STORAGE__MAX_BYTES", "128MiB")
                .env("AF_TEST_FLEET_EXT4_INLINE_FREE_BLOCKS", "262144")
                .output()
                .unwrap(),
        )
    };
    let fresh = status();
    assert_eq!(fresh["inventory"]["observation"]["freshness"], "fresh");
    assert!(
        machine
            .path("state/af/fleet-cache/lab/pools.json")
            .is_file()
    );
    assert!(!machine.path("state/af/fleet-cache/.staging").exists());
    fs::write(machine.path("offline"), []).unwrap();
    let stale = status();
    assert_eq!(stale["inventory"]["observation"]["freshness"], "stale");
    assert_eq!(stale["inventory"]["data"], fresh["inventory"]["data"]);
}

#[cfg(debug_assertions)]
#[test]
fn fleet_cache_counts_releases_installed_by_storage_dispatch_across_data_roots() {
    let machine = Machine::new();
    if !cache_can_stage(&machine.path("state")) {
        return;
    }
    connect_cache_broker(&machine, None);
    let keys = tempfile::tempdir().unwrap();
    let signer = common::Signer::new(keys.path());
    let releases = common::Sandbox::new().with_key(&signer);
    releases.install_pins("\"always\"");
    let baseline = machine.json(&["storage", "--json"])["total_bytes"]
        .as_u64()
        .unwrap();
    let reserve = cache_admission_small_record(
        &machine.path("state"),
        destination_allocation_unit(&machine),
    );
    let record = machine.path("state/af/fleet-cache/lab/pools.json");
    let status = |budget| {
        let result = as_json(
            machine
                .af(&["infra", "status", "--context", "lab", "--json"])
                .env("AF_STORAGE__MAX_BYTES", format!("{budget}B"))
                .output()
                .unwrap(),
        );
        assert_eq!(result["inventory"]["observation"]["freshness"], "fresh");
    };

    status(baseline + reserve);
    assert!(record.is_file());
    fs::remove_file(&record).unwrap();
    for (version, args) in [
        ("0.8.1", &["storage", "--json"][..]),
        ("0.8.2", &["storage", "prune", "--json"][..]),
    ] {
        let digest = releases.publish(version, false);
        releases.sign(version, &signer, None);
        let lock = common::Sandbox::lock(version, Some(&digest));
        let repo = releases.pinned_repo(version, &lock);
        let data = releases.path(&format!("data-{version}"));
        let dispatch = success(
            releases
                .command(common::af_binary())
                .current_dir(&repo)
                .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.path("home"))
                .env("XDG_DATA_HOME", &data)
                .args(args)
                .output()
                .unwrap(),
        );
        assert!(dispatch.contains(&format!("fake af {version} storage")));
        assert!(data.join(format!("af/versions/{version}/af")).is_file());
        let installed = data.join(format!("af/versions/{version}"));
        let retained = af_sandbox::storage::allocated_bytes(&installed).unwrap();
        assert!(retained > 0);
        let total = machine.json(&["storage", "--json"])["total_bytes"]
            .as_u64()
            .unwrap();
        assert!(total >= baseline + retained);
        status(total - retained + reserve);
        assert!(!record.exists());
    }
}

#[cfg(debug_assertions)]
#[test]
fn fleet_cache_admission_excludes_a_concurrent_bootstrap_copy() {
    use crate::install_script::{Installer, install_host, install_script};

    let Some(host) = install_host() else {
        return;
    };
    let machine = Machine::new();
    if !cache_can_stage(&machine.path("state")) {
        return;
    }
    connect_cache_broker(&machine, None);

    let installer = Installer::new();
    let version = "0.8.1";
    installer.sandbox.publish_for(version, host);
    let reached = installer.sandbox.path("copy-reached");
    let resume = installer.sandbox.path("resume-copy");
    let copy = installer.tools.join("cp");
    fs::remove_file(&copy).unwrap();
    common::executable(
        &copy,
        r#"#!/bin/sh
set -eu
/bin/cp "$@"
case "$2" in
  */versions/.*/*) ;;
  *) exit 0 ;;
esac
: > "$COPY_REACHED"
i=0
while [ ! -e "$RESUME_COPY" ]; do
    [ "$i" -lt 300 ] || exit 1
    i=$((i + 1))
    /bin/sleep 0.1
done
"#,
    );
    let child = installer
        .command(&install_script(), installer.tools.as_os_str(), &[])
        .env("AF_INSTALL_VERSION", version)
        .env("AF_INSTALL_ALLOW_UNSIGNED", "1")
        .env("AF_INSTALLER_FIXTURE_ACCOUNT", machine.path("home"))
        .env("COPY_REACHED", &reached)
        .env("RESUME_COPY", &resume)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = crate::task_interrupt::ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !reached.exists() {
        assert!(
            Instant::now() < deadline && child.0.as_mut().unwrap().try_wait().unwrap().is_none(),
            "bootstrap installer never reached release copy"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let versions = fs::canonicalize(installer.sandbox.versions()).unwrap();
    let key = af_telemetry::trace::sha256_digest(std::os::unix::ffi::OsStrExt::as_bytes(
        versions.as_os_str(),
    ))
    .replace(':', "-");
    assert_eq!(
        fs::read_link(machine.path(&format!("home/.af-storage-version-roots.v1/{key}"))).unwrap(),
        versions
    );
    assert!(!versions.join(version).exists());
    let status = || {
        let result = as_json(
            machine
                .af(&["infra", "status", "--context", "lab", "--json"])
                .env("AF_STORAGE__MAX_BYTES", "128MiB")
                .output()
                .unwrap(),
        );
        assert_eq!(result["inventory"]["observation"]["freshness"], "fresh");
    };
    let record = machine.path("state/af/fleet-cache/lab/pools.json");
    status();
    assert!(!record.exists());
    fs::write(resume, []).unwrap();
    success(child.0.take().unwrap().wait_with_output().unwrap());
    assert!(versions.join(version).join("af").is_file());
    status();
    assert!(record.is_file());
}

#[cfg(debug_assertions)]
#[test]
fn fleet_cache_admission_sees_alternate_xdg_roots_and_refuses_unreadable_receipts() {
    let machine = Machine::new();
    if !cache_can_stage(&machine.path("state")) {
        return;
    }
    connect_cache_broker(&machine, None);
    let keys = tempfile::tempdir().unwrap();
    let signer = common::Signer::new(keys.path());
    let releases = common::Sandbox::new().with_key(&signer);
    let version = "0.8.1";
    releases.publish(version, false);
    releases.sign(version, &signer, None);
    let workspace = releases.path(&format!("cache/af/workspaces/{}", "a".repeat(32)));
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("build"), vec![1; 32 << 20]).unwrap();
    success(
        releases
            .command(common::af_binary())
            .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.path("home"))
            .args(["self", "install", version])
            .output()
            .unwrap(),
    );
    let release = releases.versions().join(version);
    fs::write(release.join("retained"), vec![1; 32 << 20]).unwrap();

    let used = |path| af_sandbox::storage::allocated_bytes(path).unwrap();
    let total = machine.json(&["storage", "--json"])["total_bytes"]
        .as_u64()
        .unwrap();
    let reserve = cache_admission_small_record(
        &machine.path("state"),
        destination_allocation_unit(&machine),
    );
    assert!(total >= used(&release) + used(&workspace));
    let retained = used(&release).min(used(&workspace));
    assert!(retained > reserve);
    let status = |budget| {
        let result = as_json(
            machine
                .af(&["infra", "status", "--context", "lab", "--json"])
                .env("AF_STORAGE__MAX_BYTES", format!("{budget}B"))
                .output()
                .unwrap(),
        );
        assert_eq!(result["inventory"]["observation"]["freshness"], "fresh");
    };
    let record = machine.path("state/af/fleet-cache/lab/pools.json");
    // Omitting either retained entry would leave enough headroom to stage.
    status(total - retained + reserve);
    assert!(!record.exists());
    let roomy = 128 << 20;
    status(roomy);
    assert!(record.is_file());
    fs::remove_file(&record).unwrap();

    let receipt = release.join("receipt.toml");
    if nix::unistd::geteuid().is_root() {
        // Root can read a mode-000 file. Use a directory to force a read error.
        fs::remove_file(&receipt).unwrap();
        fs::create_dir(&receipt).unwrap();
    } else {
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let report = success(machine.af(&["storage", "--verbose"]).output().unwrap());
    assert!(report.contains("receipt.toml"), "{report}");
    status(roomy);
    assert!(!record.exists());
}

#[cfg(debug_assertions)]
#[test]
fn fleet_cache_staging_keeps_the_old_record_and_stays_within_budget() {
    let machine = Machine::new();
    let binary = std::env::var_os("AF_TEST_FLEET_PAIRED_BINARY").map(PathBuf::from);
    let cli = |args: &[&str]| machine.af_using(binary.as_deref(), args);
    connect_cache_broker(&machine, binary.as_deref());
    let offer = |node| offer_cache_pools(&machine, node);

    let offline = machine.path("offline");
    let root = fs::canonicalize(machine.path("state"))
        .unwrap()
        .join("af/fleet-cache");
    let record = root.join("lab/pools.json");
    let staging = root.join(".staging");
    let marker = machine.path("staged");
    let native_total = || {
        as_json(cli(&["storage", "--json"]).output().unwrap())["total_bytes"]
            .as_u64()
            .unwrap()
    };
    let bytes = |path: &Path| {
        let metadata = fs::symlink_metadata(path).unwrap();
        assert!(metadata.is_file());
        metadata.blocks() * 512
    };
    let unit = destination_allocation_unit(&machine);
    let status = |budget| {
        let mut command = cli(&["infra", "status", "--context", "lab", "--json"]);
        command.env("AF_STORAGE__MAX_BYTES", format!("{budget}B"));
        command
    };
    let check = |brief: &Value, freshness, node: &str| {
        assert_eq!(brief["inventory"]["observation"]["freshness"], freshness);
        assert_eq!(brief["inventory"]["data"]["hosts"][0]["node"], node);
    };
    let read = |budget| as_json(status(budget).output().unwrap());
    let without_stage = |budget| {
        let mut command = status(budget);
        // The optional external witness stops either binary before publication,
        // including the published head, which has no built-in staging pause.
        if let Some(hook) = std::env::var_os("AF_TEST_FLEET_PAIRED_SYNC_HOOK") {
            let preload = if cfg!(target_os = "macos") {
                "DYLD_INSERT_LIBRARIES"
            } else {
                "LD_PRELOAD"
            };
            command
                .env(preload, hook)
                .env("AF_PAIRED_CACHE_ROOT", &staging)
                .env("AF_PAIRED_SYNC_MARKER", &marker);
        } else {
            command.env("AF_TEST_FLEET_CACHE_PAUSE", &marker);
        }
        let child = command
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = crate::task_interrupt::ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(10);
        while writer.0.as_mut().unwrap().try_wait().unwrap().is_none() {
            if marker.exists() {
                let measured = af_sandbox::storage::allocated_bytes(&root).unwrap();
                let published = if record.exists() { bytes(&record) } else { 0 };
                let staged_bytes = measured - published;
                let before_exit = native_total();
                let mut writer = writer.0.take().unwrap();
                writer.kill().unwrap();
                writer.wait().unwrap();
                let after_exit = native_total();
                let after_exit_disk = af_sandbox::storage::allocated_bytes(&root).unwrap();
                eprintln!(
                    "budget={budget} native_during={before_exit} native_after_kill={after_exit} \
                     file_bytes_during={measured} file_bytes_after_kill={after_exit_disk} \
                     published={published} staged={staged_bytes}"
                );
                assert_eq!(after_exit, before_exit);
                assert_eq!(after_exit_disk, measured);
                panic!("refused write reached synced staging");
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        as_json(writer.0.take().unwrap().wait_with_output().unwrap())
    };

    let alternate = machine.path("alternate");
    let alternate_record = alternate.join("af/fleet-cache/lab/pools.json");
    let alternate_total = || {
        as_json(
            cli(&["storage", "--json"])
                .env("XDG_STATE_HOME", &alternate)
                .output()
                .unwrap(),
        )["total_bytes"]
            .as_u64()
            .unwrap()
    };
    let baseline = native_total();
    if !cache_can_stage(&machine.path("state")) {
        check(&read(baseline + unit), "fresh", "old-node");
        assert!(!record.exists());
        let fresh = read(baseline + (8 << 30));
        check(&fresh, "fresh", "old-node");
        assert_eq!(native_total(), baseline);
        seed_cache(&machine, &fresh["inventory"]["data"]);
        let old = fs::read(&record).unwrap();
        let full = native_total();
        offer("new-node");
        check(&without_stage(full), "fresh", "new-node");
        check(&without_stage(full + (8 << 30)), "fresh", "new-node");
        assert!(!staging.exists());
        assert_eq!(native_total(), full);
        assert_eq!(fs::read(&record).unwrap(), old);
        fs::write(&offline, []).unwrap();
        check(&read(full), "stale", "old-node");
        eprintln!(
            "unqualified volume: budget={full} native={full} cache_file={}",
            bytes(&record)
        );
        return;
    }
    let first_budget = baseline + cache_admission_small_record(&machine.path("state"), unit);
    if let Ok(case) = std::env::var("AF_TEST_FLEET_PAIRED_CASE") {
        let budget = if case == "first" {
            let budget = baseline + unit - 1;
            check(&without_stage(budget), "fresh", "old-node");
            assert!(!record.exists());
            assert_eq!(native_total(), baseline);
            budget
        } else {
            check(&read(first_budget), "fresh", "old-node");
            let old = fs::read(&record).unwrap();
            let full = native_total();
            let (node, budget) = match case.as_str() {
                "refresh" => ("new-node".to_owned(), full),
                "oversized" => ("x".repeat(4 * unit as usize), full + unit),
                _ => panic!("unknown fleet paired control: {case}"),
            };
            offer(&node);
            check(&without_stage(budget), "fresh", &node);
            assert_eq!(fs::read(&record).unwrap(), old);
            assert_eq!(native_total(), full);
            budget
        };
        eprintln!(
            "case={case} budget={budget} native_after={} cache_file_bytes={}",
            native_total(),
            af_sandbox::storage::allocated_bytes(&root).unwrap()
        );
        return;
    }
    check(&without_stage(baseline + unit - 1), "fresh", "old-node");
    assert!(!record.exists() && !staging.exists());
    assert_eq!(native_total(), baseline);

    let cache_bytes = std::env::var("AF_TEST_FLEET_EXPECT_CLUSTER_BYTES")
        .ok()
        .map_or(unit, |bytes| bytes.parse::<u64>().unwrap());
    let allocation_marker = machine.path("allocated");
    let mut first = crate::task_interrupt::ChildGuard(Some(
        status(first_budget)
            .env("AF_TEST_FLEET_CACHE_PAUSE_ALLOCATED", &allocation_marker)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !allocation_marker.exists() {
        assert!(
            Instant::now() < deadline && first.0.as_mut().unwrap().try_wait().unwrap().is_none(),
            "first writer never reached the allocated stage"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!record.exists());
    assert_eq!(
        af_sandbox::storage::allocated_bytes(&staging).unwrap(),
        cache_bytes
    );
    assert_eq!(native_total(), baseline + cache_bytes);
    assert_eq!(alternate_total(), baseline + cache_bytes);
    eprintln!(
        "first stage: budget={first_budget} native={} staged={cache_bytes}",
        baseline + cache_bytes
    );
    let mut killed = first.0.take().unwrap();
    killed.kill().unwrap();
    assert!(!killed.wait().unwrap().success());
    assert_eq!(alternate_total(), baseline + cache_bytes);
    let recovered = as_json(
        status(first_budget)
            .env("XDG_STATE_HOME", &alternate)
            .output()
            .unwrap(),
    );
    check(&recovered, "fresh", "old-node");
    assert!(!staging.exists());
    assert_eq!(bytes(&alternate_record), cache_bytes);
    assert_eq!(alternate_total(), baseline + cache_bytes);
    assert_eq!(native_total(), baseline + cache_bytes);
    fs::remove_file(&alternate_record).unwrap();
    assert_eq!(alternate_total(), baseline);
    check(&read(first_budget), "fresh", "old-node");
    let old = fs::read(&record).unwrap();
    let old_bytes = bytes(&record);
    assert_eq!(old_bytes, cache_bytes);
    let full = native_total();
    assert_eq!(full, baseline + old_bytes);

    offer("new-node");
    let sibling = as_json(
        status(first_budget)
            .env("XDG_STATE_HOME", &alternate)
            .output()
            .unwrap(),
    );
    check(&sibling, "fresh", "new-node");
    assert!(!alternate_record.exists());
    assert_eq!(alternate_total(), full);
    check(&without_stage(full), "fresh", "new-node");
    assert_eq!(
        fs::read(&record).unwrap(),
        old,
        "equal-size refresh at the limit"
    );
    let large = "x".repeat(usize::try_from(4 * unit).unwrap());
    offer(&large);
    check(&without_stage(full + unit), "fresh", &large);
    assert_eq!(fs::read(&record).unwrap(), old);
    assert!(!staging.exists());
    assert_eq!(native_total(), full);

    offer("new-node");
    let peak = full + cache_bytes;
    let admission_budget = full + cache_admission_small_record(&root, unit);
    for kill in [true, false] {
        let child = status(admission_budget)
            .env("AF_TEST_FLEET_CACHE_PAUSE", &marker)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = crate::task_interrupt::ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            assert!(
                Instant::now() < deadline
                    && writer.0.as_mut().unwrap().try_wait().unwrap().is_none(),
                "writer never reached synced staging"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut staged = fs::read_dir(&staging).unwrap();
        let staged_path = staged.next().unwrap().unwrap().path();
        assert!(staged.next().is_none());
        assert_eq!(bytes(&staged_path), cache_bytes);
        assert_eq!(bytes(&record), old_bytes);
        assert_eq!(native_total(), peak);
        assert_eq!(fs::read(&record).unwrap(), old);
        eprintln!(
            "refresh stage: budget={admission_budget} native={peak} published={old_bytes} staged={cache_bytes} kill={kill}"
        );

        fs::write(&offline, []).unwrap();
        check(&read(peak), "stale", "old-node");
        fs::remove_file(&offline).unwrap();
        assert_eq!(alternate_total(), peak);
        let mut writer = writer.0.take().unwrap();
        if kill {
            writer.kill().unwrap();
            assert!(!writer.wait().unwrap().success());
            assert_eq!(native_total(), peak);
            assert_eq!(
                bytes(&staged_path) + bytes(&record),
                cache_bytes + old_bytes
            );
            fs::write(&offline, []).unwrap();
            check(&read(peak), "stale", "old-node");
            fs::remove_file(&offline).unwrap();
            fs::remove_file(&marker).unwrap();
            // Even a refresh with no spare block reclaims the dead writer's stage.
            let sibling = as_json(
                status(full)
                    .env("XDG_STATE_HOME", &alternate)
                    .output()
                    .unwrap(),
            );
            check(&sibling, "fresh", "new-node");
            assert!(!alternate_record.exists());
            assert_eq!(fs::read(&record).unwrap(), old);
        } else {
            fs::remove_file(&marker).unwrap();
            check(
                &as_json(writer.wait_with_output().unwrap()),
                "fresh",
                "new-node",
            );
            fs::write(&offline, []).unwrap();
            check(&read(peak), "stale", "new-node");
        }
        assert_eq!(native_total(), full);
        assert!(!staging.exists());
    }

    // A real Task reaches admission while the fleet writer has measured its headroom.
    fs::remove_file(&offline).unwrap();
    let before = machine.path("before-allocation");
    let allocated = machine.path("after-allocation");
    let blocked = machine.path("producer-blocked");
    let task_store = machine.path("overlap-task-store");
    let warm_cache = machine.path("warm-cache");
    let warm_root = warm_cache.join("af/task-build-cache");
    let home = machine.path("home");
    let state_home = machine.path("state");
    let mut writer = crate::task_interrupt::ChildGuard(Some(
        status(admission_budget)
            .env("AF_TEST_FLEET_CACHE_PAUSE_BEFORE_ALLOCATE", &before)
            .env("AF_TEST_FLEET_CACHE_PAUSE_ALLOCATED", &allocated)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let await_marker = |path: &Path| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "missing marker: {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    await_marker(&before);
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            crate::task_warm_checks::produce_warm_cache(
                &home,
                &warm_cache,
                &state_home,
                &blocked,
                &task_store,
            );
        });
        await_marker(&blocked);
        assert!(!task_store.exists());
        assert_eq!(native_total(), full);
        assert_eq!(af_sandbox::storage::allocated_bytes(&staging).unwrap(), 0);
        fs::remove_file(&before).unwrap();
        await_marker(&allocated);
        assert_eq!(native_total(), peak);
        assert_eq!(
            af_sandbox::storage::allocated_bytes(&staging).unwrap(),
            cache_bytes
        );
        assert_eq!(bytes(&record), old_bytes);
        assert!(!task_store.exists());
        assert!(!warm_root.exists());
        eprintln!(
            "Task Store overlap: budget={admission_budget} before={full} allocated={peak} published={old_bytes} staged={cache_bytes}"
        );
        fs::remove_file(&allocated).unwrap();
        check(
            &as_json(writer.0.take().unwrap().wait_with_output().unwrap()),
            "fresh",
            "new-node",
        );
        task.join().unwrap();
    });

    // The producer has exited, and its retained build is in a different XDG cache home.
    // An empty root and the producer's root must observe the same machine allocation.
    let warm_bytes = af_sandbox::storage::allocated_bytes(&warm_root).unwrap();
    assert!(warm_bytes > 0);
    assert!(bytes(&task_store.join("events.sqlite")) > 0);
    let with_warm = native_total();
    let producer_total = as_json(
        cli(&["storage", "--json"])
            .env("XDG_CACHE_HOME", &warm_cache)
            .output()
            .unwrap(),
    )["total_bytes"]
        .as_u64()
        .unwrap();
    assert_eq!(with_warm, producer_total);
    let retained = fs::read(&record).unwrap();
    offer("after-warm");
    let boundary = with_warm - warm_bytes + cache_admission_small_record(&root, unit);
    check(&without_stage(boundary), "fresh", "after-warm");
    assert_eq!(fs::read(&record).unwrap(), retained);
    eprintln!(
        "sequential cross-root warm cache: budget={boundary} native={with_warm} warm={warm_bytes}"
    );
}

fn key(machine: &Machine, name: &str) -> String {
    success(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(machine.path(name))
            .output()
            .unwrap(),
    );
    fs::read_to_string(machine.path(&format!("{name}.pub")))
        .unwrap()
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

fn link(machine: &Machine, key: &str, destination: &str) {
    let destination = machine.path(destination);
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    symlink(machine.path(key), destination).unwrap();
}

fn quoted(path: &Path) -> String {
    shell_words::quote(path.to_str().unwrap()).into_owned()
}

struct Endpoint {
    address: (&'static str, u16),
    #[cfg(target_os = "macos")]
    _server: loopback::Server,
}

fn endpoint(machine: &Machine, sshd: &Path, name: &str, allowed: &[(&str, &str)]) -> Endpoint {
    let authorized = allowed
        .iter()
        .map(|(key, command)| format!("restrict,command=\"{command}\" {key}\n"))
        .collect::<String>();
    fs::write(machine.path(&format!("{name}.keys")), authorized).unwrap();
    let config = machine.path(&format!("{name}.sshd"));
    let log = machine.path(&format!("{name}.sshd.log"));
    fs::write(&config, format!(
        "HostKey {}\nAuthorizedKeysFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\n",
        quoted(&machine.path("host-key")),
        quoted(&machine.path(&format!("{name}.keys")))
    )).unwrap();
    #[cfg(target_os = "macos")]
    {
        let server = loopback::Server::start(sshd, config, log);
        Endpoint {
            address: ("127.0.0.1", server.port),
            _server: server,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        executable(
            &machine.path(&format!("{name}.proxy")),
            &format!(
                "#!/bin/sh\nexec {} -i -e -f {} 2>>{}\n",
                quoted(sshd),
                quoted(&config),
                quoted(&log),
            ),
        );
        let host = match name {
            "broker" => "broker.invalid",
            "project" => "project.invalid",
            _ => unreachable!("unknown SSH fixture endpoint {name}"),
        };
        Endpoint {
            address: (host, 22),
        }
    }
}

fn ssh_fixture(machine: &Machine) {
    // Keep stdio on Linux so this also runs in gates that forbid TCP listeners.
    let transport = if cfg!(target_os = "macos") {
        "exec /usr/bin/ssh \"$@\"".to_owned()
    } else {
        format!(
            "[ -n \"$reader\" ] || exit 255\nexec /usr/bin/ssh -o \"ProxyCommand={}/$reader.proxy\" \"$@\"",
            quoted(machine.root.path())
        )
    };
    executable(
        &machine.path("bin/ssh"),
        &format!(
            r#"#!/bin/sh
for arg do
  case "$arg" in
    broker.invalid) reader=broker ;;
    project.invalid) reader=project ;;
  esac
  operation=$arg
done
case "$operation" in
  'control-api '*)
    if [ -f {first_reader} ] && [ "$operation" != "$(cat {first_reader})" ]; then
      while [ ! -e {first_request} ]; do /bin/sleep 0.05; done
    fi ;;
esac
{transport}
"#,
            first_reader = quoted(&machine.path("first-reader")),
            first_request = quoted(&machine.path("first-request")),
        ),
    );
}

// A forced command can survive the client disconnect in its own SSH session.
// Release it explicitly on both success and unwind, with a finite remote fallback.
struct PoolsHold<'a>(&'a Machine);

impl<'a> PoolsHold<'a> {
    fn start(machine: &'a Machine, seconds: u8) -> Self {
        fs::write(machine.path("hold-pools"), seconds.to_string()).unwrap();
        Self(machine)
    }
}

impl Drop for PoolsHold<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.path("hold-pools"));
        let active = self.0.path("pools-held");
        let deadline = Instant::now() + Duration::from_secs(5);
        while active.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !std::thread::panicking() {
            assert!(!active.exists(), "forced pools command did not release");
        }
    }
}

#[cfg(target_os = "macos")]
mod loopback {
    use std::fs::File;
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use crate::task_interrupt::ChildGuard;

    const POLL: Duration = Duration::from_millis(10);

    pub(super) struct Server {
        pub(super) port: u16,
        stop: Sender<()>,
        worker: Option<JoinHandle<()>>,
        log: PathBuf,
    }

    impl Server {
        pub(super) fn start(sshd: &Path, config: PathBuf, log: PathBuf) -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let (stop, stopped) = mpsc::channel();
            let sshd = sshd.to_owned();
            let stderr = File::create(&log).unwrap();
            let worker = thread::spawn(move || {
                let mut children: Vec<ChildGuard> = Vec::new();
                while stopped.recv_timeout(POLL) == Err(RecvTimeoutError::Timeout) {
                    children.retain_mut(|child| {
                        if af_process::reap::try_wait(child.0.as_mut().unwrap())
                            .unwrap()
                            .is_some()
                        {
                            child.0 = None;
                        }
                        child.0.is_some()
                    });
                    let (stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == ErrorKind::WouldBlock => continue,
                        Err(error) => panic!("accepting fixture SSH connection: {error}"),
                    };
                    // Apple's inetd-mode sshd needs a connected TCP socket on both descriptors
                    // to create the audit session for its forced command.
                    // The temporary Command closes the parent's socket copies after spawn.
                    let child = af_process::spawn(
                        Command::new(&sshd)
                            .args(["-i", "-e", "-f"])
                            .arg(&config)
                            .stdin(Stdio::from(OwnedFd::from(stream.try_clone().unwrap())))
                            .stdout(Stdio::from(OwnedFd::from(stream)))
                            .stderr(Stdio::from(stderr.try_clone().unwrap())),
                    )
                    .unwrap();
                    children.push(ChildGuard(Some(child)));
                }
            });
            Self {
                port,
                stop,
                worker: Some(worker),
                log,
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            if let Err(error) = self.worker.take().unwrap().join()
                && !thread::panicking()
            {
                std::panic::resume_unwind(error);
            }
            if thread::panicking()
                && let Ok(log) = std::fs::read_to_string(&self.log)
            {
                eprintln!("{}:\n{log}", self.log.display());
            }
        }
    }

    pub(super) fn disconnected() -> (OwnedFd, (&'static str, u16)) {
        use rustix::io::{FdFlags, fcntl_setfd};
        use rustix::net::{AddressFamily, SocketType, bind, getsockname, socket};

        // Reserve the ephemeral port without listening, so no SSH handshake is possible.
        let socket = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
        fcntl_setfd(&socket, FdFlags::CLOEXEC).unwrap();
        bind(&socket, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = SocketAddrV4::try_from(getsockname(&socket).unwrap()).unwrap();
        (socket, ("127.0.0.1", address.port()))
    }
}

#[test]
fn pinned_ssh_broker_and_project_origin_keep_independent_read_authority() {
    let sshd = Path::new("/usr/sbin/sshd");
    assert!(
        sshd.is_file() && Path::new("/usr/bin/ssh").is_file(),
        "OpenSSH integration fixture requires /usr/sbin/sshd and /usr/bin/ssh"
    );
    let machine = Machine::new();
    let (repo, _, _) = crate::task_planning::setup(machine.root.path(), false, false);
    let plan = machine
        .af(&["task", "plan", "--file", "ticket.json", "--json"])
        .current_dir(&repo)
        .output()
        .unwrap();
    as_json(plan);
    let project = project_for(&machine, &repo);
    let project_id = project["project_id"].as_str().unwrap();
    let workspace = &project["workspaces"][0];
    let state = Path::new(workspace["state"].as_str().unwrap());
    let store_id = format!("sha256:{}", af_telemetry::trace::store_id(state).unwrap());
    let database = state.join("events.sqlite");
    let _anchor = pin_planned_database(&database);
    let planned_database = sqlite_bytes(&database);
    let waiting = as_json(
        machine
            .af(&["task", "run", "--execute", "pagination-cli", "--json"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    assert_eq!(waiting["phase"]["reason"], "needs_plan_review");
    assert_eq!(sqlite_bytes(&database), planned_database);
    let native_history = sqlite_files(state);
    assert_eq!(native_history.len(), 3);

    let host_key = key(&machine, "host-key");
    let wrong_host_key = key(&machine, "wrong-host-key");
    let management_key = key(&machine, "management");
    let owner_key = key(&machine, "owner");
    link(
        &machine,
        "management",
        "config/af/fleet/credentials/operator",
    );
    link(
        &machine,
        "management",
        "config/af/fleet/project-credentials/lab/project",
    );
    machine.write(
        "pools.json",
        &json!({
            "static": ["static-builder", "static-runner"], "dynamic": ["dynamic-worker"], "release": "explicit",
            "available": [{"node":"host-a", "cpu_ids":[0,1,2,3,3], "ram_gib":8, "ssd_gib":120,
                            "static_available":{"cpu_ids":[0,1], "ram_gib":4, "ssd_gib":90}}]
        }),
    );
    machine.write("allocations.json", &json!([
        {"vmid":101,"name":"dynamic-worker","node":"host-a","power":"stopped","state":"reserved","task":"private-native-task",
         "charged":{"cpu_ids":[],"ram_gib":0,"ssd_gib":80_000_000_000_f64 / 1_073_741_824.0}},
        {"vmid":102,"name":null,"node":null,"power":null,"state":null,"task":null}
    ]));
    executable(
        &machine.path("broker"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$SSH_ORIGINAL_COMMAND" >> {requests}
if [ -f {first_reader} ] && [ "$SSH_ORIGINAL_COMMAND" = "$(cat {first_reader})" ]; then
  : > {first_request}
fi
case "$SSH_ORIGINAL_COMMAND" in
  'control-api http://localhost/pools')
    [ ! -e {temporary} ] || exit 75
    if [ -f {hold} ]; then
      : > {held}
      remaining=$(cat {hold})
      while [ -e {hold} ] && [ "${{remaining:-0}}" -gt 0 ]; do
        /bin/sleep 1
        remaining=$((remaining - 1))
      done
      rm -f {held}
      [ -e {hold} ] || exit 75
    fi
    exec /bin/cat {pools} ;;
  'control-api http://localhost/dynamic/allocations')
    [ ! -e {temporary_allocations} ] || exit 75
    exec /bin/cat {allocations} ;;
  *) exit 77 ;;
esac
"#,
            requests = quoted(&machine.path("requests")),
            first_reader = quoted(&machine.path("first-reader")),
            first_request = quoted(&machine.path("first-request")),
            temporary = quoted(&machine.path("temporary")),
            temporary_allocations = quoted(&machine.path("temporary-allocations")),
            hold = quoted(&machine.path("hold-pools")),
            held = quoted(&machine.path("pools-held")),
            pools = quoted(&machine.path("pools.json")),
            allocations = quoted(&machine.path("allocations.json"))
        ),
    );
    let reader = format!(
        "exec env HOME={} AF_TEST_WAKE_ACCOUNT_HOME={} XDG_CONFIG_HOME={} TMPDIR={} {} cluster origin-read --scope fleet-fixture --origin project --project {} --workspace {} --principal owner --allow-plan-decisions --state-home {}",
        quoted(&machine.path("home")),
        quoted(&machine.path("home")),
        quoted(&machine.path("config")),
        quoted(&machine.path("tmp")),
        quoted(common::af_binary()),
        project_id,
        shell_words::quote(workspace["label"].as_str().unwrap()),
        quoted(&machine.path("state")),
    );
    // The remote fixture chooses its result after auth, independently of all client arguments.
    executable(
        &machine.path("project"),
        &format!(
            r#"#!/bin/sh
[ "$SSH_ORIGINAL_COMMAND" = 'af cluster origin-read' ] || exit 77
[ ! -e {} ] || exit 75
if [ -e {} ]; then exec /bin/cat {}; fi
{reader}
"#,
            quoted(&machine.path("project-offline")),
            quoted(&machine.path("project-stale")),
            quoted(&machine.path("project-observation.json"))
        ),
    );
    let broker = endpoint(
        &machine,
        sshd,
        "broker",
        &[(&management_key, &quoted(&machine.path("broker")))],
    );
    let project = endpoint(
        &machine,
        sshd,
        "project",
        &[(&owner_key, &quoted(&machine.path("project")))],
    );
    #[cfg(target_os = "macos")]
    let (_reserved_port, disconnected) = loopback::disconnected();
    #[cfg(not(target_os = "macos"))]
    let disconnected = ("offline.invalid", 22);
    ssh_fixture(&machine);
    let user = success(Command::new("id").arg("-un").output().unwrap());
    let target = |(host, port): (&str, u16), pin: &str| json!({"host":host,"port":port,"user":user.trim(),"host_key":pin});
    let origin = |address, id: &str| {
        json!({
            "target":target(address, &host_key), "project_id":project_id, "store_id":id
        })
    };
    let descriptor = json!({
        "schema":"af/fleet-context@1","scope":"fleet-fixture","cluster":"absent",
        "management":target(broker.address,&host_key),
        "origins":{"project":origin(project.address,&store_id)}
    });
    let validator = schemas::validator("fleet-briefing-v3.json");
    schemas::valid(&schemas::validator("fleet-context-v1.json"), &descriptor);
    machine.write("lab.afcontext", &descriptor);
    let connect = |alias, file| {
        machine
            .af(&[
                "infra",
                "connect",
                "--context",
                alias,
                "--from",
                file,
                "--credential-ref",
                "operator",
            ])
            .output()
            .unwrap()
    };
    let mut wrong = descriptor.clone();
    wrong["management"]["host_key"] = json!(wrong_host_key);
    machine.write("wrong.afcontext", &wrong);
    require_failure(
        connect("bad", "wrong.afcontext"),
        "server identity mismatch",
    );
    assert!(!machine.path("config/af/fleet/contexts/bad.json").exists());
    assert!(!machine.path("requests").exists());
    let pools_operation = "control-api http://localhost/pools";
    let allocations_operation = "control-api http://localhost/dynamic/allocations";
    fs::write(machine.path("first-reader"), allocations_operation).unwrap();
    let first = {
        let _hold = PoolsHold::start(&machine, 2);
        success(connect("lab", "lab.afcontext"))
    };
    let requests = fs::read_to_string(machine.path("requests")).unwrap();
    assert_eq!(
        requests.lines().collect::<Vec<_>>(),
        [allocations_operation, pools_operation]
    );
    fs::remove_file(machine.path("first-reader")).unwrap();
    fs::remove_file(machine.path("first-request")).unwrap();
    assert!(
        first.contains("pinned management reader is authenticated"),
        "{first}"
    );
    let binding_path = machine.path("config/af/fleet/contexts/lab.json");
    let bytes = fs::read(&binding_path).unwrap();
    schemas::valid(
        &schemas::validator("fleet-binding-v1.json"),
        &serde_json::from_slice(&bytes).unwrap(),
    );
    let bound_at = fs::metadata(&binding_path).unwrap().modified().unwrap();
    success(connect("lab", "lab.afcontext"));
    assert_eq!(
        fs::metadata(&binding_path).unwrap().modified().unwrap(),
        bound_at
    );
    let mut different = descriptor.clone();
    different["scope"] = json!("different-scope");
    machine.write("collision.afcontext", &different);
    require_failure(
        connect("lab", "collision.afcontext"),
        "already has a different binding",
    );
    assert_eq!(fs::read(binding_path).unwrap(), bytes);
    fs::write(machine.path("temporary-allocations"), "").unwrap();
    require_failure(
        connect("incomplete", "lab.afcontext"),
        "Management allocations capability: reader unavailable",
    );
    assert!(
        !machine
            .path("config/af/fleet/contexts/incomplete.json")
            .exists()
    );
    fs::remove_file(machine.path("temporary-allocations")).unwrap();

    let brief = machine.json(&["infra", "--json"]);
    schemas::valid(&validator, &brief);
    assert_eq!(brief["context"], "lab");
    assert_eq!(brief["discovery"], "ready");
    assert!(brief["desired_footprint"].is_null());
    let status = machine.json(&["infra", "status", "--context", "lab", "--json"]);
    schemas::valid(&validator, &status);
    assert_eq!(status["next_action"]["action"], "run");
    assert!(
        status["next_action"]["reason"]
            .as_str()
            .unwrap()
            .contains("af infra inspect --context lab --credential-ref <ref>")
    );
    let inventory = &status["inventory"]["data"];
    assert_eq!(inventory["hosts"].as_array().unwrap().len(), 1);
    let host = &inventory["hosts"][0];
    assert_eq!(host["available"]["cpu_ids"], json!([0, 1, 2, 3]));
    assert_eq!(host["available"]["ram_gib"].as_f64(), Some(8.0));
    assert_eq!(host["available"]["ssd_gib"].as_f64(), Some(120.0));
    assert_eq!(host["static_available"]["cpu_ids"], json!([0, 1]));
    assert_eq!(host["static_available"]["ram_gib"].as_f64(), Some(4.0));
    assert_eq!(host["static_available"]["ssd_gib"].as_f64(), Some(90.0));
    assert!(host["physical_totals"].is_null() && host["reservations"].is_null());
    assert!(status["inventory"]["observation"]["revision"].is_null());
    assert_eq!(inventory["pools"], Value::Null);
    let text = success(
        machine
            .af(&["infra", "status", "--context", "lab"])
            .output()
            .unwrap(),
    );
    assert!(
        text.contains("4 allocatable vCPUs")
            && text.contains("Storage pool inventory unknown")
            && text.contains("Next run"),
        "{text}"
    );
    for vm in ["static-builder", "static-runner", "dynamic-worker"] {
        assert!(!text.contains(vm), "{text}");
    }
    let allocations = machine.json(&["infra", "allocations", "--context", "lab", "--json"]);
    let vms = &allocations["allocations"]["data"];
    assert_eq!(vms[0]["name"], "dynamic-worker");
    assert_eq!(vms[0]["power"], "stopped");
    schemas::valid(&validator, &allocations);
    assert_eq!(
        vms[0]["charged"]["ssd_gib"],
        json!(80_000_000_000_f64 / 1_073_741_824.0)
    );
    assert!(vms[0]["executor"].is_null() && vms[1]["node"].is_null());
    assert!(vms[1]["charged"].is_null());
    let text = success(
        machine
            .af(&["infra", "allocations", "--context", "lab"])
            .output()
            .unwrap(),
    );
    assert!(
        text.lines().any(|line| line.contains("VM 101")
            && line.contains("power stopped")
            && line.contains("80 GB disk")),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line.contains("VM 102")
            && line.contains("host unknown")
            && line.contains("charges unknown")),
        "{text}"
    );
    assert!(!allocations.to_string().contains("private-native-task"));

    let cache = machine.path("state/af/fleet-cache/lab/pools.json");
    if !cache_can_stage(&machine.path("state")) {
        assert!(!cache.exists());
        seed_cache(&machine, inventory);
    }
    let mut record: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    schemas::valid(&schemas::validator("fleet-cache-v2.json"), &record);
    fs::write(machine.path("temporary"), "").unwrap();
    require_failure(
        connect("incomplete", "lab.afcontext"),
        "Management pools capability: reader unavailable",
    );
    assert!(
        !machine
            .path("config/af/fleet/contexts/incomplete.json")
            .exists()
    );
    let stale = machine.json(&["infra", "status", "--context", "lab", "--json"]);
    assert_eq!(stale["inventory"]["observation"]["freshness"], "stale");
    assert_eq!(stale["inventory"]["data"], *inventory);
    assert_eq!(stale["next_action"]["action"], "wait");
    record["observed_unix_ms"] = json!(1);
    fs::write(&cache, record.to_string()).unwrap();
    let expired = machine.json(&["infra", "status", "--context", "lab", "--json"]);
    assert!(expired["inventory"]["data"].is_null());
    assert!(!cache.exists());
    fs::remove_file(machine.path("temporary")).unwrap();

    for (first, second) in [
        (pools_operation, allocations_operation),
        (allocations_operation, pools_operation),
    ] {
        let previous = fs::metadata(machine.path("requests")).unwrap().len() as usize;
        fs::write(machine.path("first-reader"), first).unwrap();
        let hold = PoolsHold::start(&machine, 5);
        let partial = as_json(
            machine
                .af(&["infra", "--context", "lab", "--json"])
                .env("AF_TEST_FLEET_COMMAND_DEADLINE_MS", "2500")
                .output()
                .unwrap(),
        );
        drop(hold);
        let requests = fs::read_to_string(machine.path("requests")).unwrap();
        assert_eq!(
            requests[previous..].lines().collect::<Vec<_>>(),
            [first, second]
        );
        fs::remove_file(machine.path("first-reader")).unwrap();
        fs::remove_file(machine.path("first-request")).unwrap();
        assert_eq!(partial["discovery"], "partial", "{first}: {partial}");
        assert_eq!(
            partial["next_action"]["reason"],
            "A management reader exceeded the command deadline"
        );
        assert_eq!(
            partial["inventory"]["observation"]["freshness"],
            "unavailable"
        );
        assert!(partial["inventory"]["data"].is_null());
        assert_eq!(partial["inventory"]["timed_out"], true);
        assert_eq!(partial["allocations"]["observation"]["freshness"], "fresh");
        assert_eq!(partial["allocations"]["timed_out"], false);
        assert_eq!(partial["allocations"]["data"], *vms);
    }

    let denied = machine.json(&["cluster", "inbox", "--context", "lab", "--json"]);
    assert_eq!(denied["origins"][0]["observation"]["freshness"], "denied");
    assert!(denied["origins"][0]["data"].is_null());
    assert!(!denied.to_string().contains("pagination-cli"));
    fs::remove_file(machine.path("config/af/fleet/project-credentials/lab/project")).unwrap();
    link(
        &machine,
        "owner",
        "config/af/fleet/project-credentials/lab/project",
    );
    let work = machine.json(&["cluster", "--infra", "lab", "--json"]);
    assert_eq!(work["discovery"], "ready");
    assert_eq!(work["cluster"], "absent");
    assert_eq!(work["distributed_execution_ready"], false);
    let inbox = machine.json(&["cluster", "inbox", "--context", "lab", "--json"]);
    schemas::valid(&validator, &inbox);
    assert_eq!(inbox["next_action"]["action"], "run");
    let task = &inbox["origins"][0]["data"]["tasks"][0];
    assert_eq!(task["task_id"], "pagination-cli");
    assert_eq!(task["phase"], "waiting");
    assert_eq!(task["reason"], "needs_plan_review");
    assert_eq!(task["decision"]["plan_id"], waiting["plan_id"]);
    assert_eq!(task["decision"]["task_revision_id"], waiting["revision_id"]);
    assert!(task["decision"]["prepared_id"].is_null());
    assert_eq!(task["decision"]["developer"], "owner");
    assert!(task["placement"].is_null());
    assert!(task["observation"]["revision"].is_u64());
    let inbox_text = success(
        machine
            .af(&["cluster", "inbox", "--context", "lab"])
            .output()
            .unwrap(),
    );
    assert!(inbox_text.contains("may approve or reject plan") && inbox_text.contains("Next run"));

    // A read-only grant can list Tasks while the server withholds plan Decisions.
    let origin_reply = machine
        .af(&[
            "cluster",
            "origin-read",
            "--scope",
            "fleet-fixture",
            "--origin",
            "project",
            "--project",
            project_id,
            "--workspace",
            workspace["label"].as_str().unwrap(),
            "--principal",
            "reader",
            "--state-home",
            path(&machine.path("state")),
        ])
        .output()
        .unwrap();
    let mut wire = as_json(origin_reply);
    schemas::valid(&schemas::validator("fleet-origin-v1.json"), &wire);
    assert!(wire["origin"]["tasks"][0]["decision"].is_null());
    let current = wire["observed_unix_ms"].as_u64().unwrap();
    wire["observed_unix_ms"] = json!(current - 600_000);
    wire["origin"]["tasks"][0]["observation"]["observed_unix_ms"] =
        wire["observed_unix_ms"].clone();
    wire["origin"]["principal"] = json!("owner");
    wire["origin"]["tasks"][0]["decision"] = task["decision"].clone();
    machine.write("project-observation.json", &wire);
    fs::write(machine.path("project-stale"), "").unwrap();
    let stale = machine.json(&["cluster", "inbox", "--context", "lab", "--json"]);
    assert_eq!(stale["origins"][0]["observation"]["freshness"], "stale");
    assert!(stale["origins"][0]["data"]["tasks"][0]["decision"].is_null());
    fs::remove_file(machine.path("project-stale")).unwrap();
    fs::write(machine.path("project-offline"), "").unwrap();
    let offline = machine.json(&["cluster", "inbox", "--context", "lab", "--json"]);
    assert_eq!(
        offline["origins"][0]["observation"]["freshness"],
        "unavailable"
    );
    assert!(offline["origins"][0]["data"].is_null());
    fs::remove_file(machine.path("project-offline")).unwrap();

    let mut mixed = descriptor;
    mixed["origins"]["disconnected"] = origin(disconnected, &store_id);
    mixed["origins"]["mismatch"] = origin(project.address, &store_id);
    machine.write("mixed.afcontext", &mixed);
    success(connect("mixed", "mixed.afcontext"));
    let choices = machine.json(&["infra", "--json"]);
    assert_eq!(choices["configured_contexts"], json!(["lab", "mixed"]));
    assert!(choices["context"].is_null());
    let missing_keys = machine.json(&["cluster", "inbox", "--context", "mixed", "--json"]);
    assert!(
        missing_keys["origins"]
            .as_array()
            .unwrap()
            .iter()
            .all(|origin| {
                origin["observation"]["freshness"] == "missing_credential"
                    && origin["data"].is_null()
            })
    );

    for name in ["project", "disconnected", "mismatch"] {
        link(
            &machine,
            "owner",
            &format!("config/af/fleet/project-credentials/mixed/{name}"),
        );
    }
    let mixed = machine.json(&["cluster", "inbox", "--context", "mixed", "--json"]);
    assert_eq!(mixed["discovery"], "partial");
    assert_eq!(
        mixed["origins"][0]["observation"]["freshness"],
        "unavailable"
    );
    assert_eq!(
        mixed["origins"][1]["observation"]["freshness"],
        "identity_mismatch"
    );
    assert_eq!(mixed["origins"][2]["observation"]["freshness"], "fresh");
    assert_eq!(
        mixed["origins"][2]["data"]["tasks"][0]["task_id"],
        "pagination-cli"
    );
    assert_eq!(native_history, sqlite_files(state));
    assert!(
        !machine
            .path("state/af/fleet-cache/lab/waiting_tasks.json")
            .exists()
    );
    let requests = fs::read_to_string(machine.path("requests")).unwrap();
    assert!(requests.lines().any(|line| line.ends_with("/pools")));
    assert!(
        requests
            .lines()
            .any(|line| line.ends_with("/dynamic/allocations"))
    );
    assert!(requests.lines().all(|line| matches!(
        line,
        "control-api http://localhost/pools"
            | "control-api http://localhost/dynamic/allocations"
            | "af infra controller-v1"
    )));
}

#[test]
fn lifecycle_recovers_cross_client_with_cas_and_verified_retained_disk() {
    lifecycle_recovery(false);
}

#[test]
fn lifecycle_holds_create_evidence_across_controller_restart_and_releases_oversized_vm() {
    lifecycle_recovery(true);
}

struct LifecycleFixture {
    server: Machine,
    first: Machine,
    second: Machine,
    observer: Machine,
    host_key: String,
    _endpoint: Endpoint,
}

impl LifecycleFixture {
    fn new(scope: &str, manifest: &Value) -> Self {
        let server = Machine::new();
        let first = Machine::new();
        let second = Machine::new();
        let observer = Machine::new();
        let host_key = key(&server, "host-key");
        let reader_key = key(&server, "reader");
        let first_key = key(&server, "first");
        let second_key = key(&server, "second");

        let journal = server.path("journal");
        fs::create_dir(&journal).unwrap();
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o700)).unwrap();
        success(
            server
                .af(&[
                    "infra",
                    "controller-init",
                    "--state",
                    path(&journal),
                    "--scope",
                    scope,
                ])
                .output()
                .unwrap(),
        );
        require_failure(
            server
                .af(&[
                    "infra",
                    "controller-init",
                    "--state",
                    path(&journal),
                    "--scope",
                    scope,
                ])
                .output()
                .unwrap(),
            "Initializing infra journal",
        );

        schemas::valid(&schemas::validator("infra-config-v1.json"), manifest);
        server.write("infra.json", manifest);
        let fixture = server.path("control-api.py");
        fs::write(&fixture, include_str!("../fixtures/fleet/control-api.py")).unwrap();
        let broker = server.path("control-api");
        executable(
            &broker,
            &format!(
                "#!/bin/sh\nexec /usr/bin/python3 -IS {} {} \"$@\"\n",
                quoted(&fixture),
                quoted(server.root.path())
            ),
        );

        let disk_probe = server.path("disk-probe");
        executable(
            &disk_probe,
            &format!(
                "#!/bin/sh\nexec /usr/bin/python3 -IS {} {} --disk-proof \"$@\"\n",
                quoted(&fixture),
                quoted(server.root.path())
            ),
        );
        let reader = server.path("controller-reader");
        server.write("inventory.json", &json!([
        {"vmid": 700, "name": "unmanaged", "node": "b", "power": "running", "state": "allocated"}
    ]));
        let forced = format!(
            "exec {} infra controller-v1 --state {} --scope {scope} --policy {} --connection-ref {} --provider-credential-ref {} --control-api {} --disk-probe {}",
            quoted(common::af_binary()),
            quoted(&journal),
            quoted(&server.path("infra.json")),
            manifest["providers"][0]["connectionRef"].as_str().unwrap(),
            manifest["providers"][0]["credentialRef"].as_str().unwrap(),
            quoted(&broker),
            quoted(&disk_probe),
        );
        executable(
            &reader,
            &format!(
                r#"#!/bin/sh
case "$SSH_ORIGINAL_COMMAND" in
  'control-api http://localhost/pools')
    echo '{{"static":[],"dynamic":[],"release":"explicit","available":[{{"node":"b","cpu_ids":[0],"ram_gib":2,"ssd_gib":20}}]}}' ;;
  'control-api http://localhost/dynamic/allocations') cat {} ;;
  *) {forced} --principal reader --grant inventory ;;
esac
"#,
                quoted(&server.path("inventory.json")),
            ),
        );
        let first_command = format!("{forced} --principal first --grant mutation");
        let second_command = format!("{forced} --principal second --grant mutation");
        let endpoint = endpoint(
            &server,
            Path::new("/usr/sbin/sshd"),
            "broker",
            &[
                (&reader_key, &quoted(&reader)),
                (&first_key, &first_command),
                (&second_key, &second_command),
            ],
        );
        ssh_fixture(&server);
        let user = success(Command::new("id").arg("-un").output().unwrap());
        for (client, keyname) in [
            (&first, Some("first")),
            (&second, Some("second")),
            (&observer, None),
        ] {
            symlink(server.path("bin/ssh"), client.path("bin/ssh")).unwrap();
            let credentials = client.path("config/af/fleet/credentials");
            fs::create_dir_all(&credentials).unwrap();
            symlink(server.path("reader"), credentials.join("reader")).unwrap();
            if let Some(keyname) = keyname {
                symlink(server.path(keyname), credentials.join("operator")).unwrap();
            }
            client.write(
                "context.json",
                &json!({
                    "schema": "af/fleet-context@1", "scope": scope, "cluster": "absent",
                    "management": {"host": endpoint.address.0, "port": endpoint.address.1,
                                   "user": user.trim(), "host_key": host_key}
                }),
            );
            success(
                client
                    .af(&[
                        "infra",
                        "connect",
                        "--context",
                        "lab",
                        "--from",
                        "context.json",
                        "--credential-ref",
                        "reader",
                    ])
                    .output()
                    .unwrap(),
            );
        }
        Self {
            server,
            first,
            second,
            observer,
            host_key,
            _endpoint: endpoint,
        }
    }
}

fn lifecycle_command(client: &Machine, verb: &str, credential: &str, args: &[&str]) -> Command {
    let mut command = client.af(&[
        "infra",
        verb,
        "--context",
        "lab",
        "--credential-ref",
        credential,
        "--json",
    ]);
    command.args(args);
    command
}

fn lifecycle_policy(limits: Value) -> Value {
    json!({
        "schema": "af/infra-config@1",
        "providers": [{
            "name": "pve-fixture", "kind": "proxmox", "connectionRef": "management",
            "credentialRef": "broker-operator", "scope": {"providerPool": "dynamic", "exclusive": true}
        }],
        "pools": [{"name": "general", "provider": "pve-fixture",
                   "limits": limits}]
    })
}

fn lifecycle_recovery(release_oversized: bool) {
    let disk_limit = if release_oversized { 20 } else { 8 };
    let manifest =
        lifecycle_policy(json!({"instances": 1, "vcpu": 1, "ramGiB": 2, "diskGiB": disk_limit}));
    let LifecycleFixture {
        server,
        first,
        second,
        observer,
        host_key,
        _endpoint,
    } = LifecycleFixture::new("fleet-fixture", &manifest);
    let journal = server.path("journal");
    let command = lifecycle_command;
    let validator = schemas::validator("infra-lifecycle-v3.json");
    let status_view = |view: Value| {
        schemas::valid(&validator, &view);
        let mut status = view.clone();
        let fields = status.as_object_mut().unwrap();
        for key in ["context", "target", "cluster_workers"] {
            fields.remove(key);
        }
        assert!(serde_json::from_value::<af_contracts::fleet::lifecycle::Status>(status).is_ok());
        view
    };
    let reply = |output: Output| status_view(as_json(output));
    let linked = schemas::validator("infra-observation-v2.json");
    let lifecycle_views = |phase: &str, allocation_id: &str, retry: Option<&str>| {
        let before = fs::read(journal.join("journal.json")).unwrap();
        for verb in ["status", "allocations"] {
            let read = || observer.af(&["infra", verb, "--context", "lab"]);
            let briefing = as_json(read().arg("--json").output().unwrap());
            schemas::valid(&linked, &briefing);
            let lifecycle = status_view(briefing["lifecycle"].clone());
            assert_eq!(lifecycle["allocations"][0]["phase"], phase);
            assert_eq!(
                lifecycle["allocations"][0]["lifecycle_owner"],
                "pve-fixture"
            );
            assert_eq!(lifecycle["allocations"][0]["allocation_id"], allocation_id);
            assert_eq!(lifecycle["cluster_workers"], 0);
            assert_eq!(lifecycle["authority"]["mutation"], false);
            assert_eq!(lifecycle["preparation"], "unsupported");
            if let Some(plan) = retry {
                assert_eq!(lifecycle["consent"]["id"], plan);
                assert!(
                    lifecycle["next_action"]["success_condition"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("af infra apply {plan}"))
                );
            }
            if verb == "status" {
                assert_eq!(
                    briefing["inventory"]["inventory"]["observation"]["freshness"],
                    "fresh"
                );
                assert_eq!(
                    briefing["inventory"]["inventory"]["data"]["hosts"][0]["node"],
                    "b"
                );
            } else {
                assert_eq!(
                    briefing["inventory"]["allocations"]["observation"]["freshness"],
                    "fresh"
                );
                assert_eq!(briefing["inventory"]["allocations"]["data"][0]["vmid"], 700);
            }
            let text = success(read().output().unwrap());
            for field in [
                "pve-fixture",
                allocation_id,
                phase,
                "Reserved",
                "preparation unsupported",
            ] {
                assert!(text.contains(field), "{text}");
            }
            if let Some(plan) = retry {
                assert!(text.contains(&format!("af infra apply {plan}")), "{text}");
            }
        }
        assert_eq!(fs::read(journal.join("journal.json")).unwrap(), before);
    };
    let fallback = observer.json(&[
        "infra",
        "allocations",
        "--context",
        "lab",
        "--credential-ref",
        "missing",
        "--json",
    ]);
    schemas::valid(&linked, &fallback);
    assert!(fallback["lifecycle"].is_null());
    assert!(fallback["lifecycle_unavailable"].is_string());
    assert_eq!(fallback["inventory"]["allocations"]["data"][0]["vmid"], 700);

    let configured = reply(command(&first, "inspect", "reader", &[]).output().unwrap());
    assert_eq!(configured["target"]["host_key"], host_key);
    assert_eq!(configured["cluster_workers"], 0);
    assert_eq!(
        configured["authority"],
        json!({
            "inventory": true, "mutation": false, "preparation": false, "cluster_enrollment": false
        })
    );
    assert_eq!(configured["allocation_readiness"], "unconfigured");
    assert_eq!(configured["next_action"]["action"], "ask_owner");

    let mut restricted = manifest.clone();
    restricted["providers"][0]["scope"]["nodes"] = json!(["a"]);
    server.write("infra.json", &restricted);
    require_failure(
        command(&first, "setup", "operator", &["--plan"])
            .output()
            .unwrap(),
        "cannot atomically enforce",
    );
    assert!(!server.path("wire.log").exists());
    let mut overlapping = manifest.clone();
    overlapping["providers"][0]["scope"]["exclusive"] = json!(false);
    server.write("infra.json", &overlapping);
    require_failure(
        command(&first, "setup", "operator", &["--plan"])
            .output()
            .unwrap(),
        "exclusive AF lifecycle ownership",
    );
    assert!(!server.path("wire.log").exists());
    server.write("infra.json", &manifest);
    first.write("proposal.json", &manifest);
    let setup = reply(
        command(
            &first,
            "setup",
            "reader",
            &["--file", "proposal.json", "--plan"],
        )
        .output()
        .unwrap(),
    );
    let setup_id = setup["consent"]["id"].as_str().unwrap();
    let yaml = format!(
        r#"schema: af/infra-config@1
providers:
  - name: pve-fixture
    kind: proxmox
    connectionRef: management
    credentialRef: broker-operator
    scope:
      providerPool: dynamic
      exclusive: true
pools:
  - name: general
    provider: pve-fixture
    limits: {{instances: 1, vcpu: 1, ramGiB: 2, diskGiB: {disk_limit}}}
"#
    );
    fs::write(first.path("lab.infra.yaml"), &yaml).unwrap();
    let yaml_preview = success(
        first
            .af(&[
                "infra",
                "setup",
                "--context",
                "lab",
                "--credential-ref",
                "reader",
                "--file",
                "lab.infra.yaml",
                "--plan",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(serde_json::from_str::<Value>(&yaml_preview).unwrap(), setup);
    fs::write(
        first.path("invalid.yaml"),
        format!("{yaml}unexpected: field\n"),
    )
    .unwrap();
    require_failure(
        command(
            &first,
            "setup",
            "reader",
            &["--plan", "--file", "invalid.yaml"],
        )
        .output()
        .unwrap(),
        "unknown field",
    );
    assert_eq!(
        setup["consent"]["effect"]["manifest"]["providers"][0]["name"],
        "pve-fixture"
    );
    require_failure(
        command(&first, "setup", "reader", &["--apply", setup_id])
            .output()
            .unwrap(),
        "mutation grant required",
    );
    let mut changed = manifest.clone();
    changed["pools"][0]["limits"]["diskGiB"] = json!(10);
    server.write("infra.json", &changed);
    require_failure(
        command(&second, "setup", "operator", &["--apply", setup_id])
            .output()
            .unwrap(),
        "exact binding revision",
    );
    server.write("infra.json", &manifest);
    let applied = reply(
        command(&second, "setup", "operator", &["--apply", setup_id])
            .output()
            .unwrap(),
    );
    assert_eq!(applied["setup_approved_by"], "second");
    assert_eq!(applied["allocation_readiness"], "ready");

    let args = [
        "--pool", "general", "--count", "1", "--vcpu", "1", "--ram", "2GiB", "--disk", "8GiB",
    ];
    let first_plan = reply(command(&first, "plan", "operator", &args).output().unwrap());
    let second_plan = reply(
        second
            .af(&[
                "infra",
                "plan",
                "--context",
                "lab",
                "--credential-ref",
                "operator",
            ])
            .args(args)
            .output()
            .unwrap(),
    );
    let id = first_plan["consent"]["id"].as_str().unwrap();
    let competing = second_plan["consent"]["id"].as_str().unwrap();
    assert_ne!(id, competing);
    assert_eq!(first_plan["consent"]["effect"]["advisory_node"], "a");
    assert_eq!(
        first_plan["consent"]["effect"]["capacity_revision"],
        second_plan["consent"]["effect"]["capacity_revision"]
    );
    let inspection = reply(
        command(&second, "inspect", "reader", &[id])
            .output()
            .unwrap(),
    );
    assert_eq!(inspection["consent"], first_plan["consent"]);
    // Fill the general plan budget with exact, unused setup plans, without 1,019 SSH round trips.
    let journal_path = journal.join("journal.json");
    let mut full: Value = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    for index in 0..1019 {
        let mut plan = setup["consent"].clone();
        plan["planned_by"] = json!(format!("fixture-reader-{index}"));
        let identity = serde_json::to_vec(&(
            af_contracts::fleet::lifecycle::REQUEST,
            &plan["binding_revision"],
            &plan["scope"],
            &plan["planned_by"],
            &plan["effect"],
        ))
        .unwrap();
        let filler_id = af_telemetry::trace::sha256_digest(&identity);
        plan["id"] = json!(filler_id);
        full["plans"][filler_id] = plan;
    }
    fs::write(&journal_path, serde_json::to_vec(&full).unwrap()).unwrap();
    let duplicate = reply(command(&first, "plan", "operator", &args).output().unwrap());
    assert_eq!(duplicate["consent"], first_plan["consent"]);
    let mut new_request = args;
    new_request[9] = "7GiB";
    require_failure(
        command(&first, "plan", "operator", &new_request)
            .output()
            .unwrap(),
        "Management journal plan limit reached",
    );
    let hold = server.path("hold-create");
    fs::write(&hold, "").unwrap();
    let mut client = command(&first, "apply", "operator", &[id]).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.path("create-committed").exists() {
        assert!(
            client.try_wait().unwrap().is_none(),
            "client exited before broker create"
        );
        assert!(Instant::now() < deadline, "broker never received create");
        std::thread::sleep(Duration::from_millis(5));
    }
    require_failure(
        command(&second, "apply", "operator", &[competing])
            .output()
            .unwrap(),
        "journal is busy",
    );
    client.kill().unwrap();
    assert!(!client.wait().unwrap().success());
    fs::remove_file(hold).unwrap();

    let inspect = || {
        command(&second, "inspect", "operator", &[])
            .output()
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let pending = loop {
        let output = inspect();
        if output.status.success() {
            break reply(output);
        }
        require_failure(output, "journal is busy");
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(pending["allocations"][0]["phase"], "create_pending");
    assert_eq!(pending["reserved"]["instances"], 1);
    assert_eq!(pending["consent"]["id"], id);
    lifecycle_views("create_pending", id, Some(id));
    assert!(
        pending["next_action"]["success_condition"]
            .as_str()
            .unwrap()
            .contains(id)
    );
    require_failure(
        command(&second, "apply", "operator", &[competing])
            .output()
            .unwrap(),
        "Capacity revision changed",
    );

    let pending_journal = fs::read(&journal_path).unwrap();
    let wire = || fs::read_to_string(server.path("wire.log")).unwrap();
    let before_replay = wire();
    fs::write(server.path("uncertain"), "").unwrap();
    let uncertain_output = command(&second, "apply", "operator", &[id])
        .output()
        .unwrap();
    assert_eq!(
        uncertain_output.status.code(),
        Some(1),
        "{uncertain_output:?}"
    );
    let uncertain = status_view(serde_json::from_slice(&uncertain_output.stdout).unwrap());
    assert_eq!(
        uncertain["diagnostic"],
        "Broker reports needs-review. The reservation remains held"
    );
    assert_eq!(uncertain["principal"], "second");
    assert_eq!(uncertain["consent"], first_plan["consent"]);
    assert_eq!(uncertain["allocations"][0]["phase"], "create_pending");
    assert!(uncertain["allocations"][0]["vm"].is_null());
    assert_eq!(
        uncertain["reserved"],
        first_plan["consent"]["effect"]["footprint"]
    );
    assert_eq!(uncertain["allocation_readiness"], "partial");
    assert_eq!(uncertain["next_action"], pending["next_action"]);
    assert_eq!(uncertain["cluster_workers"], 0);
    assert_eq!(uncertain["authority"]["cluster_enrollment"], false);
    assert_eq!(fs::read(&journal_path).unwrap(), pending_journal);
    let uncertain_reply: Value =
        serde_json::from_slice(&fs::read(server.path("uncertain-reply.json")).unwrap()).unwrap();
    assert_eq!(
        uncertain_reply,
        json!({
            "status": 200,
            "body": {
                "vmid": 600, "name": "task-600", "node": "d", "power": "running",
                "state": "needs-review", "task": first_plan["consent"]["effect"]["broker_key"],
            }
        })
    );
    let after_replay = wire();
    let replay = after_replay.strip_prefix(&before_replay).unwrap();
    assert_eq!(replay.lines().count(), 1);
    assert!(replay.starts_with("/dynamic/allocations --header Idempotency-Key:"));
    let still_pending = reply(
        command(&second, "inspect", "reader", &[id])
            .output()
            .unwrap(),
    );
    for field in [
        "target",
        "consent",
        "reserved",
        "allocation_readiness",
        "cluster_workers",
    ] {
        assert_eq!(still_pending[field], uncertain[field], "{field}");
    }
    let mut read_child = still_pending["allocations"][0].clone();
    assert_eq!(read_child["next_action"]["action"], "ask_owner");
    read_child["next_action"] = uncertain["allocations"][0]["next_action"].clone();
    assert_eq!(read_child, uncertain["allocations"][0]);
    assert_eq!(still_pending["next_action"]["action"], "ask_owner");
    assert_eq!(still_pending["authority"]["mutation"], false);
    assert_eq!(still_pending["authority"]["preparation"], false);
    assert_eq!(still_pending["authority"]["cluster_enrollment"], false);
    assert_eq!(wire(), after_replay);
    assert_eq!(fs::read(&journal_path).unwrap(), pending_journal);

    fs::remove_file(server.path("uncertain")).unwrap();
    let failed_apply = || {
        let output = command(&second, "apply", "operator", &[id])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        status_view(serde_json::from_slice(&output.stdout).unwrap())
    };
    if release_oversized {
        let incomplete = server.path("incomplete-create-identity");
        fs::write(&incomplete, "").unwrap();
        server.write("create-response-fields.json", &json!({"ram_gib": 3}));
        let before_incomplete = wire();
        let pending = failed_apply();
        assert_eq!(pending["diagnostic"], "Broker VM identity is incomplete");
        assert_eq!(pending["allocations"][0]["phase"], "create_pending");
        assert!(pending["allocations"][0]["vm"].is_null());
        assert_eq!(
            pending["allocations"][0]["footprint_mismatch"]["ram_gib"],
            3
        );
        assert_eq!(
            pending["reserved"],
            json!({"instances":1,"vcpu":1,"ramGiB":3,"diskGiB":8})
        );
        assert_eq!(
            wire()
                .strip_prefix(&before_incomplete)
                .unwrap()
                .lines()
                .count(),
            1
        );
        require_failure(
            command(&second, "release", "operator", &[id, "--plan"])
                .output()
                .unwrap(),
            "Reconcile create before planning release",
        );
        fs::remove_file(incomplete).unwrap();

        for (fields, vcpu) in [
            (json!({"vmid": "123", "ram_gib": 4}), 1),
            (json!({"vmid": -1, "vcpus": 2}), 2),
            (json!({"ram_gib": 0}), 2),
            (json!({"ssd_gib": -1}), 2),
        ] {
            server.write("create-response-fields.json", &fields);
            let before = wire();
            let pending = failed_apply();
            assert_eq!(pending["diagnostic"], "Invalid broker response");
            assert_eq!(pending["allocations"][0]["phase"], "create_pending");
            assert!(pending["allocations"][0]["vm"].is_null());
            assert_eq!(
                pending["reserved"],
                json!({"instances":1,"vcpu":vcpu,"ramGiB":4,"diskGiB":8})
            );
            let after = wire();
            let requests = after.strip_prefix(&before).unwrap();
            assert_eq!(requests.lines().count(), 1);
            assert!(requests.starts_with("/dynamic/allocations --header Idempotency-Key:"));
        }
        fs::remove_file(server.path("create-response-fields.json")).unwrap();
        let before = wire();
        let replay = failed_apply();
        assert!(
            wire()
                .strip_prefix(&before)
                .unwrap()
                .contains("/dynamic/allocations/600 ")
        );
        assert_eq!(replay["allocations"][0]["phase"], "create_pending");
        assert_eq!(replay["allocations"][0]["vm"]["vmid"], 600);
        assert_eq!(
            replay["allocations"][0]["footprint_mismatch"],
            json!({"vcpus":2,"ram_gib":4,"ssd_gib":null})
        );
        assert_eq!(
            replay["reserved"],
            json!({"instances":1,"vcpu":2,"ramGiB":4,"diskGiB":8})
        );

        server.write("create-response-fields.json", &json!({"vcpus": 3}));
        let hold = server.path("hold-observation");
        let marker = server.path("observing-controller.json");
        fs::write(&hold, "").unwrap();
        let mut interrupted = crate::task_interrupt::ChildGuard(Some(
            command(&second, "apply", "operator", &[id])
                .spawn()
                .unwrap(),
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(
                interrupted
                    .0
                    .as_mut()
                    .unwrap()
                    .try_wait()
                    .unwrap()
                    .is_none()
            );
            assert!(Instant::now() < deadline, "broker GET did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        let controller: i32 = serde_json::from_slice(&fs::read(marker).unwrap()).unwrap();
        assert!(controller > 1);
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(controller),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        fs::remove_file(hold).unwrap();
        assert!(!interrupted.0.take().unwrap().wait().unwrap().success());
        fs::remove_file(server.path("create-response-fields.json")).unwrap();
        let replay = failed_apply();
        assert_eq!(replay["allocations"][0]["phase"], "create_pending");
        assert_eq!(replay["allocations"][0]["vm"]["vmid"], 600);
        assert_eq!(replay["allocations"][0]["footprint_mismatch"]["vcpus"], 3);
        assert_eq!(
            replay["reserved"],
            json!({"instances":1,"vcpu":3,"ramGiB":4,"diskGiB":8})
        );
    }
    let raw_create = server.path("create-response.raw.json");
    let raw_body = if release_oversized {
        r#"{"vmid":-1,"ram_gib":16,"ram_gib":0,"vcpus":3,"vcpus":1,"ssd_gib":1e9999,"ssd_gib":12}"#
    } else {
        r#"{"vmid":"123","ram_gib":16,"ram_gib":2}"#
    };
    fs::write(&raw_create, raw_body).unwrap();
    let before_malformed = wire();
    let malformed = failed_apply();
    assert_eq!(malformed["diagnostic"], "Invalid broker response");
    assert_eq!(malformed["allocations"][0]["phase"], "create_pending");
    assert_eq!(
        malformed["allocations"][0]["footprint_mismatch"]["ram_gib"],
        16
    );
    assert_eq!(malformed["reserved"]["ramGiB"], 16);
    if release_oversized {
        assert_eq!(
            malformed["allocations"][0]["footprint_mismatch"],
            json!({"vcpus":3,"ram_gib":16,"ssd_gib":12})
        );
        assert_eq!(
            malformed["reserved"],
            json!({"instances":1,"vcpu":3,"ramGiB":16,"diskGiB":12})
        );
    }
    let before_duplicate_replay = wire();
    let post = before_duplicate_replay
        .strip_prefix(&before_malformed)
        .unwrap();
    assert_eq!(post.lines().count(), 1);
    assert!(post.starts_with("/dynamic/allocations --header Idempotency-Key:"));

    // The fixture's default POST and GET replies both omit RAM.
    fs::remove_file(raw_create).unwrap();
    let duplicate_replay = failed_apply();
    assert_eq!(
        duplicate_replay["allocations"][0]["phase"],
        "create_pending"
    );
    assert_eq!(duplicate_replay["allocations"][0]["vm"]["vmid"], 600);
    assert_eq!(
        duplicate_replay["allocations"][0]["footprint_mismatch"]["ram_gib"],
        16
    );
    assert_eq!(duplicate_replay["reserved"]["ramGiB"], 16);
    let after_duplicate_replay = wire();
    let requests = after_duplicate_replay
        .strip_prefix(&before_duplicate_replay)
        .unwrap();
    assert_eq!(requests, format!("{post}/dynamic/allocations/600 \n"));

    server.write("create-response-fields.json", &json!({"vcpus": 3}));
    server.write(
        "observed-dimensions.json",
        &json!({"vcpus": 1, "ram_gib": 4, "ssd_gib": 12}),
    );
    let mismatch = failed_apply();
    assert_eq!(mismatch["allocations"][0]["phase"], "create_pending");
    assert!(
        mismatch["diagnostic"]
            .as_str()
            .unwrap()
            .contains("Broker footprint differs")
    );
    assert_eq!(
        mismatch["reserved"],
        json!({"instances":1,"vcpu":3,"ramGiB":16,"diskGiB":12})
    );
    fs::remove_file(server.path("create-response-fields.json")).unwrap();
    fs::remove_file(server.path("observed-dimensions.json")).unwrap();
    assert_eq!(failed_apply()["reserved"], mismatch["reserved"]);
    let recovered = if release_oversized {
        // The broker never reports the approved footprint in this case.
        server.write(
            "observed-dimensions.json",
            &json!({"vcpus": 3, "ram_gib": 4, "ssd_gib": 12}),
        );
        lifecycle_views("create_pending", id, Some(id));
        mismatch
    } else {
        server.write(
            "observed-dimensions.json",
            &json!({"vcpus": 1, "ram_gib": 2, "ssd_gib": 8}),
        );
        let recovered = reply(
            command(&second, "apply", "operator", &[id])
                .output()
                .unwrap(),
        );
        fs::remove_file(server.path("observed-dimensions.json")).unwrap();
        lifecycle_views("allocated", id, None);
        recovered
    };
    assert_eq!(recovered["allocations"][0]["vm"]["vmid"], 600);
    assert_eq!(recovered["allocations"][0]["vm"]["node"], "d");
    assert_eq!(recovered["allocations"][0]["approved_by"], "first");

    let release = reply(
        command(&second, "release", "operator", &[id, "--plan"])
            .output()
            .unwrap(),
    );
    let release_id = release["consent"]["id"].as_str().unwrap();
    assert_eq!(
        release["consent"]["effect"]["vm"],
        recovered["allocations"][0]["vm"]
    );
    assert_eq!(release["allocations"], recovered["allocations"]);
    assert_eq!(
        release["next_action"]["success_condition"],
        format!("Approve with af infra apply {release_id}")
    );
    let text_preview = success(
        first
            .af(&[
                "infra",
                "release",
                "--context",
                "lab",
                "--credential-ref",
                "operator",
                id,
                "--plan",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&text_preview).unwrap()["consent"],
        release["consent"]
    );
    require_failure(
        command(&second, "apply", "reader", &[release_id])
            .output()
            .unwrap(),
        "mutation grant required",
    );
    let retry_release = || {
        command(&second, "apply", "operator", &[release_id])
            .output()
            .unwrap()
    };
    fs::write(server.path("foreign-identity"), "").unwrap();
    assert!(!retry_release().status.success());
    lifecycle_views("release_pending", id, Some(release_id));
    assert!(!wire().contains("/release"));
    fs::remove_file(server.path("foreign-identity")).unwrap();
    assert!(!retry_release().status.success());
    require_failure(
        command(&second, "plan", "operator", &args)
            .output()
            .unwrap(),
        "disk quota is unavailable until retained disk is observed",
    );
    let unknown = retry_release();
    assert!(!unknown.status.success());
    let unknown: Value = serde_json::from_slice(&unknown.stdout).unwrap();
    assert_eq!(
        unknown["allocations"][0]["release"]["shutdown_verified"],
        true
    );
    assert!(unknown["allocations"][0]["release"]["retained_disk_gib"].is_null());
    assert_eq!(
        unknown["reserved"],
        json!({"instances":0,"vcpu":0,"ramGiB":0,"diskGiB":if release_oversized {12} else {8}})
    );
    lifecycle_views("released", id, Some(release_id));
    require_failure(
        command(&second, "plan", "operator", &args)
            .output()
            .unwrap(),
        "disk quota is unavailable until retained disk is observed",
    );
    let measured = if release_oversized {
        20.25
    } else {
        8_594_128_896.0 / f64::from(1_u32 << 30)
    };
    server.write(
        "backing-disk.json",
        &json!({"vmid": 600, "name": "task-600", "retained_disk_gib": measured}),
    );
    fs::write(server.path("disk-observable"), "").unwrap();
    let done = reply(retry_release());
    assert_eq!(done["allocations"][0]["phase"], "released");
    assert_eq!(
        done["allocations"][0]["release"]["retained_disk_gib"].as_f64(),
        Some(measured)
    );
    assert_eq!(
        done["reserved"]["diskGiB"],
        if release_oversized { 21 } else { 9 }
    );
    assert_eq!(done["allocation_readiness"], "partial");
    assert_eq!(done["cluster_workers"], 0);
    assert_eq!(done["preparation"], "unsupported");
    assert_eq!(done["authority"]["cluster_enrollment"], false);
    let released_text = reply(
        second
            .af(&[
                "infra",
                "apply",
                "--context",
                "lab",
                "--credential-ref",
                "operator",
                release_id,
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(released_text, done);
    reply(
        command(&first, "apply", "operator", &[id])
            .output()
            .unwrap(),
    );
    let saved_release = fs::read(&journal_path).unwrap();
    let calls_before_refusal = wire();
    let mut positive_disk = args;
    positive_disk[9] = "1GiB";
    require_failure(
        command(&second, "plan", "operator", &positive_disk)
            .output()
            .unwrap(),
        "retained disks",
    );
    assert_eq!(fs::read(&journal_path).unwrap(), saved_release);
    let wire = wire();
    assert_eq!(wire, calls_before_refusal);
    assert_eq!(
        wire.matches("/dynamic/allocations --header Idempotency-Key:")
            .count(),
        if release_oversized { 14 } else { 7 }
    );
    assert_eq!(wire.matches("/dynamic/allocations/600/release").count(), 1);
    let effects = fs::read_to_string(server.path("create-effects.log")).unwrap();
    let mut effects = effects.lines();
    let effect: Value = serde_json::from_str(effects.next().unwrap()).unwrap();
    assert!(effects.next().is_none());
    for field in ["vmid", "name", "node"] {
        assert_eq!(effect[field], recovered["allocations"][0]["vm"][field]);
    }
    assert_eq!(
        effect["task"],
        first_plan["consent"]["effect"]["broker_key"]
    );
    let journal: Value = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    schemas::valid(&schemas::validator("infra-journal-v3.json"), &journal);
    let mut invalid = journal;
    invalid["schema"] = json!("af/infra-journal@2");
    assert!(!schemas::validator("infra-journal-v3.json").is_valid(&invalid));
    fs::write(journal_path, serde_json::to_vec(&invalid).unwrap()).unwrap();
    require_failure(inspect(), "Invalid management journal version or scope");
    invalid["schema"] = json!(af_contracts::fleet::lifecycle::JOURNAL);
    invalid["allocations"][id]["obsolete"] = json!(true);
    assert!(!schemas::validator("infra-journal-v3.json").is_valid(&invalid));
    assert!(serde_json::from_value::<af_contracts::fleet::lifecycle::Journal>(invalid).is_err());

    if !release_oversized {
        // The manual Durability E2E launcher retains these CLI receipts and the provider effect.
        println!(
            "infra-recovery-evidence {}",
            json!({
                "case": "infra-lost-create-acknowledgement",
                "pending": pending,
                "uncertain": uncertain,
                "recovered": recovered,
                "released": done,
                "uncertain_replay": replay.trim_end(),
                "uncertain_provider_reply": uncertain_reply,
                "provider_create_effects": [effect],
                "provider_release_effects": broker_log(&server, "release-effects.log"),
                "shutdown_witnesses": broker_log(&server, "shutdown-witnesses.log"),
                "disk_witnesses": broker_log(&server, "disk-witnesses.log"),
                "before_release": recovered,
            })
        );
    }
}

fn broker_log(server: &Machine, name: &str) -> Vec<Value> {
    fs::read_to_string(server.path(name))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn lifecycle_recovers_batch_and_releases_only_the_owned_child() {
    let manifest = lifecycle_policy(json!({"instances": 3, "vcpu": 3, "ramGiB": 6, "diskGiB": 24}));
    let fixture = LifecycleFixture::new("fleet-fixture", &manifest);
    let LifecycleFixture {
        server,
        first,
        second,
        ..
    } = &fixture;
    fs::write(server.path("batch"), "").unwrap();
    let run = |client, verb, args: &[&str]| lifecycle_command(client, verb, "operator", args);
    let setup = as_json(run(first, "setup", &["--plan"]).output().unwrap());
    success(
        run(
            second,
            "setup",
            &["--apply", setup["consent"]["id"].as_str().unwrap()],
        )
        .output()
        .unwrap(),
    );
    let plan = |client, count, vcpu| {
        run(
            client,
            "plan",
            &[
                "--pool", "general", "--count", count, "--vcpu", vcpu, "--ram", "2GiB", "--disk",
                "8GiB",
            ],
        )
        .output()
        .unwrap()
    };
    let wire = || fs::read(server.path("wire.log")).unwrap();
    let setup_calls = wire();
    require_failure(plan(first, "0", "1"), "positive CPU");
    require_failure(plan(first, "33", "1"), "1 to 32 VMs");
    require_failure(plan(first, "4", "1"), "Pool quota exhausted");
    require_failure(plan(first, "2", "4294967295"), "footprint overflow");
    assert_eq!(wire(), setup_calls);

    let planned = as_json(plan(first, "3", "1"));
    let competing = as_json(plan(second, "2", "1"));
    let journal_path = server.path("journal/journal.json");
    let initial_journal = fs::read(&journal_path).unwrap();
    let before_duplicate = wire();
    assert_eq!(
        as_json(plan(first, "3", "1"))["consent"],
        planned["consent"]
    );
    assert_eq!(wire(), before_duplicate);
    assert_eq!(fs::read(&journal_path).unwrap(), initial_journal);
    schemas::valid(&schemas::validator("infra-lifecycle-v3.json"), &planned);
    let consent = &planned["consent"];
    let id = consent["id"].as_str().unwrap();
    let competing_id = competing["consent"]["id"].as_str().unwrap();
    assert_ne!(id, competing_id);
    assert_eq!(
        consent["effect"]["per_instance"],
        json!({"instances":1,"vcpu":1,"ramGiB":2,"diskGiB":8})
    );
    assert_eq!(
        consent["effect"]["total"],
        json!({"instances":3,"vcpu":3,"ramGiB":6,"diskGiB":24})
    );
    let children = consent["effect"]["children"].as_array().unwrap();
    assert_eq!(children.len(), 3);
    let child_id = |index: usize| children[index]["allocation_id"].as_str().unwrap();
    let child = |status: &Value, index| {
        status["allocations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["allocation_id"] == child_id(index))
            .unwrap()
            .clone()
    };

    let hold = server.path("hold-create");
    fs::write(&hold, "").unwrap();
    let mut client = run(first, "apply", &[id]).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.path("midway-create-committed").exists() {
        assert!(
            client.try_wait().unwrap().is_none(),
            "batch exited before its second create"
        );
        assert!(
            Instant::now() < deadline,
            "broker never received the second create"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let inspect = || as_json(run(second, "inspect", &[id]).output().unwrap());
    let pending = inspect();
    assert_eq!(pending["consent"], *consent);
    assert_eq!(pending["reserved"], consent["effect"]["total"]);
    assert_eq!(child(&pending, 0)["phase"], "allocated");
    for index in 1..3 {
        assert_eq!(child(&pending, index)["phase"], "create_pending");
        assert!(child(&pending, index)["vm"].is_null());
    }
    let reserved_journal: Value =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    schemas::valid(
        &schemas::validator("infra-journal-v3.json"),
        &reserved_journal,
    );
    assert_eq!(reserved_journal["capacity_revision"], 1);
    assert_eq!(
        reserved_journal["allocations"].as_object().unwrap().len(),
        3
    );
    let before_race = wire();
    for racing_id in [id, competing_id] {
        require_failure(
            run(second, "apply", &[racing_id]).output().unwrap(),
            "journal is busy",
        );
    }
    assert_eq!(wire(), before_race);
    client.kill().unwrap();
    assert!(!client.wait().unwrap().success());
    fs::remove_file(hold).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let partial: Value = loop {
        let out = run(second, "apply", &[id]).output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        let view: Value = serde_json::from_slice(&out.stdout).unwrap();
        if view["schema"] == af_contracts::fleet::lifecycle::STATUS {
            break view;
        }
        require_failure(out, "journal is busy");
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(partial["consent"], *consent);
    assert_eq!(child(&partial, 0)["phase"], "allocated");
    let uncertain = child(&partial, 1);
    assert_eq!(uncertain["phase"], "needs_review");
    assert!(uncertain["vm"].is_null());
    assert_eq!(uncertain["accounted"], consent["effect"]["per_instance"]);
    assert!(
        uncertain["next_action"]["success_condition"]
            .as_str()
            .unwrap()
            .contains(id)
    );
    let refused = child(&partial, 2);
    assert_eq!(refused["phase"], "refused");
    assert!(refused["vm"].is_null());
    assert_eq!(
        refused["accounted"],
        json!({"instances":0,"vcpu":0,"ramGiB":0,"diskGiB":0})
    );
    assert_eq!(
        partial["reserved"],
        json!({"instances":2,"vcpu":2,"ramGiB":4,"diskGiB":16})
    );
    let before_loser = wire();
    require_failure(
        run(second, "apply", &[competing_id]).output().unwrap(),
        "Capacity revision changed",
    );
    require_failure(plan(second, "2", "1"), "Pool quota exhausted");
    require_failure(
        run(second, "release", &[child_id(1), "--plan"])
            .output()
            .unwrap(),
        "Reconcile create before planning release",
    );
    assert_eq!(wire(), before_loser);

    let release = as_json(
        run(second, "release", &[child_id(0), "--plan"])
            .output()
            .unwrap(),
    );
    let release_id = release["consent"]["id"].as_str().unwrap();
    assert_eq!(release["consent"]["effect"]["allocation_id"], child_id(0));
    let lost = run(second, "apply", &[release_id]).output().unwrap();
    assert!(!lost.status.success());
    let lost: Value = serde_json::from_slice(&lost.stdout).unwrap();
    assert_eq!(child(&lost, 0)["phase"], "release_pending");
    assert_eq!(child(&lost, 0)["release"]["shutdown_verified"], false);
    assert_eq!(lost["reserved"], partial["reserved"]);
    let released = as_json(run(second, "apply", &[release_id]).output().unwrap());
    let owned = child(&released, 0);
    assert_eq!(owned["phase"], "released");
    assert_eq!(owned["release"]["shutdown_verified"], true);
    assert_eq!(owned["release"]["retained_disk_gib"], 8.00390625);
    assert_eq!(
        owned["accounted"],
        json!({"instances":0,"vcpu":0,"ramGiB":0,"diskGiB":9})
    );
    assert_eq!(child(&released, 1), uncertain);
    assert_eq!(child(&released, 2), refused);
    assert_eq!(
        released["reserved"],
        json!({"instances":1,"vcpu":1,"ramGiB":2,"diskGiB":17})
    );
    assert_eq!(released["cluster_workers"], 0);
    assert_eq!(released["authority"]["cluster_enrollment"], false);
    assert_eq!(inspect()["allocations"], released["allocations"]);
    let create_effects = broker_log(server, "create-effects.log");
    assert_eq!(create_effects.len(), 2);
    let release_effects = broker_log(server, "release-effects.log");
    assert_eq!(release_effects.len(), 1);
    let shutdown_witnesses = broker_log(server, "shutdown-witnesses.log");
    println!(
        "infra-recovery-evidence {}",
        json!({
            "case": "infra-batch-lost-create-acknowledgement",
            "pending": pending,
            "before_release": partial,
            "released": released,
            "provider_create_effects": create_effects,
            "provider_release_effects": release_effects,
            "shutdown_witnesses": shutdown_witnesses,
            "reservation_journal": reserved_journal,
            "competing_consent": competing["consent"],
        })
    );
}

#[test]
fn lifecycle_authenticates_original_vm608_receipts_after_upgrade() {
    const ORIGINAL: &str = include_str!("../fixtures/fleet/vm608-journal-v1.json");
    const ALLOCATION: &str =
        "sha256:bacd7e4638bade01d6542491dce6c83bb1c95e67382542f20dd76daf4579886c";
    const RELEASE: &str = "sha256:6ac460477c0e8a53cc164d0b087a630e511b1f4dab90c5322d70cf7185e8a054";
    const SETUP: &str = "sha256:8e6e18d8b832769339a516ca843ab132c75db008af6ca697d8eccaca02f40f18";
    let original: Value = serde_json::from_str(ORIGINAL).unwrap();
    let scope = original["scope"].as_str().unwrap();
    let fixture = LifecycleFixture::new(scope, &original["setup"]["effect"]["manifest"]);
    let LifecycleFixture {
        server,
        first,
        second,
        ..
    } = &fixture;
    let journal = server.path("journal/journal.json");
    fs::write(&journal, ORIGINAL).unwrap();
    let inspect = |client, id| {
        lifecycle_command(client, "inspect", "operator", &[id])
            .output()
            .unwrap()
    };

    #[derive(serde::Deserialize)]
    struct RawReceipt<'a> {
        #[serde(borrow)]
        effect: &'a serde_json::value::RawValue,
    }

    let validator = schemas::validator("infra-lifecycle-v3.json");
    for client in [first, second] {
        for id in [SETUP, ALLOCATION, RELEASE] {
            let view = as_json(inspect(client, id));
            schemas::valid(&validator, &view);
            assert_eq!(view["receipt_version"], "historical_v1");
            assert_eq!(view["authority"]["mutation"], false);
            assert_eq!(view["setup"], original["setup"]);
            assert_eq!(view["consent"], original["plans"][id]);
            let (_, raw_plan) = ORIGINAL
                .lines()
                .find_map(|line| line.trim().split_once(&format!("\"{id}\":")))
                .unwrap();
            let receipt: RawReceipt<'_> =
                serde_json::from_str(raw_plan.trim_end_matches(',')).unwrap();
            let returned = &view["consent"];
            let encoded = format!(
                "[\"af/infra-request@1\",{},{},{},{}]",
                returned["binding_revision"],
                returned["scope"],
                returned["planned_by"],
                receipt.effect.get()
            );
            assert_eq!(af_telemetry::trace::sha256_digest(encoded.as_bytes()), id);
            assert_eq!(
                view["allocations"][0]["release"]["retained_disk_gib"],
                8.00390625
            );
            assert_eq!(
                view["reserved"],
                json!({"instances":0,"vcpu":0,"ramGiB":0,"diskGiB":9})
            );
        }
    }
    let replay_setup = lifecycle_command(second, "setup", "operator", &["--apply", SETUP])
        .output()
        .unwrap();
    assert_eq!(as_json(replay_setup)["consent"], original["plans"][SETUP]);
    let replay = lifecycle_command(second, "apply", "operator", &[RELEASE])
        .output()
        .unwrap();
    assert_eq!(as_json(replay)["consent"], original["plans"][RELEASE]);
    let args = [
        "--pool", "general", "--count", "1", "--vcpu", "1", "--ram", "1GiB", "--disk", "1GiB",
    ];
    require_failure(
        lifecycle_command(second, "plan", "operator", &args)
            .output()
            .unwrap(),
        "retained disks",
    );
    assert_eq!(fs::read_to_string(&journal).unwrap(), ORIGINAL);

    let mut pending = original.clone();
    pending["capacity_revision"] = json!(1);
    pending["allocations"][ALLOCATION]["phase"] = json!("create_pending");
    pending["allocations"][ALLOCATION]["vm"] = Value::Null;
    pending["allocations"][ALLOCATION]["release"] = Value::Null;
    fs::write(&journal, serde_json::to_vec(&pending).unwrap()).unwrap();
    let pending_bytes = fs::read(&journal).unwrap();
    for client in [first, second] {
        let view = as_json(inspect(client, ALLOCATION));
        assert_eq!(view["consent"], original["plans"][ALLOCATION]);
        assert_eq!(view["allocations"][0]["phase"], "create_pending");
        assert!(view["allocations"][0]["vm"].is_null());
        require_failure(
            lifecycle_command(client, "apply", "operator", &[ALLOCATION])
                .output()
                .unwrap(),
            "receipt-only",
        );
    }
    assert_eq!(fs::read(&journal).unwrap(), pending_bytes);
    for (label, pointer, field, replacement) in [
        (
            "setup omission",
            "/setup/effect/manifest/providers/0/scope".to_owned(),
            "nodes",
            None,
        ),
        (
            "setup explicit null for required value",
            "/setup/effect/manifest/providers/0/scope".to_owned(),
            "exclusive",
            Some(Value::Null),
        ),
        (
            "setup index missing explicit null",
            format!("/plans/{SETUP}/effect/manifest/providers/0/scope"),
            "nodes",
            None,
        ),
        (
            "setup substantive change",
            "/setup/effect/manifest/providers/0/scope".to_owned(),
            "exclusive",
            Some(json!(false)),
        ),
        (
            "allocation positional footprint",
            format!("/plans/{ALLOCATION}/effect"),
            "footprint",
            Some(json!([1, 1, 2, 8])),
        ),
        (
            "allocation null footprint",
            format!("/plans/{ALLOCATION}/effect"),
            "footprint",
            Some(Value::Null),
        ),
        (
            "release positional identity",
            format!("/plans/{RELEASE}/effect"),
            "vm",
            Some(json!([608, "task-608", "d"])),
        ),
        (
            "release substantive change",
            format!("/plans/{RELEASE}/effect/vm"),
            "node",
            Some(json!("wrong-host")),
        ),
    ] {
        let mut invalid = original.clone();
        let target = invalid
            .pointer_mut(&pointer)
            .unwrap()
            .as_object_mut()
            .unwrap();
        match replacement {
            Some(value) => {
                target.insert(field.into(), value);
            }
            None => {
                target.remove(field);
            }
        }
        let bytes = serde_json::to_vec(&invalid).unwrap();
        fs::write(&journal, &bytes).unwrap();
        for json_output in [false, true] {
            let mut command = second.af(&["infra", "inspect", "--context", "lab", ALLOCATION]);
            if json_output {
                command.arg("--json");
            }
            let out = command.output().unwrap();
            assert!(!out.status.success(), "{label}: {out:?}");
            if json_output {
                let error: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(error["schema"], "af/error@2");
                assert!(
                    error["error"]
                        .as_str()
                        .unwrap()
                        .contains("historical consent cannot be verified")
                );
                assert!(error.get("consent").is_none());
            }
            let text = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
            let text = String::from_utf8_lossy(&text);
            assert!(
                text.contains("historical consent cannot be verified"),
                "{label}: {text}"
            );
            assert!(!text.contains("\"footprint\""), "{label}: {text}");
        }
        assert_eq!(fs::read(&journal).unwrap(), bytes, "{label}");
        assert!(!server.path("wire.log").exists(), "{label}");
    }
    fs::write(&journal, ORIGINAL).unwrap();
    assert_eq!(
        as_json(inspect(second, RELEASE))["consent"],
        original["plans"][RELEASE]
    );
    assert_eq!(fs::read_to_string(&journal).unwrap(), ORIGINAL);
    assert!(!server.path("wire.log").exists());
}

#[test]
fn host_offer_checks_the_forced_route_and_refuses_before_loading_an_image() {
    let machine = Machine::new();
    let host_key = key(&machine, "host-key");
    for name in ["reader", "operator"] {
        key(&machine, name);
        link(
            &machine,
            name,
            &format!("config/af/fleet/credentials/{name}"),
        );
    }
    let missing = machine.path("missing");
    let operator = format!(
        "exec {} infra host-offer-v1 --scope fleet-fixture --name macbook \
         --probe {} --image {} --image-digest sha256:{} --storage {} \
         --disk-headroom 1GiB --guest-disk-min 60GiB --auxiliary-disk 1GiB --staging-disk 15GiB",
        quoted(common::af_binary()),
        quoted(&missing),
        quoted(&missing),
        "a".repeat(64),
        quoted(machine.root.path()),
    );
    // The fleet suite separately exercises real OpenSSH. This stand-in
    // runs the actual forced command while recording the request for schema parity.
    executable(
        &machine.path("bin/ssh"),
        &format!(
            r#"#!/bin/sh
for arg do
    if [ "$previous" = -i ]; then identity=$arg; fi
    previous=$arg
done
case "$arg" in
  'control-api http://localhost/pools')
    echo '{{"static":[],"dynamic":[],"release":"explicit","available":[]}}' ;;
  'control-api http://localhost/dynamic/allocations') echo '[]' ;;
  'af infra host-offer-v1')
    [ "$identity" = {} ] || exit 77
    export SSH_ORIGINAL_COMMAND=$arg
    /bin/cat > offer-request.json
    {operator} < offer-request.json ;;
  *) exit 77 ;;
esac
"#,
            quoted(
                &fs::canonicalize(machine.path("config"))
                    .unwrap()
                    .join("af/fleet/credentials/operator")
            )
        ),
    );
    machine.write(
        "context.json",
        &json!({
            "schema": "af/fleet-context@1", "scope": "fleet-fixture", "cluster": "absent",
            "management": {"host": "broker.invalid", "port": 22,
                           "user": "operator", "host_key": host_key}
        }),
    );
    success(
        machine
            .af(&[
                "infra",
                "connect",
                "--context",
                "lab",
                "--from",
                "context.json",
                "--credential-ref",
                "reader",
            ])
            .output()
            .unwrap(),
    );
    let args = [
        "infra",
        "host",
        "offer",
        "--context",
        "lab",
        "--name",
        "macbook",
        "--vcpu",
        "2",
        "--ram",
        "4GiB",
        "--disk",
        "1GiB",
        "--plan",
        "--json",
    ];
    require_failure(
        machine.af(&args).output().unwrap(),
        "Host offer route unavailable",
    );
    let output = machine
        .af(&args)
        .args(["--credential-ref", "operator"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let request: Value =
        serde_json::from_slice(&fs::read(machine.path("offer-request.json")).unwrap()).unwrap();
    schemas::valid(
        &schemas::validator("infra-host-offer-request-v1.json"),
        &request,
    );
    schemas::valid(&schemas::validator("infra-host-offer-v2.json"), &receipt);
    assert_eq!(receipt["host"], "macbook");
    assert_eq!(
        receipt["requested"],
        json!({"instances": 1, "vcpu": 2, "ramGiB": 4, "diskGiB": 1})
    );
    assert!(receipt["image"].is_null());
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        assert_eq!(receipt["outcome"]["kind"], "incompatible");
        assert_eq!(receipt["outcome"]["dimension"], "disk_bytes");
        assert_eq!(receipt["outcome"]["minimum"], 76u64 << 30);
    } else {
        assert_eq!(
            receipt["outcome"],
            json!({"kind": "unavailable", "reason": "unsupported_host"})
        );
    }
    assert!(!missing.exists());
}

fn mac_placement(host: &str) -> Value {
    json!({"context": "lab", "host": host, "os": "macos"})
}

fn mac_eligibility(machine: &Machine, host: &str, expected_exit: i32) -> Value {
    machine.write(
        "ticket.json",
        &json!({"task_id": "mac-task", "kind": "software", "goal": "Run on the Mac guest",
                "placement": mac_placement(host)}),
    );
    let output = machine
        .af(&["task", "eligibility", "--file", "ticket.json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(expected_exit), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    schemas::valid(&schemas::validator("task-eligibility-v1.json"), &receipt);
    assert_eq!(receipt["task_id"], "mac-task");
    assert_eq!(receipt["host"], host);
    assert_eq!(receipt["worker"].is_null(), expected_exit != 0);
    receipt
}

fn mac_fixture_runtime() -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(fs::read(common::af_binary()).unwrap());
    format!("sha256:{}", af_contracts::hex::encode(&digest))
}

fn mac_task_plan(machine: &Machine, repo: &Path, id: &str, placement: Value) -> Output {
    let mut ticket: Value =
        serde_json::from_slice(&fs::read(repo.join("ticket.json")).unwrap()).unwrap();
    ticket["task_id"] = json!(id);
    ticket["placement"] = placement;
    let filename = format!("{id}.json");
    machine.write(&filename, &ticket);
    machine
        .af(&[
            "task",
            "plan",
            "--repo",
            path(repo),
            "--file",
            &filename,
            "--json",
        ])
        .output()
        .unwrap()
}

fn mac_task_run(machine: &Machine, repo: &Path, id: &str, plan: &Value) -> Output {
    machine
        .af(&[
            "task",
            "run",
            id,
            "--repo",
            path(repo),
            "--confirm-plan",
            plan["plan_id"].as_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap()
}

fn assert_mac_task_authority(machine: &Machine, repo: &Path, id: &str, worker: &Value) {
    let project = project_for(machine, repo);
    let state = Path::new(project["workspaces"][0]["state"].as_str().unwrap());
    let store = af_store::store::EventStore::open_read_only(state.join("events.sqlite")).unwrap();
    let cas = af_store::Cas::open(state.join("cas")).unwrap();
    let revision = store.task_projection(&cas, id).unwrap().unwrap().revision;
    let authority = cas.get_json(&revision.authority.policy_id).unwrap();
    let schema = schemas::validator("placed-task-run-authority-v2.json");
    schemas::valid(&schema, &authority);
    assert_eq!(authority["placement"]["worker"], *worker);
    assert!(af_contracts::is_digest(
        authority["placement"]["controller"].as_str().unwrap()
    ));
    assert_eq!(
        authority["placement"]["requirement"],
        mac_placement("macbook")
    );
    let mut unpinned = authority;
    unpinned["placement"]
        .as_object_mut()
        .unwrap()
        .remove("controller");
    assert!(!schema.is_valid(&unpinned));
}

fn mac_inventory_fixture() -> Machine {
    let machine = Machine::new();
    let host_key = key(&machine, "host-key");
    for name in ["reader", "mac-execution"] {
        key(&machine, name);
        link(
            &machine,
            name,
            &format!("config/af/fleet/credentials/{name}"),
        );
    }
    executable(
        &machine.path("bin/ssh"),
        r#"#!/bin/sh
for arg do
    if [ "$previous" = -i ]; then identity=$arg; fi
    previous=$arg
done
case "$identity:$arg" in
  *'/reader:control-api http://localhost/pools')
    echo '{"static":[],"dynamic":[],"release":"explicit","available":[]}' ;;
  *'/reader:control-api http://localhost/dynamic/allocations') echo '[]' ;;
  *'/reader:af cluster mac-status-v1') exec /bin/cat worker-status.json ;;
  *'/mac-execution:af cluster mac-execution-v1')
    /bin/cat > execution-request.json
    [ ! -f wrong-boot ] && [ ! -f superseded ] || exit 77
    exec /bin/cat worker-status.json ;;
  *) exit 77 ;;
esac
"#,
    );
    machine.write(
        "context.json",
        &json!({
            "schema": "af/fleet-context@1", "scope": "fleet-fixture", "cluster": "absent",
            "management": {"host": "broker.invalid", "port": 22,
                           "user": "operator", "host_key": host_key}
        }),
    );
    success(
        machine
            .af(&[
                "infra",
                "connect",
                "--context",
                "lab",
                "--from",
                "context.json",
                "--credential-ref",
                "reader",
            ])
            .output()
            .unwrap(),
    );
    machine
}

#[test]
fn mac_task_eligibility_reads_the_pinned_inventory_on_each_query() {
    let machine = mac_inventory_fixture();
    machine.write(
        "ticket.json",
        &json!({"task_id": "mac-task", "kind": "software", "goal": "Run on the Mac guest"}),
    );
    require_failure(
        machine
            .af(&["task", "eligibility", "--file", "ticket.json"])
            .output()
            .unwrap(),
        "requires placement",
    );
    let (repo, _) = crate::task_cli::fixture_named(machine.root.path(), "pagination");
    let digest = |character: &str| format!("sha256:{}", character.repeat(64));
    let worker = json!({
        "worker_id": digest("1"), "allocation_id": digest("2"), "host": "macbook",
        "guest": digest("3"), "session": digest("4"), "os": "macos", "arch": "aarch64",
        "role": "compute", "runtime": mac_fixture_runtime(),
    });
    let mut inventory = json!({
        "schema": "af/mac-workers@1", "scope": "fleet-fixture", "host": "macbook",
        "workers": [],
    });
    machine.write("worker-status.json", &inventory);
    mac_eligibility(&machine, "macbook", 1);
    inventory["workers"] = json!([{"worker": worker, "ready": true}]);
    machine.write("worker-status.json", &inventory);
    assert_eq!(
        mac_eligibility(&machine, "macbook", 0)["worker"],
        inventory["workers"][0]["worker"]
    );
    mac_eligibility(&machine, "different-host", 1);
    require_failure(
        mac_task_plan(&machine, &repo, "wrong-host", mac_placement("other-mac")),
        "No eligible macOS worker",
    );
    let mut wrong_os = mac_placement("macbook");
    wrong_os["os"] = json!("linux");
    require_failure(
        mac_task_plan(&machine, &repo, "wrong-os", wrong_os),
        "placement",
    );

    let plan = as_json(mac_task_plan(
        &machine,
        &repo,
        "mac-native",
        mac_placement("macbook"),
    ));
    assert_mac_task_authority(&machine, &repo, "mac-native", &worker);
    // Even another ready, re-enrolled session needs a new plan.
    inventory["workers"][0]["worker"]["session"] = json!(digest("6"));
    machine.write("worker-status.json", &inventory);
    require_failure(
        mac_task_run(&machine, &repo, "mac-native", &plan),
        "session changed",
    );
    inventory["workers"][0]["worker"] = worker.clone();
    machine.write("worker-status.json", &inventory);

    fs::write(machine.path("wrong-boot"), "").unwrap();
    require_failure(
        mac_task_run(&machine, &repo, "mac-native", &plan),
        "route unavailable",
    );
    fs::remove_file(machine.path("wrong-boot")).unwrap();
    let completed = as_json(mac_task_run(&machine, &repo, "mac-native", &plan));
    assert_eq!(
        completed["result"]["domain_conclusion"], "verified",
        "{completed:#}"
    );
    let proof: Value =
        serde_json::from_slice(&fs::read(machine.path("execution-request.json")).unwrap()).unwrap();
    schemas::valid(&schemas::validator("mac-execution-request-v1.json"), &proof);
    assert_eq!(proof["worker"], worker);

    let pending = as_json(mac_task_plan(
        &machine,
        &repo,
        "mac-pending",
        mac_placement("macbook"),
    ));
    inventory["workers"][0]["ready"] = json!(false);
    machine.write("worker-status.json", &inventory);
    mac_eligibility(&machine, "macbook", 1);
    require_failure(
        mac_task_run(&machine, &repo, "mac-pending", &pending),
        "No eligible macOS worker",
    );
    inventory["workers"][0]["ready"] = json!(true);
    inventory["workers"][0]["worker"]["os"] = json!("linux");
    machine.write("worker-status.json", &inventory);
    require_failure(
        machine
            .af(&["task", "eligibility", "--file", "ticket.json"])
            .output()
            .unwrap(),
        "Mac worker response scope or host mismatch",
    );
    fs::remove_file(machine.path("worker-status.json")).unwrap();
    require_failure(
        machine
            .af(&["task", "eligibility", "--file", "ticket.json"])
            .output()
            .unwrap(),
        "Mac worker route unavailable",
    );
}

#[test]
fn mac_task_refuses_later_native_dispatch_after_session_changes() {
    let machine = mac_inventory_fixture();
    let digest = |character: &str| format!("sha256:{}", character.repeat(64));
    machine.write(
        "worker-status.json",
        &json!({
            "schema": "af/mac-workers@1", "scope": "fleet-fixture", "host": "macbook",
            "workers": [{"ready": true, "worker": {
                "worker_id": digest("1"), "allocation_id": digest("2"), "host": "macbook",
                "guest": digest("3"), "session": digest("4"), "os": "macos", "arch": "aarch64",
                "role": "compute", "runtime": mac_fixture_runtime(),
            }}],
        }),
    );
    let (repo, _) = crate::task_cli::fixture_named(machine.root.path(), "pagination");
    let implementer = repo.join(".af/task-packages/fixture/implementer/worker.py");
    let original = fs::read_to_string(&implementer).unwrap();
    // The first worker completes its work and supersedes fixture proof before it exits.
    fs::write(
        &implementer,
        format!(
            "{original}\nfrom pathlib import Path\nPath({}).touch()\n",
            json!(machine.path("superseded"))
        ),
    )
    .unwrap();
    crate::task_interrupt::commit_fixture(&repo);
    let id = "mac-mid-run";
    let plan = as_json(mac_task_plan(&machine, &repo, id, mac_placement("macbook")));
    require_failure(
        mac_task_run(&machine, &repo, id, &plan),
        "Mac worker route unavailable",
    );
    assert!(machine.path("superseded").exists(), "the implementer ran");
    let project = project_for(&machine, &repo);
    let state = Path::new(project["workspaces"][0]["state"].as_str().unwrap());
    let store = af_store::store::EventStore::open_read_only(state.join("events.sqlite")).unwrap();
    let cas = af_store::Cas::open(state.join("cas")).unwrap();
    let task = store.task_projection(&cas, id).unwrap().unwrap();
    let execution = task.execution.unwrap();
    assert!(execution.outputs.contains_key("root.nodes.implement"));
    assert!(!execution.outputs.contains_key("root.nodes.seal"));
    assert!(!execution.invocations.contains_key("root.nodes.check"));
}

#[test]
fn mac_cluster_claim_requires_dispatch_binding_and_authenticated_epoch() {
    let script = common::workspace().join("scripts/durability-e2e/test_cluster_artifacts.py");
    let af = common::af();
    success(
        Command::new("python3")
            .arg("-IBS")
            .arg(script)
            .arg(
                "NativeAdmission.check_mac_claim_requires_dispatch_binding_and_authenticated_epoch",
            )
            .env("AF_CLUSTER_TEST_BINARY", af.get_program())
            .envs(
                af.get_envs()
                    .filter_map(|(name, value)| value.map(|value| (name, value))),
            )
            .output()
            .unwrap(),
    );
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn host_offer_mac_lifecycle_replays_effects_and_fences_worker_sessions() {
    let machine = Machine::new();
    let host_key = key(&machine, "host-key");
    for name in ["operator", "mac-worker", "mac-execution"] {
        key(&machine, name);
        link(
            &machine,
            name,
            &format!("config/af/fleet/credentials/{name}"),
        );
    }
    let directory = fs::canonicalize(machine.root.path()).unwrap();
    let state = directory.join("controller");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = mac_fixture_runtime();
    fs::write(directory.join("runtime-digest"), &runtime).unwrap();
    {
        use sha2::{Digest, Sha256};
        let boot = success(
            Command::new("/usr/sbin/sysctl")
                .args(["-n", "kern.bootsessionuuid"])
                .output()
                .unwrap(),
        );
        let digest = Sha256::digest(boot.trim().to_ascii_lowercase());
        fs::write(
            directory.join("boot-digest"),
            format!("sha256:{}", af_contracts::hex::encode(&digest)),
        )
        .unwrap();
    }
    let sha = |ch: &str| format!("sha256:{}", ch.repeat(64));
    let probe = directory.join("probe");
    executable(
        &probe,
        &format!(
            "#!/bin/sh\n/bin/cat <<'EOF'\n{}\nEOF\n",
            json!({"build":"26B131", "hardware_model_digest":sha("a"),
                "minimum_vcpu":2, "minimum_ram_bytes":4u64 << 30,
                "maximum_vcpu":8, "maximum_ram_bytes":16u64 << 30}),
        ),
    );
    let supervisor = directory.join("supervisor");
    let python = Command::new("/bin/sh")
        .args(["-c", "command -v python3"])
        .output()
        .unwrap();
    let python = success(python);
    let fixture = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .join("crates/af/tests/fixtures/fleet/mac-supervisor.py");
    executable(
        &supervisor,
        &format!(
            "#!/bin/sh\nexec {} -I {} {}\n",
            quoted(Path::new(python.trim())),
            quoted(&fixture),
            quoted(&directory),
        ),
    );
    let route = format!(
        "{} infra host-offer-v1 --scope fleet-fixture --name macbook \
         --probe {} --image {} --image-digest {} --storage {} \
         --disk-headroom 1GiB --guest-disk-min 2GiB --auxiliary-disk 1GiB --staging-disk 1GiB \
         --state {} --supervisor {}",
        quoted(common::af_binary()),
        quoted(&probe),
        quoted(&directory.join("fixture.ipsw")),
        sha("a"),
        quoted(&directory),
        quoted(&state),
        quoted(&supervisor),
    );
    executable(
        &machine.path("bin/ssh"),
        &format!(
            r#"#!/bin/sh
for arg do
    if [ "$previous" = -i ]; then identity=$arg; fi
    previous=$arg
done
export SSH_ORIGINAL_COMMAND=$arg
case "$identity:$arg" in
  *'/operator:control-api http://localhost/pools'|*'/operator:control-api http://localhost/dynamic/allocations'|*'/operator:af infra host-offer-v1'|*'/operator:af infra controller-v1'|*'/operator:af cluster mac-status-v1')
    exec {route} --grant mutation --principal operator ;;
  *'/mac-execution:af cluster mac-execution-v1')
    /bin/cat > execution-request.json
    if [ -f inventory-execution ]; then
      exec {route} --grant mutation --principal operator < execution-request.json
    fi
    exec {route} --grant execution --principal guest --worker-allocation "$(/bin/cat allocation-id)" \
      --worker-session {session} --worker-runtime {runtime} < execution-request.json ;;
  *'/mac-worker:af cluster mac-enroll-v1')
    /bin/cat > enrollment-request.json
    exec {route} --grant worker --principal worker --worker-allocation "$(/bin/cat allocation-id)" \
      --worker-session {session} --worker-runtime {runtime} < enrollment-request.json ;;
  *) exit 77 ;;
esac
"#,
            session = sha("e"),
        ),
    );
    machine.write(
        "context.json",
        &json!({
            "schema":"af/fleet-context@1", "scope":"fleet-fixture", "cluster":"absent",
            "management":{"host":"broker.invalid", "port":22, "user":"operator", "host_key":host_key}
        }),
    );
    success(
        machine
            .af(&[
                "infra",
                "connect",
                "--context",
                "lab",
                "--from",
                "context.json",
                "--credential-ref",
                "operator",
            ])
            .output()
            .unwrap(),
    );
    let offer = |vcpu, disk| {
        machine
            .af(&[
                "infra",
                "host",
                "offer",
                "--context",
                "lab",
                "--name",
                "macbook",
                "--vcpu",
                vcpu,
                "--ram",
                "4GiB",
                "--disk",
                disk,
                "--plan",
                "--json",
            ])
            .output()
            .unwrap()
    };
    let refuse = |output: Output, dimension| {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        schemas::valid(&schemas::validator("infra-host-offer-v2.json"), &receipt);
        assert_eq!(receipt["outcome"]["dimension"], dimension);
        receipt
    };
    let refused_disk = refuse(offer("2", "3GiB"), "disk_bytes");
    let refused_cpu = refuse(offer("1", "4GiB"), "vcpu");
    assert!(!state.join("mac-journal.json").exists());
    assert!(!machine.path("supervisor-request.json").exists());

    let first = as_json(offer("2", "4GiB"));
    schemas::valid(&schemas::validator("infra-host-offer-v2.json"), &first);
    let id = first["outcome"]["plan_id"].as_str().unwrap();
    let second = as_json(offer("3", "4GiB"));
    let second_id = second["outcome"]["plan_id"].as_str().unwrap();
    assert_ne!(id, second_id);
    let apply = |plan| {
        machine
            .af(&["infra", "apply", "--context", "lab", plan, "--json"])
            .output()
            .unwrap()
    };
    let first_apply = apply(id);
    assert_eq!(first_apply.status.code(), Some(1), "{first_apply:?}");
    let lost_create_reply: Value = serde_json::from_slice(&first_apply.stdout).unwrap();
    assert_eq!(
        lost_create_reply["allocations"][0]["record"]["phase"], "create_pending",
        "{first_apply:?}"
    );
    assert!(
        !apply(second_id).status.success(),
        "overcommitted the single guest slot"
    );
    let applied = as_json(apply(id));
    schemas::valid(&schemas::validator("infra-mac-lifecycle-v1.json"), &applied);
    assert_eq!(applied["allocations"][0]["record"]["allocation_id"], id);
    assert_eq!(applied["allocations"][0]["record"]["phase"], "allocated");
    let first_guest = applied["allocations"][0]["live"]["guest"].as_str().unwrap();
    let inventory = machine.json(&["infra", "allocations", "--context", "lab", "--json"]);
    assert_eq!(inventory["allocations"][0]["live"]["running"], true);
    let journal = || {
        let value = fs::read(state.join("mac-journal.json")).unwrap();
        let value = serde_json::from_slice(&value).unwrap();
        schemas::valid(&schemas::validator("infra-mac-journal-v1.json"), &value);
        value
    };
    let _ = journal();

    fs::write(machine.path("allocation-id"), id).unwrap();
    let enroll = || {
        machine
            .af(&[
                "cluster",
                "enroll",
                "--context",
                "lab",
                "--allocation",
                id,
                "--role",
                "compute",
            ])
            .output()
            .unwrap()
    };
    let status = || machine.json(&["cluster", "status", "--context", "lab"]);
    machine.write(
        "ticket.json",
        &json!({"task_id": "mac-task", "kind": "software", "goal": "Run on the Mac guest"}),
    );
    assert_eq!(status()["workers"], json!([]));
    mac_eligibility(&machine, "macbook", 1);
    let operator = [
        "cluster",
        "enroll",
        "--context",
        "lab",
        "--allocation",
        id,
        "--role",
        "compute",
        "--credential-ref",
        "operator",
    ];
    require_failure(
        machine.af(&operator).output().unwrap(),
        "distinct worker grant",
    );
    fs::write(machine.path("wrong-os"), "").unwrap();
    assert!(!enroll().status.success());
    fs::remove_file(machine.path("wrong-os")).unwrap();
    let enrolled = as_json(enroll());
    assert_eq!(enrolled, as_json(enroll()));
    schemas::valid(&schemas::validator("mac-workers-v1.json"), &enrolled);
    schemas::valid(
        &schemas::validator("mac-enrollment-request-v1.json"),
        &serde_json::from_slice(&fs::read(machine.path("enrollment-request.json")).unwrap())
            .unwrap(),
    );
    assert_eq!(enrolled["workers"][0]["worker"]["host"], "macbook");
    assert_eq!(enrolled["workers"][0]["worker"]["guest"], first_guest);
    let eligible = mac_eligibility(&machine, "macbook", 0);
    assert_eq!(eligible["worker"], enrolled["workers"][0]["worker"]);
    let (repo, _) = crate::task_cli::fixture_named(machine.root.path(), "pagination");
    require_failure(
        mac_task_plan(&machine, &repo, "wrong-host", mac_placement("other-mac")),
        "No eligible macOS worker",
    );
    let mut wrong_os = mac_placement("macbook");
    wrong_os["os"] = json!("linux");
    require_failure(
        mac_task_plan(&machine, &repo, "wrong-os", wrong_os),
        "placement",
    );
    let plan = as_json(mac_task_plan(
        &machine,
        &repo,
        "mac-native",
        mac_placement("macbook"),
    ));
    let pending_plan = as_json(mac_task_plan(
        &machine,
        &repo,
        "mac-pending",
        mac_placement("macbook"),
    ));
    assert_mac_task_authority(&machine, &repo, "mac-native", &eligible["worker"]);
    fs::write(machine.path("inventory-execution"), "").unwrap();
    require_failure(
        mac_task_run(&machine, &repo, "mac-native", &plan),
        "Mac worker route unavailable",
    );
    fs::remove_file(machine.path("inventory-execution")).unwrap();
    let completed = as_json(mac_task_run(&machine, &repo, "mac-native", &plan));
    assert_eq!(
        completed["result"]["domain_conclusion"], "verified",
        "{completed:#}"
    );
    let verify: Value =
        serde_json::from_slice(&fs::read(machine.path("supervisor-verify-request.json")).unwrap())
            .unwrap();
    schemas::valid(
        &schemas::validator("mac-supervisor-request-v2.json"),
        &verify,
    );
    assert_eq!(verify["command"]["kind"], "verify");

    mac_eligibility(&machine, "different-host", 1);
    fs::write(machine.path("wrong-os"), "").unwrap();
    mac_eligibility(&machine, "macbook", 1);
    fs::remove_file(machine.path("wrong-os")).unwrap();
    fs::write(machine.path("unavailable"), "").unwrap();
    let disconnected = status();
    assert_eq!(disconnected["workers"][0]["ready"], false);
    mac_eligibility(&machine, "macbook", 1);
    fs::remove_file(machine.path("unavailable")).unwrap();
    assert_eq!(status(), enrolled);
    mac_eligibility(&machine, "macbook", 0);
    fs::write(machine.path("superseded"), "").unwrap();
    let superseded = status();
    assert_eq!(superseded["workers"][0]["ready"], false);
    assert!(!enroll().status.success());
    mac_eligibility(&machine, "macbook", 1);
    require_failure(
        mac_task_run(&machine, &repo, "mac-pending", &pending_plan),
        "No eligible macOS worker",
    );
    fs::remove_file(machine.path("superseded")).unwrap();

    let release = machine.json(&[
        "infra",
        "release",
        "--context",
        "lab",
        id,
        "--plan",
        "--json",
    ]);
    let release_id = release["consent"]["id"].as_str().unwrap();
    let first_release = apply(release_id);
    assert_eq!(first_release.status.code(), Some(1), "{first_release:?}");
    let releasing: Value = serde_json::from_slice(&first_release.stdout).unwrap();
    assert_eq!(
        releasing["allocations"][0]["record"]["phase"],
        "release_pending"
    );
    assert_eq!(status()["workers"][0]["ready"], false);
    mac_eligibility(&machine, "macbook", 1);
    let released = as_json(apply(release_id));
    assert_eq!(as_json(apply(release_id)), released);
    assert_eq!(released["allocations"][0]["record"]["phase"], "released");
    require_failure(
        mac_task_run(&machine, &repo, "mac-pending", &pending_plan),
        "No eligible macOS worker",
    );
    assert_eq!(
        released["allocations"][0]["record"]["retained_bytes"],
        3u64 << 30
    );
    schemas::valid(
        &schemas::validator("infra-mac-lifecycle-v1.json"),
        &released,
    );
    let next = as_json(offer("2", "4GiB"));
    let next_id = next["outcome"]["plan_id"].as_str().unwrap();
    assert_ne!(next_id, id);
    assert_eq!(apply(next_id).status.code(), Some(1));
    let reused = as_json(apply(next_id));
    let next_guest = reused["allocations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|allocation| allocation["record"]["allocation_id"] == next_id)
        .unwrap();
    assert_eq!(next_guest["record"]["phase"], "allocated");
    assert_ne!(next_guest["live"]["guest"], first_guest);
    let replayed_release = as_json(apply(release_id));
    assert_eq!(replayed_release["allocations"], reused["allocations"]);
    assert_eq!(replayed_release["consent"], released["consent"]);
    mac_eligibility(&machine, "macbook", 1);
    let _ = journal();
    println!(
        "mac-infra-recovery-evidence {}",
        json!({
            "case":"mac-infra-lifecycle-protocol", "substrate":"disposable_supervisor_fixture",
            "disk_refusal":refused_disk, "cpu_refusal":refused_cpu, "lost_create_reply":lost_create_reply,
            "recovered_create":applied, "enrollment":enrolled, "unavailable":disconnected,
            "task_eligibility":eligible, "native_task_fixture":completed,
            "reused_slot":reused, "release_replay":replayed_release,
            "superseded":superseded, "lost_release_reply":releasing, "recovered_release":released,
            "native_qualification":"not_run",
        })
    );
}
