//! Telemetry's performance contract (design §12, §15 P5): the overhead script's one-pair smoke
//! over the three pinned bench fixtures, its gate rule on recorded distributions, and the
//! read-latency corpus generator's determinism. Every script runs with a private HOME and private
//! XDG roots, and so does every `af` the scripts start.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

use crate::schemas;

fn workspace() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

const FIXTURES: [&str; 3] = [
    "telemetry-bench-concurrent",
    "telemetry-bench-dense",
    "telemetry-bench-store",
];

/// A private machine for one script: its HOME and XDG roots below one temporary directory.
struct Machine {
    _root: tempfile::TempDir,
    root: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for name in ["home", "config", "state", "data", "cache", "work"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
        }
        Self {
            _root: directory,
            root,
        }
    }

    /// `python3 scripts/NAME ARGS` with this machine's roots.
    fn script(&self, name: &str, args: &[&str]) -> Output {
        Command::new("python3")
            .arg(workspace().join("scripts").join(name))
            .args(args)
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("AF_TEST_WAKE_ACCOUNT_HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("TMPDIR", self.root.join("work"))
            .env("AF_SELF_OFFLINE", "1")
            .env_remove("AF_TELEMETRY__LEVEL")
            .output()
            .unwrap()
    }
}

fn text(output: &Output) -> String {
    format!(
        "exit {:?}\n{}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", text(output)))
}

/// Every object of `schema` names all its properties as required, so a document that validates
/// carries exactly the fields the schema names: one shape, one version (ADR-0145).
fn every_property_required(schema: &Value) {
    match schema {
        Value::Object(object) => {
            if let Some(Value::Object(properties)) = object.get("properties") {
                let mut named: Vec<&String> = properties.keys().collect();
                let mut required: Vec<&str> = object["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|name| name.as_str().unwrap())
                    .collect();
                named.sort();
                required.sort();
                assert_eq!(named, required, "{schema}");
                assert_eq!(object["additionalProperties"], json!(false), "{schema}");
            }
            object.values().for_each(every_property_required);
        }
        Value::Array(items) => items.iter().for_each(every_property_required),
        _ => {}
    }
}

fn schema_document(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(workspace().join("schemas").join(name)).unwrap()).unwrap()
}

/// `pointer`'s object with one field the schema does not name is refused.
fn refuses_unnamed(validator: &jsonschema::Validator, document: &Value, pointers: &[&str]) {
    for pointer in pointers {
        let mut extended = document.clone();
        extended
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("{pointer}"))
            .as_object_mut()
            .unwrap()
            .insert("unnamed".into(), json!(1));
        assert!(
            !validator.is_valid(&extended),
            "{pointer}: an unnamed field passed"
        );
    }
}

/// Design §12 and §15 P5, the one-pair smoke `make check` runs: one pair of every bench fixture
/// at `--scale smoke` through the real binary. Every run exits as its fixture expects, leaves no
/// telemetry at `off` and a sealed segment at `spans`; the dense fixture yields its drain
/// latency; the document validates against `af/telemetry-overhead@3`, is `not_judged` (one pair,
/// smoke scale), and `--judge` recomputes exactly the figures it printed.
#[test]
fn telemetry_overhead_smoke() {
    let machine = Machine::new();
    let work = machine.root.join("work/overhead");
    let output = machine.script(
        "telemetry-overhead.py",
        &[
            "--af",
            crate::common::af_binary().to_str().unwrap(),
            "--pairs",
            "1",
            "--scale",
            "smoke",
            "--work",
            work.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let measured = document(&output);
    let validator = schemas::validator("telemetry-overhead-v3.json");
    schemas::valid(&validator, &measured);
    every_property_required(&schema_document("telemetry-overhead-v3.json"));
    let names: Vec<&str> = measured["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fixture| fixture["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, FIXTURES, "{measured}");
    for fixture in measured["fixtures"].as_array().unwrap() {
        let pairs = fixture["pairs"].as_array().unwrap();
        assert_eq!(pairs.len(), 1, "{fixture}");
        let pair = &pairs[0];
        assert_eq!(pair["off"]["exit_code"], 0, "{fixture}");
        assert_eq!(pair["spans"]["exit_code"], 0, "{fixture}");
        assert_eq!(
            pair["off"]["segments"], 0,
            "nothing recorded at off: {fixture}"
        );
        assert!(
            pair["spans"]["segments"].as_u64().unwrap() >= 1,
            "a sealed segment at spans: {fixture}"
        );
        assert!(
            fixture["store_events"].as_u64().unwrap() > 0,
            "the run appended Store events: {fixture}"
        );
    }
    assert_eq!(measured["drain"]["fixture"], "telemetry-bench-dense");
    assert_eq!(measured["drain"]["pairs"].as_array().unwrap().len(), 1);
    // Both ends of a drain are readings of the one CLOCK_MONOTONIC, the harness's last write
    // before the command's observed exit, so a run's physical drain through the real binary is
    // never negative.
    assert_eq!(
        measured["drain"]["boundary"],
        "harness_last_write_to_command_exit"
    );
    assert_eq!(measured["drain"]["clock"], "CLOCK_MONOTONIC");
    // The binary under test is the current tree: its workload is the committed one, every
    // package pinned as committed and computed by its own `af catalog digest`.
    assert_eq!(measured["fixture_contract"]["name"], "native-task-review@1");
    assert_eq!(
        measured["fixture_contract"]["fixtures"]
            .as_array()
            .unwrap()
            .len(),
        FIXTURES.len()
    );
    let store_catalog: toml::Value = toml::from_str(
        &std::fs::read_to_string(work.join("telemetry-bench-store/pristine/.af/task-catalog.toml"))
            .unwrap(),
    )
    .unwrap();
    let produced = measured["fixture_contract"]["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fixture| fixture["fixture"] == "telemetry-bench-store")
        .unwrap();
    assert_eq!(
        produced["packages"]["bench/checks"],
        store_catalog["packages"]["bench/checks"]["digest"]
            .as_str()
            .unwrap(),
        "smoke provenance must name the actual canonically re-pinned package"
    );
    for level in ["off_ms", "spans_ms"] {
        let drain = measured["drain"]["pairs"][0][level].as_f64().unwrap();
        assert!(drain >= 0.0, "{level}: {measured}");
    }
    assert_eq!(measured["protocol"]["scale"], "smoke");
    assert_eq!(measured["gate"]["verdict"], "not_judged", "{measured}");
    // The work directory held every run, each removed once measured.
    for fixture in FIXTURES {
        let runs: Vec<String> = std::fs::read_dir(work.join(fixture))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(runs, ["pristine"], "{fixture}");
    }
    // The rule recomputes what the measurement printed.
    let recorded = machine.root.join("work/smoke.json");
    std::fs::write(&recorded, serde_json::to_vec(&measured).unwrap()).unwrap();
    let judged = machine.script(
        "telemetry-overhead.py",
        &["--judge", recorded.to_str().unwrap(), "--json"],
    );
    assert_eq!(judged.status.code(), Some(0), "{}", text(&judged));
    assert_eq!(document(&judged), measured);
    // One shape: a field the schema does not name is refused wherever it is added.
    refuses_unnamed(
        &validator,
        &measured,
        &[
            "",
            "/af",
            "/machine",
            "/protocol",
            "/fixtures/0",
            "/fixtures/0/pairs/0",
            "/fixtures/0/pairs/0/off",
            "/fixture_contract",
            "/fixture_contract/fixtures/0",
            "/drain",
            "/drain/pairs/0",
            "/gate",
        ],
    );
}

/// The gate materializes the source tree read-only: the overhead script's copy step (`prepare`,
/// then every run's copy of the pristine repository) leaves user write on every directory and
/// file it creates, so the smoke writes `pristine/bench.json`, commits it, and removes each run,
/// whatever the modes of the fixture it copies.
#[test]
fn telemetry_overhead_copy_is_writable_from_a_read_only_source() {
    use std::os::unix::fs::PermissionsExt;
    fn walk(path: &Path, visit: &mut dyn FnMut(&Path, bool)) {
        let directory = path.is_dir();
        if directory {
            for entry in std::fs::read_dir(path).unwrap().flatten() {
                walk(&entry.path(), visit);
            }
        }
        visit(path, directory);
    }
    let machine = Machine::new();
    let fixtures = machine.root.join("work/read-only");
    let source = fixtures.join("telemetry-bench-dense");
    std::fs::create_dir_all(&fixtures).unwrap();
    let copied = Command::new("cp")
        .arg("-R")
        .arg(workspace().join("fixtures/telemetry-bench/telemetry-bench-dense"))
        .arg(&source)
        .status()
        .unwrap();
    assert!(copied.success());
    walk(&fixtures, &mut |path, directory| {
        let mode = if directory { 0o555 } else { 0o444 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    });
    assert!(std::fs::write(source.join("repo/bench.json"), b"{}").is_err());
    let work = machine.root.join("work/prepared");
    // Loaded as a module, the script writes no bytecode cache beside itself.
    let program = "import importlib.util, pathlib, sys\n\
         sys.dont_write_bytecode = True\n\
         spec = importlib.util.spec_from_file_location('overhead', sys.argv[1])\n\
         overhead = importlib.util.module_from_spec(spec)\n\
         spec.loader.exec_module(overhead)\n\
         overhead.FIXTURES_DIR = pathlib.Path(sys.argv[2])\n\
         work = pathlib.Path(sys.argv[3])\n\
         pristine, _ = overhead.prepare('telemetry-bench-dense', 'smoke', work, sys.argv[4],\n\
                                        'native-task-review@1')\n\
         overhead.copy_writable(pristine, work / 'run' / 'repo')\n\
         (work / 'run' / 'repo' / 'bench.json').write_text('{}')\n\
         print(pristine)\n";
    let output = Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(program)
        .arg(workspace().join("scripts/telemetry-overhead.py"))
        .arg(&fixtures)
        .arg(&work)
        .arg(crate::common::af_binary())
        .current_dir(&machine.root)
        .env("HOME", machine.root.join("home"))
        .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.root.join("home"))
        .env("XDG_CONFIG_HOME", machine.root.join("config"))
        .env("XDG_STATE_HOME", machine.root.join("state"))
        .env("XDG_DATA_HOME", machine.root.join("data"))
        .env("XDG_CACHE_HOME", machine.root.join("cache"))
        .env("TMPDIR", machine.root.join("work"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let bench: Value = serde_json::from_slice(
        &std::fs::read(work.join("telemetry-bench-dense/pristine/bench.json")).unwrap(),
    )
    .unwrap();
    assert!(bench["harness"].is_object(), "{bench}");
    // Every entry copied from the fixture, and every entry of a run's copy (git's own read-only
    // objects included, which git writes 0444 in the pristine repository).
    walk(&work, &mut |path, directory| {
        let relative = path.strip_prefix(&work).unwrap();
        if relative.starts_with("telemetry-bench-dense/pristine/.git") {
            return;
        }
        let mode = std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode();
        let wanted = if directory { 0o700 } else { 0o600 };
        assert_eq!(mode & wanted, wanted, "{}: {mode:o}", path.display());
    });
    std::fs::remove_dir_all(&work).unwrap();
    walk(&fixtures, &mut |path, directory| {
        let mode = if directory { 0o755 } else { 0o644 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    });
}

/// A refused local command has a canonical NotRun result, not an invented empty runtime
/// evidence document whose validation error hides the actual storage refusal.
#[test]
fn unstarted_check_keeps_its_original_disk_refusal_without_empty_runtime_evidence() {
    let machine = Machine::new();
    let work = machine.root.join("work/refused");
    let program = "import importlib.util, pathlib, sys\n\
        sys.dont_write_bytecode = True\n\
        spec = importlib.util.spec_from_file_location('overhead', sys.argv[1])\n\
        overhead = importlib.util.module_from_spec(spec)\n\
        spec.loader.exec_module(overhead)\n\
        repo, _ = overhead.prepare('telemetry-bench-concurrent', 'smoke', pathlib.Path(sys.argv[2]), sys.argv[3], overhead.CURRENT_CONTRACT)\n\
        print(repo)\n";
    let prepared = Command::new("python3")
        .args(["-I", "-B", "-c", program])
        .arg(workspace().join("scripts/telemetry-overhead.py"))
        .arg(&work)
        .arg(crate::common::af_binary())
        .current_dir(&machine.root)
        .env("TMPDIR", machine.root.join("work"))
        .env("HOME", machine.root.join("home"))
        .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.root.join("home"))
        .output()
        .unwrap();
    assert!(prepared.status.success(), "{}", text(&prepared));
    let repo = work.join("telemetry-bench-concurrent/pristine");
    let state = machine.root.join("refused-store");
    let output = crate::common::af()
        .current_dir(repo)
        .env("AF_TEST_FREE_BYTES", "0")
        .args(["task", "start", "--execute", "--file"])
        .arg(workspace().join("fixtures/telemetry-bench/telemetry-bench-concurrent/task.json"))
        .arg("--state")
        .arg(&state)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{}", text(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("insufficient_disk:"),
        "{}",
        text(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("finished/gate_failed/preflight_failed"),
        "{}",
        text(&output)
    );
    let shown = document(&output);
    assert_eq!(shown["result"]["execution"], "incomplete", "{shown}");
    assert_eq!(shown["result"]["acceptance"], "inconclusive", "{shown}");
    assert!(shown.get("runtime_observations").is_none(), "{shown}");
    let node = shown["run_reports"][0]["report"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["node"] == "root.nodes.check")
        .unwrap();
    assert_eq!(node["outcome"]["kind"], "completed", "{shown}");
    let cas = af_store::Cas::open_existing(state.join("cas")).unwrap();
    let output = cas
        .get_artifact(node["outcome"]["output_id"].as_str().unwrap())
        .unwrap();
    let receipt = cas
        .get_artifact(
            output.payload["outputs"]["result"]["artifact_ids"][0]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(receipt.artifact_type, "af/TaskCheckReceipt@2");
    let check = cas
        .get_json(receipt.payload["checks"]["syntax"].as_str().unwrap())
        .unwrap();
    assert_eq!(check["status"], "not_run", "{check}");
    assert!(
        check["reason"]
            .as_str()
            .unwrap()
            .starts_with("insufficient_disk:"),
        "{check}"
    );
}

/// A fixture repository runs no background git work: `prepare` writes `gc.auto=0`,
/// `maintenance.auto=false` and `gc.autoDetach=false` into the pristine repository's own config,
/// a run's copy made by `copy_writable` carries them too, and no `*.lock` (a detached `git
/// maintenance run --auto` holds `objects/maintenance.lock`) remains under either `.git`.
#[test]
fn telemetry_overhead_prepare_runs_no_background_git() {
    fn locks(path: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(path).unwrap().flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                locks(&path, found);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                found.push(path);
            }
        }
    }
    let machine = Machine::new();
    let work = machine.root.join("work/prepared");
    // Loaded as a module, the script writes no bytecode cache beside itself.
    let program = "import importlib.util, pathlib, sys\n\
         sys.dont_write_bytecode = True\n\
         spec = importlib.util.spec_from_file_location('overhead', sys.argv[1])\n\
         overhead = importlib.util.module_from_spec(spec)\n\
         spec.loader.exec_module(overhead)\n\
         work = pathlib.Path(sys.argv[2])\n\
         pristine, _ = overhead.prepare('telemetry-bench-dense', 'smoke', work, sys.argv[3],\n\
                                        'native-task-review@1')\n\
         overhead.copy_writable(pristine, work / 'run' / 'repo')\n";
    let output = Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(program)
        .arg(workspace().join("scripts/telemetry-overhead.py"))
        .arg(&work)
        .arg(crate::common::af_binary())
        .current_dir(&machine.root)
        .env("HOME", machine.root.join("home"))
        .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.root.join("home"))
        .env("XDG_CONFIG_HOME", machine.root.join("config"))
        .env("XDG_STATE_HOME", machine.root.join("state"))
        .env("XDG_DATA_HOME", machine.root.join("data"))
        .env("XDG_CACHE_HOME", machine.root.join("cache"))
        .env("TMPDIR", machine.root.join("work"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    for repo in [
        work.join("telemetry-bench-dense/pristine"),
        work.join("run/repo"),
    ] {
        for (key, value) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("gc.autoDetach", "false"),
        ] {
            let read = Command::new("git")
                .args(["config", "--local", "--get", key])
                .current_dir(&repo)
                .env("HOME", machine.root.join("home"))
                .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.root.join("home"))
                .env("XDG_CONFIG_HOME", machine.root.join("config"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_CONFIG")
                .output()
                .unwrap();
            assert!(
                read.status.success(),
                "{}: {key}: {}",
                repo.display(),
                text(&read)
            );
            assert_eq!(
                String::from_utf8_lossy(&read.stdout).trim(),
                value,
                "{}: {key}",
                repo.display()
            );
        }
        let mut found = Vec::new();
        locks(&repo.join(".git"), &mut found);
        assert!(found.is_empty(), "{}: {found:?}", repo.display());
    }
}

/// Recorded wall times, `off` then `spans`, in milliseconds: 20 pairs per fixture.
const CONCURRENT: [(f64, f64); 20] = [
    (2911.4, 2930.2),
    (2876.0, 2899.1),
    (2950.3, 2961.0),
    (2899.7, 2921.5),
    (2930.1, 2937.4),
    (2888.8, 2910.0),
    (2941.2, 2950.9),
    (2902.5, 2914.8),
    (2919.9, 2944.1),
    (2895.0, 2903.3),
    (2908.6, 2925.7),
    (2925.3, 2936.0),
    (2880.4, 2899.9),
    (2934.8, 2948.2),
    (2913.1, 2920.6),
    (2899.0, 2917.3),
    (2944.7, 2956.1),
    (2906.2, 2921.9),
    (2921.0, 2933.4),
    (2890.5, 2907.7),
];
const DENSE: [(f64, f64); 20] = [
    (631.2, 636.0),
    (628.4, 633.1),
    (640.0, 641.9),
    (635.5, 640.2),
    (629.9, 636.8),
    (633.3, 635.0),
    (638.1, 644.7),
    (630.6, 634.2),
    (636.7, 639.5),
    (632.0, 637.7),
    (634.4, 638.0),
    (629.1, 633.9),
    (637.5, 640.1),
    (631.8, 636.3),
    (635.0, 637.2),
    (633.9, 639.8),
    (628.7, 632.0),
    (639.2, 642.5),
    (630.3, 635.6),
    (634.8, 636.9),
];
const STORE: [(f64, f64); 20] = [
    (12750.2, 12801.4),
    (12688.9, 12760.0),
    (12811.3, 12840.7),
    (12702.6, 12769.8),
    (12795.0, 12828.3),
    (12733.1, 12790.6),
    (12760.4, 12811.9),
    (12699.8, 12744.5),
    (12822.7, 12861.0),
    (12741.5, 12800.2),
    (12770.0, 12809.4),
    (12715.9, 12768.3),
    (12789.6, 12830.0),
    (12728.2, 12771.7),
    (12801.8, 12852.6),
    (12744.0, 12790.1),
    (12693.3, 12750.8),
    (12780.5, 12822.2),
    (12722.9, 12777.0),
    (12766.1, 12804.9),
];
/// Drain latency, `off` then `spans`, in milliseconds, of the dense fixture's pairs.
const DRAIN: [(f64, f64); 20] = [
    (0.645, 0.601),
    (0.562, 0.645),
    (0.606, 0.628),
    (0.591, 0.613),
    (0.633, 0.640),
    (0.610, 0.598),
    (0.587, 0.622),
    (0.640, 0.651),
    (0.599, 0.605),
    (0.615, 0.631),
    (0.602, 0.590),
    (0.628, 0.644),
    (0.594, 0.611),
    (0.637, 0.629),
    (0.608, 0.626),
    (0.583, 0.600),
    (0.621, 0.639),
    (0.612, 0.607),
    (0.596, 0.618),
    (0.630, 0.642),
];

fn run(wall_ms: f64, segments: u64) -> Value {
    json!({"wall_ms": wall_ms, "exit_code": 0, "peak_rss_bytes": 40_000_000, "segments": segments})
}

/// A recorded document: its pairs as measured, every figure left for the rule to compute.
fn recorded(fixtures: &[(&str, &[(f64, f64)])], drain: &[(f64, f64)], scale: &str) -> Value {
    let fixtures: Vec<Value> = fixtures
        .iter()
        .map(|(name, pairs)| {
            json!({
                "name": name,
                "command": "task start --execute",
                "store_events": 48,
                "pairs": pairs.iter().enumerate().map(|(index, (off, spans))| json!({
                    "order": if index % 2 == 0 { ["off", "spans"] } else { ["spans", "off"] },
                    "off": run(*off, 0),
                    "spans": run(*spans, 1),
                    "difference_pct": 0.0,
                })).collect::<Vec<_>>(),
                "median_pct": 0.0,
                "interval_pct": [0.0, 0.0],
                "passed": false,
            })
        })
        .collect();
    json!({
        "schema": "af/telemetry-overhead@3",
        "af": {"path": "/recorded/af", "version": "af 0.14.0-rc.1"},
        "fixture_contract": {"name": "native-task-review@1", "release": "0.14.0-rc.1",
                             "check_receipt": "af/TaskCheckReceipt@2", "fixtures": []},
        "machine": {"os": "darwin", "arch": "arm64", "cpus": 14, "load1": 2.5},
        "protocol": {"pairs": 20, "scale": scale, "seed": 20261021, "resamples": 10000,
                     "median_bound_pct": 2.0, "upper_bound_pct": 3.0},
        "fixtures": fixtures,
        "drain": {
            "fixture": "telemetry-bench-dense",
            "bound_ms": 10.0,
            "boundary": "harness_last_write_to_command_exit",
            "clock": "CLOCK_MONOTONIC",
            "pairs": drain.iter().map(|(off, spans)| json!({
                "off_ms": off, "spans_ms": spans, "difference_ms": 0.0
            })).collect::<Vec<_>>(),
            "median_ms": 0.0,
            "interval_ms": [0.0, 0.0],
            "passed": false,
        },
        "gate": {"verdict": "not_judged", "reasons": []},
    })
}

/// `--judge` over `document`: its exit code and the recomputed document.
fn judge(machine: &Machine, recorded: &Value) -> (Option<i32>, Value) {
    let path = machine.root.join("work/recorded.json");
    std::fs::write(&path, serde_json::to_vec(recorded).unwrap()).unwrap();
    let output = machine.script(
        "telemetry-overhead.py",
        &["--judge", path.to_str().unwrap(), "--json"],
    );
    let code = output.status.code();
    let judged = if code == Some(1) {
        Value::Null
    } else {
        document(&output)
    };
    (code, judged)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len() % 2 == 0 {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Design §12: the gate passes when every fixture's median paired overhead is at most 2% and the
/// upper bound of its 95% bootstrap interval at most 3%, and the dense fixture's drain latency
/// median difference at most 10 ms — on recorded distributions, at the bounds and past each, and
/// it is judged only over all three fixtures at full scale with 20 pairs.
#[test]
fn telemetry_overhead_gate_rule() {
    let machine = Machine::new();
    let validator = schemas::validator("telemetry-overhead-v3.json");
    let all = |concurrent: &[(f64, f64)], dense: &[(f64, f64)], store: &[(f64, f64)]| {
        vec![
            ("telemetry-bench-concurrent", concurrent.to_vec()),
            ("telemetry-bench-dense", dense.to_vec()),
            ("telemetry-bench-store", store.to_vec()),
        ]
    };
    let build = |fixtures: Vec<(&str, Vec<(f64, f64)>)>, drain: &[(f64, f64)], scale: &str| {
        let borrowed: Vec<(&str, &[(f64, f64)])> = fixtures
            .iter()
            .map(|(name, pairs)| (*name, pairs.as_slice()))
            .collect();
        recorded(&borrowed, drain, scale)
    };

    // The recorded distributions pass, and every figure is the rule's own.
    let (code, passed) = judge(
        &machine,
        &build(all(&CONCURRENT, &DENSE, &STORE), &DRAIN, "full"),
    );
    assert_eq!(code, Some(0), "{passed}");
    schemas::valid(&validator, &passed);
    assert_eq!(passed["gate"], json!({"verdict": "pass", "reasons": []}));
    for (fixture, pairs) in
        passed["fixtures"]
            .as_array()
            .unwrap()
            .iter()
            .zip([&CONCURRENT[..], &DENSE[..], &STORE[..]])
    {
        let differences: Vec<f64> = pairs
            .iter()
            .map(|(off, spans)| round3((spans - off) / off * 100.0))
            .collect();
        // Each rounded to the thousandth, Python's ties to even against Rust's away from zero.
        assert!(
            (fixture["median_pct"].as_f64().unwrap() - round3(median(differences.clone()))).abs()
                < 0.002,
            "{fixture}"
        );
        let interval = &fixture["interval_pct"];
        let (low, high) = (interval[0].as_f64().unwrap(), interval[1].as_f64().unwrap());
        let (least, most) = differences
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, m), v| (l.min(*v), m.max(*v)));
        assert!(least <= low && low <= fixture["median_pct"].as_f64().unwrap());
        assert!(fixture["median_pct"].as_f64().unwrap() <= high && high <= most);
        assert_eq!(fixture["passed"], true);
    }
    let drain: Vec<f64> = DRAIN
        .iter()
        .map(|(off, spans)| round3(spans - off))
        .collect();
    assert!((passed["drain"]["median_ms"].as_f64().unwrap() - round3(median(drain))).abs() < 0.002);
    // The same pairs judged again give the same document: the bootstrap is seeded.
    assert_eq!(judge(&machine, &passed).1, passed);

    // Exactly at the bounds passes: every pair 2% over, so the interval is [2%, 2%].
    let at_bound: Vec<(f64, f64)> = (0..20).map(|_| (1000.0, 1020.0)).collect();
    let (code, judged) = judge(
        &machine,
        &build(all(&at_bound, &DENSE, &STORE), &[(0.5, 10.5); 20], "full"),
    );
    assert_eq!(code, Some(0), "{judged}");
    assert_eq!(judged["fixtures"][0]["median_pct"], 2.0);
    assert_eq!(judged["fixtures"][0]["interval_pct"], json!([2.0, 2.0]));
    assert_eq!(judged["drain"]["median_ms"], 10.0);
    assert_eq!(judged["gate"]["verdict"], "pass");

    // A median past 2% fails, naming the fixture.
    let slow: Vec<(f64, f64)> = CONCURRENT
        .iter()
        .map(|(off, spans)| (*off, spans + off * 0.025))
        .collect();
    let (code, judged) = judge(&machine, &build(all(&slow, &DENSE, &STORE), &DRAIN, "full"));
    assert_eq!(code, Some(3), "{judged}");
    assert_eq!(judged["gate"]["verdict"], "fail");
    assert_eq!(judged["fixtures"][0]["passed"], false);
    assert!(
        judged["gate"]["reasons"][0]
            .as_str()
            .unwrap()
            .starts_with("telemetry-bench-concurrent: median +"),
        "{judged}"
    );

    // A median within 2% whose interval reaches past 3% fails: eleven pairs 1.5% over and nine
    // 6% over.
    let spread: Vec<(f64, f64)> = (0..20)
        .map(|index| (1000.0, if index < 11 { 1015.0 } else { 1060.0 }))
        .collect();
    let (code, judged) = judge(
        &machine,
        &build(all(&CONCURRENT, &spread, &STORE), &DRAIN, "full"),
    );
    assert_eq!(code, Some(3), "{judged}");
    let dense = &judged["fixtures"][1];
    assert_eq!(dense["median_pct"], 1.5, "{judged}");
    assert!(dense["interval_pct"][1].as_f64().unwrap() > 3.0, "{judged}");
    assert_eq!(dense["passed"], false);
    assert_eq!(judged["gate"]["verdict"], "fail");

    // A drain latency 12 ms slower at `spans` fails the gate though every overhead passes.
    let late: Vec<(f64, f64)> = DRAIN.iter().map(|(off, _)| (*off, off + 12.0)).collect();
    let (code, judged) = judge(
        &machine,
        &build(all(&CONCURRENT, &DENSE, &STORE), &late, "full"),
    );
    assert_eq!(code, Some(3), "{judged}");
    assert_eq!(judged["drain"]["passed"], false);
    assert!(
        judged["fixtures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|fixture| fixture["passed"] == true)
    );
    assert_eq!(judged["gate"]["verdict"], "fail");

    // A negative physical drain (the clocks' order violated) is kept as measured, never
    // clamped or dropped, and leaves the gate unjudged; the signed pair difference stays signed.
    let mut disordered = DRAIN.to_vec();
    disordered[0] = (-0.126, 0.5);
    let (code, judged) = judge(
        &machine,
        &build(all(&CONCURRENT, &DENSE, &STORE), &disordered, "full"),
    );
    assert_eq!(code, Some(0), "{judged}");
    assert_eq!(judged["gate"]["verdict"], "not_judged", "{judged}");
    assert_eq!(judged["drain"]["pairs"][0]["off_ms"], -0.126, "{judged}");
    assert_eq!(
        judged["drain"]["pairs"][0]["difference_ms"], 0.626,
        "{judged}"
    );
    assert_eq!(
        judged["gate"]["reasons"][0],
        "drain latency: 1 negative physical duration, kept as measured and not judged"
    );

    // Fewer than 20 pairs, the smoke scale or a missing fixture is never judged, even when a
    // figure is past its bound: the exit is 0 and the reasons say why.
    for (document, why) in [
        (
            build(
                all(&CONCURRENT[..19], &DENSE[..19], &STORE[..19]),
                &DRAIN,
                "full",
            ),
            "19 pairs, fewer than 20",
        ),
        (
            build(all(&slow, &DENSE, &STORE), &DRAIN, "smoke"),
            "scale `smoke`, not `full`",
        ),
        (
            build(
                vec![
                    ("telemetry-bench-concurrent", CONCURRENT.to_vec()),
                    ("telemetry-bench-dense", DENSE.to_vec()),
                ],
                &DRAIN,
                "full",
            ),
            "2 of the 3 fixtures measured",
        ),
    ] {
        let (code, judged) = judge(&machine, &document);
        assert_eq!(code, Some(0), "{judged}");
        assert_eq!(judged["gate"]["verdict"], "not_judged", "{judged}");
        assert!(
            judged["gate"]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| reason == why),
            "{why}: {judged}"
        );
        schemas::valid(&validator, &judged);
    }

    // The bounds are the protocol's: a document that names looser ones is refused, never judged.
    let mut looser = build(all(&slow, &DENSE, &STORE), &DRAIN, "full");
    looser["protocol"]["median_bound_pct"] = json!(5.0);
    assert_eq!(judge(&machine, &looser).0, Some(1));
    let mut looser = build(all(&CONCURRENT, &DENSE, &STORE), &late, "full");
    looser["drain"]["bound_ms"] = json!(20.0);
    assert_eq!(judge(&machine, &looser).0, Some(1));
    // A drain read between other boundaries (the superseded file timestamps) is refused.
    let mut timestamps = build(all(&CONCURRENT, &DENSE, &STORE), &DRAIN, "full");
    timestamps["drain"]["clock"] = json!("filesystem");
    assert_eq!(judge(&machine, &timestamps).0, Some(1));

    // A document of another shape, the superseded `@1` included, is refused, never judged.
    let mut foreign = build(all(&CONCURRENT, &DENSE, &STORE), &DRAIN, "full");
    foreign["schema"] = json!("af/telemetry-overhead@1");
    assert_eq!(judge(&machine, &foreign).0, Some(1));
    assert!(!validator.is_valid(&foreign));
}

/// Every file below `root`, relative, with its bytes.
fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                out.push((name, std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// Fact queries retain committed WAL rows and never create or alter measured source files,
/// including after the final af connection removes its sidecars.
#[test]
fn corpus_fact_reader_preserves_source_and_reads_committed_wal_rows() {
    let machine = Machine::new();
    let probe = machine.root.join("work/facts.py");
    std::fs::write(
        &probe,
        r#"import fcntl, importlib.util, pathlib, sqlite3, sys
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location('corpus', sys.argv[1])
corpus = importlib.util.module_from_spec(spec)
spec.loader.exec_module(corpus)
root = pathlib.Path(sys.argv[2])
versioned = root / 'v1'
versioned.mkdir(parents=True)
lock_path = versioned / 'index.lock'
lock_path.touch()
database = versioned / 'index.sqlite'
writer = sqlite3.connect(database)
writer.execute('PRAGMA journal_mode=WAL')
writer.execute('CREATE TABLE facts (value INTEGER)')
writer.commit()
writer.execute('PRAGMA wal_checkpoint(TRUNCATE)')
writer.execute('INSERT INTO facts VALUES (42)')
writer.commit()
assert (versioned / 'index.sqlite-wal').stat().st_size > 0
def source():
    return {p.name: p.read_bytes() for p in versioned.iterdir()}
before = source()
with corpus.fact_index(root) as reader:
    assert reader.execute('SELECT value FROM facts').fetchall() == [(42,)]
    try:
        reader.execute('INSERT INTO facts VALUES (99)')
    except sqlite3.OperationalError:
        pass
    else:
        raise AssertionError('fact queries must be read-only')
assert source() == before, 'reader changed measured database, WAL, SHM or lock'
writer.execute('PRAGMA wal_checkpoint(TRUNCATE)')
writer.close()
for suffix in ('-wal', '-shm'):
    (versioned / ('index.sqlite' + suffix)).unlink(missing_ok=True)
# This is the native failing lifecycle: WAL-mode header, no WAL or SHM after af exits.
before = source()
with corpus.fact_index(root) as reader:
    assert reader.execute('SELECT value FROM facts').fetchall() == [(42,)]
assert source() == before, 'reader recreated sidecars in the measured index'
with lock_path.open('rb') as lock:
    fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
    try:
        with corpus.fact_index(root):
            raise AssertionError('copied an index held by another connection')
    except corpus.CorpusError as error:
        assert 'index is in use' in str(error), str(error)
database.write_bytes(b'not a database')
before = source()
try:
    with corpus.fact_index(root) as reader:
        reader.execute('SELECT value FROM facts').fetchall()
except corpus.CorpusError as error:
    diagnostic = str(error)
    for text in ('reading corpus facts', 'SQLite ', 'code=', 'name=',
                 'index.sqlite:', 'index.sqlite-wal:', 'index.sqlite-shm:'):
        assert text in diagnostic, diagnostic
else:
    raise AssertionError('malformed database admitted')
assert source() == before
"#,
    )
    .unwrap();
    let corpus = machine.root.join("work/corpus");
    let output = machine.script(
        probe.to_str().unwrap(),
        &[
            workspace()
                .join("scripts/telemetry-corpus.py")
                .to_str()
                .unwrap(),
            corpus.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", text(&output));
}

/// Design §12: `telemetry-corpus-10k` is generated deterministically from a seed. Two
/// generations from one seed are byte-identical at a small scale, however many processes write
/// them, and another seed differs; the generator writes only into an empty directory outside af's
/// state root; af reads every segment it wrote, and the three measurements on it validate
/// against `af/telemetry-read-latency@2`.
#[test]
fn telemetry_corpus_is_deterministic() {
    let machine = Machine::new();
    let generate = |out: &Path, seed: &str, jobs: &str| {
        machine.script(
            "telemetry-corpus.py",
            &[
                "generate",
                "--out",
                out.to_str().unwrap(),
                "--seed",
                seed,
                "--runs",
                "4",
                "--jobs",
                jobs,
            ],
        )
    };
    let (first, second, other) = (
        machine.root.join("work/first"),
        machine.root.join("work/second"),
        machine.root.join("work/other"),
    );
    let output = generate(&first, "7", "3");
    assert!(output.status.success(), "{}", text(&output));
    let summary = document(&output);
    assert_eq!(summary["executions"], 8);
    assert!(generate(&second, "7", "1").status.success());
    assert!(generate(&other, "8", "2").status.success());
    let (first_tree, second_tree) = (tree(&first), tree(&second));
    assert!(first_tree.len() > 80, "{}", first_tree.len());
    assert!(
        first_tree == second_tree,
        "two generations from one seed differ"
    );
    assert!(tree(&other) != first_tree, "another seed is another corpus");
    // The byte target holds at any scale: 2 GiB of segments per 10,000 runs, within 5%.
    let target = (2_u64 << 30) * 4 / 10_000;
    let segment_bytes = summary["segment_bytes"].as_u64().unwrap();
    assert!(
        segment_bytes.abs_diff(target) * 20 <= target,
        "{segment_bytes} against {target}"
    );

    // Never into a directory that holds anything, nor into af's state root.
    let refused = generate(&first, "7", "1");
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("is not empty"));
    let inside = machine.root.join("state/af/corpus");
    let refused = generate(&inside, "7", "1");
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(!inside.exists(), "nothing written into the state root");

    // af reads all of it: the three reads, measured warm, validate.
    let output = machine.script(
        "telemetry-corpus.py",
        &[
            "measure",
            "--dir",
            first.to_str().unwrap(),
            "--af",
            crate::common::af_binary().to_str().unwrap(),
            "--repeat",
            "1",
            "--json",
        ],
    );
    assert!(
        matches!(output.status.code(), Some(0) | Some(3)),
        "{}",
        text(&output)
    );
    let measured = document(&output);
    let validator = schemas::validator("telemetry-read-latency-v2.json");
    schemas::valid(&validator, &measured);
    every_property_required(&schema_document("telemetry-read-latency-v2.json"));
    let corpus = &measured["corpus"];
    for (field, expected) in [
        ("runs", 4),
        ("executions", 8),
        ("segments", 8),
        ("spans", 800),
        ("events", 1600),
        ("blobs", 80),
        ("blob_files", 80),
        ("shared_blobs", 20),
        ("blob_occurrences", 100),
        ("content_indexed", 80),
    ] {
        assert_eq!(corpus[field], expected, "{field}: {corpus}");
    }
    assert_eq!(corpus["name"], "telemetry-corpus-4");
    assert_eq!(corpus["seed"], 7);
    // Read from the index the reads built: its `content_fts` indexed the corpus's text blobs.
    assert_eq!(corpus["content_index"], true, "{corpus}");
    assert_eq!(corpus["segment_bytes"], segment_bytes);
    let names: Vec<&str> = measured["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["fresh_status", "unchanged_status", "show"]);
    for entry in measured["measurements"].as_array().unwrap() {
        assert!(
            entry["warm"]["index_bytes"].as_u64().unwrap() > 0,
            "{entry}"
        );
    }
    refuses_unnamed(
        &validator,
        &measured,
        &[
            "",
            "/af",
            "/machine",
            "/corpus",
            "/cold",
            "/measurements/0",
            "/measurements/0/warm",
        ],
    );
}

/// One recorded run of the invocation-cost protocol.
fn invocation_run(wall_ms: f64, peak_rss_bytes: u64, stdout_bytes: u64) -> Value {
    json!({"wall_ms": wall_ms, "exit_code": 0, "peak_rss_bytes": peak_rss_bytes, "segments": 0,
           "drain_ms": null, "stdout_bytes": stdout_bytes})
}

/// An `af/telemetry-invocation-cost@3` document over every case at full scale, 20 pairs each,
/// whose `stream-json` runs at `off` cost `wall` more than `json` and `rss` more bytes.
fn invocation_document(wall: f64, rss: u64) -> Value {
    let mut cases = Vec::new();
    for fixture in [
        "telemetry-bench-invocation-one",
        "telemetry-bench-invocation-four",
    ] {
        for size in [1u64 << 20, 16 << 20, 64 << 20] {
            let level = |extra_wall: f64, extra_rss: u64| {
                let pairs: Vec<Value> = (0..20)
                    .map(|index| {
                        let base = 1000.0 + f64::from(index);
                        json!({"order": ["json", "stream-json"],
                               "json": invocation_run(base, 100 << 20, 600),
                               "stream-json": invocation_run(
                                   base * (1.0 + extra_wall), (100 << 20) + extra_rss, size + 600)})
                    })
                    .collect();
                json!({"pairs": pairs})
            };
            cases.push(json!({"name": format!("{fixture} {} MiB", size >> 20),
                              "fixture": fixture, "attempts": 1, "tool_output_bytes": size,
                              "levels": {"off": level(wall, rss), "spans": level(0.0, 0)},
                              "accounting": {"phase": "finished", "chargeable_tokens": "24",
                                             "attempts": 3, "usage": []}}));
        }
    }
    json!({"schema": "af/telemetry-invocation-cost@3",
           "af": {"path": "af", "version": "af 0.14.0-rc.1"},
           "fixture_contract": {"name": "native-task-review@1", "release": "0.14.0-rc.1",
                                "check_receipt": "af/TaskCheckReceipt@2", "fixtures": []},
           "drain": {"boundary": "harness_last_write_to_command_exit",
                     "clock": "CLOCK_MONOTONIC"},
           "machine": {"os": "test", "arch": "test", "cpus": 1, "load1": null},
           "protocol": {"pairs": 20, "scale": "full", "seed": 1, "resamples": 10000,
                        "wall_bound_pct": 2.0, "rss_slack_bytes": 16 << 20},
           "cases": cases})
}

/// Design §12 and §15 P6, the invocation-cost gate: the measurement runs on the invocation
/// fixtures (a one-pair smoke through the real binary, every case at smoke scale, the
/// accounting the same under both shapes and at both levels, `not_judged`), its document matches
/// `af/telemetry-invocation-cost@3`, `--judge` recomputes exactly what it printed, and the rule —
/// at `off`, median wall within 2% of `json` and median peak RSS at most the stream's bytes plus
/// 16 MiB above it — passes a cheap stream (one invocation shape) and fails a costly one (the
/// fallback's two shapes), on recorded distributions.
#[test]
fn telemetry_stream_json_cost_gate() {
    let machine = Machine::new();
    let work = machine.root.join("work/invocation");
    let output = machine.script(
        "telemetry-invocation-cost.py",
        &[
            "--af",
            crate::common::af_binary().to_str().unwrap(),
            "--pairs",
            "1",
            "--scale",
            "smoke",
            "--work",
            work.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let measured = document(&output);
    let validator = schemas::validator("telemetry-invocation-cost-v3.json");
    schemas::valid(&validator, &measured);
    every_property_required(&schema_document("telemetry-invocation-cost-v3.json"));
    let cases = measured["cases"].as_array().unwrap();
    assert_eq!(
        cases.len(),
        2,
        "both fixtures at the smoke size: {measured}"
    );
    for case in cases {
        assert_eq!(case["accounting"]["phase"], "finished", "{case}");
        for level in ["off", "spans"] {
            let pair = &case["levels"][level]["pairs"][0];
            let stream = pair["stream-json"]["stdout_bytes"].as_u64().unwrap();
            let json = pair["json"]["stdout_bytes"].as_u64().unwrap();
            assert!(
                stream > json + (64 << 10),
                "the stream carries the tool output: {pair}"
            );
            let segments = pair["json"]["segments"].as_u64().unwrap();
            assert_eq!(segments == 0, level == "off", "{pair}");
        }
    }
    // The one-Attempt runs' drains are ordered readings of CLOCK_MONOTONIC: never negative.
    assert_eq!(measured["drain"]["clock"], "CLOCK_MONOTONIC");
    assert_eq!(measured["fixture_contract"]["name"], "native-task-review@1");
    for level in ["off", "spans"] {
        let pair = &cases[0]["levels"][level]["pairs"][0];
        for shape in ["json", "stream-json"] {
            assert!(pair[shape]["drain_ms"].as_f64().unwrap() >= 0.0, "{pair}");
        }
    }
    assert_eq!(measured["gate"]["verdict"], "not_judged", "{measured}");
    assert_eq!(measured["decision"], "not_judged");
    let recorded = machine.root.join("work/invocation-smoke.json");
    std::fs::write(&recorded, serde_json::to_vec(&measured).unwrap()).unwrap();
    let judged = machine.script(
        "telemetry-invocation-cost.py",
        &["--judge", recorded.to_str().unwrap(), "--json"],
    );
    assert_eq!(judged.status.code(), Some(0), "{}", text(&judged));
    assert_eq!(document(&judged), measured);
    refuses_unnamed(
        &validator,
        &measured,
        &[
            "",
            "/fixture_contract",
            "/drain",
            "/protocol",
            "/cases/0",
            "/cases/0/levels",
            "/cases/0/levels/off",
            "/cases/0/levels/off/pairs/0",
            "/cases/0/levels/off/pairs/0/json",
            "/gate",
        ],
    );
    // The rule, on recorded distributions.
    for (wall, rss, verdict, decision, code) in [
        (0.01, 1 << 20, "pass", "one_shape", Some(0)),
        (0.05, 1 << 20, "fail", "two_shapes", Some(3)),
        (0.0, 200 << 20, "fail", "two_shapes", Some(3)),
    ] {
        let path = machine.root.join(format!("work/rule-{verdict}-{rss}.json"));
        std::fs::write(&path, invocation_document(wall, rss).to_string()).unwrap();
        let judged = machine.script(
            "telemetry-invocation-cost.py",
            &["--judge", path.to_str().unwrap(), "--json"],
        );
        assert_eq!(judged.status.code(), code, "{}", text(&judged));
        let judged = document(&judged);
        schemas::valid(&validator, &judged);
        assert_eq!(judged["gate"]["verdict"], verdict, "{judged}");
        assert_eq!(judged["decision"], decision);
    }
    // A negative physical drain of one run is kept as measured and leaves a passing rule unjudged.
    let mut disordered = invocation_document(0.01, 1 << 20);
    disordered["cases"][0]["levels"]["off"]["pairs"][0]["json"]["drain_ms"] = json!(-0.589);
    disordered["cases"][0]["levels"]["off"]["pairs"][0]["stream-json"]["drain_ms"] = json!(1.0);
    let path = machine.root.join("work/rule-negative-drain.json");
    std::fs::write(&path, disordered.to_string()).unwrap();
    let judged = machine.script(
        "telemetry-invocation-cost.py",
        &["--judge", path.to_str().unwrap(), "--json"],
    );
    assert_eq!(judged.status.code(), Some(0), "{}", text(&judged));
    let judged = document(&judged);
    assert_eq!(judged["gate"]["verdict"], "not_judged", "{judged}");
    assert_eq!(
        judged["cases"][0]["levels"]["off"]["pairs"][0]["json"]["drain_ms"],
        -0.589
    );
    assert_eq!(
        judged["gate"]["reasons"][0],
        "drain latency: 1 negative physical duration, kept as measured and not judged"
    );
}

/// Exercise the final AF process, including SQLite sidecars, rather than merely checking
/// an intermediate Python environment dictionary. The libc tripwire's OS account is private
/// external test state; opening anything there kills the actual final child with exit 94.
#[test]
#[cfg(target_os = "linux")]
fn telemetry_final_child_cannot_open_external_account_authority() {
    assert_external_account_authority_isolated(&["tmp", "split-tmp"], true);
}

#[test]
#[cfg(target_os = "linux")]
fn telemetry_final_child_cannot_open_external_account_authority_extra_paths() {
    assert_external_account_authority_isolated(&["home", "var", "usr-local"], false);
}

#[cfg(target_os = "linux")]
fn assert_external_account_authority_isolated(families: &[&str], check_wrappers: bool) {
    use af_store::{Cas, EventStore};
    use std::os::unix::fs::PermissionsExt;
    let machine = Machine::new();
    let resolver = crate::common::account_resolver(&machine.root);
    let external = machine.root.join("external-account");
    let identity =
        af_store::content_id(&json!({"domain":"af/wake-machine-session-store/1"})).unwrap();
    let authority = external
        .join(".local/state/af/task/local")
        .join(identity.strip_prefix("sha256:").unwrap());
    af_store::local_fs::create_private_dir_all(&authority).unwrap();
    std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o700)).unwrap();
    Cas::open(authority.join("cas")).unwrap();
    EventStore::open(authority.join("events.sqlite"))
        .unwrap()
        .admit_wake_incarnation()
        .unwrap();
    let snapshot = || {
        let mut files: Vec<_> = std::fs::read_dir(&authority)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (
                    path.file_name().unwrap().to_owned(),
                    if path.is_file() {
                        std::fs::read(path).unwrap()
                    } else {
                        Vec::new()
                    },
                )
            })
            .collect();
        files.sort();
        files
    };
    let before = snapshot();
    // Calibrate the final-child tripwire against the actual production OS-account lookup.
    let refused = crate::common::af()
        .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
        .env("LD_PRELOAD", &resolver)
        .env("WAKE_FIXTURE_ACCOUNT_MODE", "home")
        .env("WAKE_FIXTURE_ACCOUNT_HOME", &external)
        .env("WAKE_FIXTURE_FORBID_OPEN", &external)
        .args(["storage", "--json"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(94), "{}", text(&refused));
    if check_wrappers {
        let program = r#"
import importlib.util, pathlib, subprocess, sys
sys.dont_write_bytecode = True
root, af, work = pathlib.Path(sys.argv[1]), sys.argv[2], pathlib.Path(sys.argv[3])
for name in ('telemetry-overhead.py', 'telemetry-invocation-cost.py', 'telemetry-corpus.py'):
    spec = importlib.util.spec_from_file_location('measurement', root / 'scripts' / name)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    if name == 'telemetry-invocation-cost.py':
        module = module.overhead
    env = module.private_env(work) if name == 'telemetry-corpus.py' else module.private_env(work, 'off')
    child = subprocess.run([af, 'storage', '--json'], env=env, capture_output=True)
    assert child.returncode == 0, (name, child.returncode, child.stderr)
    assert b'"schema"' in child.stdout, child.stdout
"#;
        let output = Command::new("python3")
            .args(["-I", "-c", program])
            .arg(workspace())
            .arg(crate::common::af_binary())
            .arg(machine.root.join("work"))
            .current_dir(machine.root.join("home"))
            .env("HOME", machine.root.join("home"))
            .env("AF_TEST_WAKE_ACCOUNT_HOME", machine.root.join("home"))
            .env("LD_PRELOAD", &resolver)
            .env("WAKE_FIXTURE_ACCOUNT_MODE", "home")
            .env("WAKE_FIXTURE_ACCOUNT_HOME", &external)
            .env("WAKE_FIXTURE_FORBID_OPEN", &external)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        // Release-shaped execution: remove the debug override, use the real libc NSS
        // resolver inside the namespace and retain the external-account open tripwire.
        let private_os_home = machine.root.join("os-account");
        af_store::local_fs::create_private_dir_all(&private_os_home).unwrap();
        let private_authority = private_os_home
            .join(".local/state/af/task/local")
            .join(identity.strip_prefix("sha256:").unwrap());
        af_store::local_fs::create_private_dir_all(&private_authority).unwrap();
        Cas::open(private_authority.join("cas")).unwrap();
        EventStore::open(private_authority.join("events.sqlite"))
            .unwrap()
            .admit_wake_incarnation()
            .unwrap();
        let isolated = Command::new("python3")
            .args(["-I", "-B"])
            .arg(workspace().join("scripts/performance/perflab/account_isolation.py"))
            .arg(&private_os_home)
            .arg(crate::common::af_binary())
            .args(["storage", "--json"])
            .current_dir(machine.root.join("home"))
            .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
            .env("HOME", machine.root.join("home"))
            .env("XDG_STATE_HOME", machine.root.join("state"))
            .env("XDG_CONFIG_HOME", machine.root.join("config"))
            .env("XDG_DATA_HOME", machine.root.join("data"))
            .env("XDG_CACHE_HOME", machine.root.join("cache"))
            .env("LD_PRELOAD", &resolver)
            .env("WAKE_FIXTURE_ACCOUNT_MODE", "passthrough")
            .env("WAKE_FIXTURE_FORBID_OPEN", &external)
            .output()
            .unwrap();
        assert!(isolated.status.success(), "{}", text(&isolated));
        assert!(
            String::from_utf8_lossy(&isolated.stdout).contains(private_authority.to_str().unwrap()),
            "the actual private OS-account authority must remain inventoried: {}",
            text(&isolated)
        );
    }
    // Required e2e coverage, rather than author-only release-smoke commands. Exercise
    // actual AF inventory, provider selection and Task planning under both path families,
    // including search-only foreign ancestry and enough siblings to overflow old argv.
    for &family in families {
        for case in ["ordinary", "search-only", "populated"] {
            let home = machine.root.join(family).join(case).join("os-account");
            let authority = home
                .join(".local/state/af/task/local")
                .join(identity.strip_prefix("sha256:").unwrap());
            af_store::local_fs::create_private_dir_all(&authority).unwrap();
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
            Cas::open(authority.join("cas")).unwrap();
            EventStore::open(authority.join("events.sqlite"))
                .unwrap()
                .admit_wake_incarnation()
                .unwrap();
        }
    }
    // Keep writable measurement work with the isolated test home, outside the sealed source
    // and any reusable Cargo target.
    let work_home = crate::common::private_home_env()
        .into_iter()
        .find(|(name, _)| *name == "HOME")
        .unwrap()
        .1;
    let work = tempfile::Builder::new()
        .prefix("namespace-work-")
        .tempdir_in(work_home)
        .unwrap();
    // The helper prepares each launch outside its one user namespace. It composes
    // aliases/split filesystems there and maps even a root caller to non-root AF.
    std::thread::scope(|scope| {
        for &family in families {
            let root = &machine.root;
            let resolver = &resolver;
            let family_work = work.path().join(family);
            std::fs::create_dir(&family_work).unwrap();
            scope.spawn(move || {
                let native = Command::new("python3")
                    .args(["-I", "-B"])
                    .arg(workspace().join("scripts/performance/tests/account_namespace_smoke.py"))
                    .arg(root)
                    .arg(crate::common::af_binary())
                    .arg(resolver)
                    .arg(family)
                    .arg(family_work)
                    .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
                    .output()
                    .unwrap();
                assert!(native.status.success(), "{}", text(&native));
                assert_eq!(
                    String::from_utf8_lossy(&native.stdout)
                        .matches(
                            "non-root namespace: inventory, native Provider refusal and ready Task:"
                        )
                        .count(),
                    3,
                    "{}",
                    text(&native)
                );
            });
        }
    });
    assert_eq!(
        snapshot(),
        before,
        "external database/key/WAL/SHM must be unchanged"
    );
}
