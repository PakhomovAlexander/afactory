use crate::common::{af, err, out, sha256_hex};
use crate::schemas::{valid, validator};
use serde_json::Value;

const QUICKSTART: &str = include_str!("../../../afl-lang/tests/fixtures/quickstart.afl");
const MISSING: &str = include_str!("../../../afl-ir/tests/fixtures/missing-authorized-choices.afl");

#[test]
fn generated_reference_lists_the_offline_commands_and_their_effects() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let help = |args: &[&str]| {
        let output = af().current_dir(dir.path()).args(args).output().unwrap();
        serde_json::from_str::<Value>(&success(output)).unwrap()
    };
    let document = help(&["help", "lang", "--json"]);
    assert_eq!(document, help(&["help", "--json", "lang"]));
    valid(&validator("command-catalog-v1.json"), &document);
    assert_eq!(document["scope"], "af lang");

    let expected = [
        ("af lang", None),
        (
            "af lang init",
            Some(json!([{"state": "files", "when": null}])),
        ),
        ("af lang pkg", None),
        (
            "af lang pkg lock",
            Some(json!([{"state": "files", "when": null}])),
        ),
        ("af lang validate", Some(json!([]))),
        ("af lang check", Some(json!([]))),
        ("af lang compile", Some(json!([]))),
    ];
    let commands = document["commands"].as_array().unwrap();
    assert_eq!(commands.len(), expected.len());
    for (command, (name, writes)) in commands.iter().zip(expected) {
        assert_eq!(command["command"], name);
        assert_eq!(command["runnable"], writes.is_some());
        let effects = writes.map_or(
            Value::Null,
            |writes| json!({"tokens": "free", "charges_when": null, "writes": writes, "human": []}),
        );
        assert_eq!(command["effects"], effects, "{name}");
    }
}

#[test]
fn check_and_compile_quickstart_are_offline() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("quick.afl");
    std::fs::write(&file, QUICKSTART).unwrap();
    // AF state and data paths are writable but initially absent. A pinned
    // release selector would fail if these commands entered self-management.
    let state = dir.path().join("state");
    let data = dir.path().join("data");
    let run = |args: &[&str]| {
        af().current_dir(dir.path())
            .env("AF_VERSION", "unavailable")
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .args(args)
            .output()
            .unwrap()
    };
    let check = run(&["lang", "check", "--json", "quick.afl"]);
    assert!(check.status.success(), "{}", err(&check));
    let reordered = run(&["lang", "check", "quick.afl", "--json"]);
    assert!(reordered.status.success(), "{}", err(&reordered));
    assert_eq!(check.stdout, reordered.stdout);
    let check: Value = serde_json::from_str(&out(&check)).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &check);
    assert_eq!(check["schema"], "afl/diagnostics@1");
    assert_eq!(check["error_count"], 0);
    let compile = run(&["lang", "compile", "quick.afl", "--opt=none", "--json"]);
    assert!(compile.status.success(), "{}", err(&compile));
    let default_output = run(&["lang", "compile", "--opt=none", "quick.afl"]);
    assert!(default_output.status.success(), "{}", err(&default_output));
    assert_eq!(compile.stdout, default_output.stdout);
    let compile: Value = serde_json::from_str(&out(&compile)).unwrap();
    valid(&validator("afl-ir-v1.json"), &compile["ir"]);
    valid(&validator("afl-sourcemap-v1.json"), &compile["source_map"]);
    assert_eq!(compile["ir"]["schema"], "afl/ir@1");
    assert_eq!(
        compile["source_map"]["source_digest"],
        check["source_digest"]
    );
    assert_eq!(compile["source_map"]["schema"], "afl/sourcemap@1");
    assert_eq!(
        compile["ir"]["ir_digest"],
        compile["source_map"]["ir_digest"]
    );
    assert!(!state.exists());
    assert!(!data.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn check_and_compile_report_the_same_static_diagnostic_and_exit() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tag.afl");
    std::fs::write(&file, MISSING).unwrap();
    let run = |verb| {
        af().args(["lang", verb, "--json"])
            .arg(&file)
            .output()
            .unwrap()
    };
    let check = run("check");
    let compile = run("compile");
    assert_eq!(check.status.code(), Some(1));
    assert_eq!(compile.status.code(), Some(1));
    assert_eq!(out(&check), out(&compile));
    let check: Value = serde_json::from_str(&out(&check)).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &check);
    assert_eq!(check["diagnostics"][0]["code"], "E0506");
}

fn lang(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    af().current_dir(dir)
        .arg("lang")
        .args(args)
        .output()
        .unwrap()
}

fn success(output: std::process::Output) -> String {
    assert!(output.status.success(), "{}", err(&output));
    out(&output)
}

fn refuses(output: std::process::Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{}", out(&output));
    assert!(err(&output).contains(message), "{}", err(&output));
}

#[test]
fn init_preserves_occupied_directory_and_lock_reproduces_offline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("notes.txt"), "keep me").unwrap();
    let init = [
        "init",
        "--json",
        "quick.afl",
        "--from",
        "@af/review/quick_pr_check",
    ];
    let reply: Value = serde_json::from_str(&success(lang(root, &init))).unwrap();
    assert_eq!(
        reply["files"],
        serde_json::json!([
            "quick.afl",
            "./quick.afl.sim.json",
            "./afl.env.example.toml",
            "./afl-policy.example.toml",
            "./afl-trust.example.toml",
            "./afl.lock"
        ])
    );
    assert_eq!(
        std::fs::read_to_string(root.join("quick.afl")).unwrap(),
        QUICKSTART
    );
    success(lang(root, &["validate", "--opt=none", "quick.afl"]));
    let suite: Value =
        serde_json::from_slice(&std::fs::read(root.join("quick.afl.sim.json")).unwrap()).unwrap();
    valid(&validator("afl-sim-suite-v1.json"), &suite);
    let lock = root.join("afl.lock");
    let original = std::fs::read(&lock).unwrap();
    let document: Value = serde_json::from_slice(&original).unwrap();
    let schema = validator("afl-lock-v1.json");
    valid(&schema, &document);
    let selectors = document["closure"]["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["selector"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        selectors,
        [
            "@af/git@1",
            "@af/github@2",
            "@af/review@1",
            "@std/agent@1",
            "@std/exec@1",
            "@std/notify@1",
            "@std/types@1",
        ]
    );

    let copy = tempfile::tempdir().unwrap();
    std::fs::write(copy.path().join("elsewhere.afl"), QUICKSTART).unwrap();
    let reply: Value = serde_json::from_str(&success(lang(
        copy.path(),
        &["pkg", "lock", "--json", "elsewhere.afl"],
    )))
    .unwrap();
    assert_eq!(
        reply,
        serde_json::json!({"lock": "./afl.lock", "closure_digest": document["closure_digest"]})
    );
    assert_eq!(
        std::fs::read(copy.path().join("afl.lock")).unwrap(),
        original
    );
    let digest = document["closure_digest"].as_str().unwrap().to_owned();
    assert!(
        afl_ir::package::load(
            &root.join("quick.afl"),
            afl_ir::package::LockMode::Pinned(&digest)
        )
        .is_ok()
    );

    let mut tampered = document;
    tampered["unexpected"] = true.into();
    assert!(!schema.is_valid(&tampered));
    std::fs::write(&lock, serde_json::to_vec(&tampered).unwrap()).unwrap();
    refuses(lang(root, &["check", "quick.afl"]), 3, "invalid afl.lock");
    success(lang(root, &["pkg", "lock", "quick.afl"]));
    assert_eq!(std::fs::read(&lock).unwrap(), original);
    std::fs::remove_file(&lock).unwrap();
    assert!(
        afl_ir::package::load(
            &root.join("quick.afl"),
            afl_ir::package::LockMode::Pinned(&digest)
        )
        .is_err()
    );
    std::fs::write(&lock, original).unwrap();

    refuses(
        lang(
            root,
            &["init", "other.afl", "--from", "@af/review/quick_pr_check"],
        ),
        1,
        "destination already exists",
    );
    assert!(!root.join("other.afl").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("notes.txt")).unwrap(),
        "keep me"
    );
    refuses(
        lang(
            root,
            &["check", "quick.afl", "--trust", "afl-trust.example.toml"],
        ),
        3,
        "machine admission policy",
    );

    for (file, schema) in [
        ("afl-policy.example.toml", "afl-policy-v9.json"),
        ("afl.env.example.toml", "afl-env-v1.json"),
    ] {
        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(root.join(file)).unwrap()).unwrap();
        valid(&validator(schema), &serde_json::to_value(parsed).unwrap());
    }
    success(lang(
        root,
        &[
            "check",
            "--env",
            "afl.env.example.toml",
            "quick.afl",
            "--policy",
            "afl-policy.example.toml",
        ],
    ));
}

#[test]
fn package_closure_is_anchored_and_refuses_missing_changed_or_linked_inputs() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("workflow");
    let package = workspace.join("pkg");
    let child = package.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let with_import = format!(
        "afl 1\nimport \"./pkg/package.toml\" as sample\n{}",
        &QUICKSTART[6..]
    );
    std::fs::write(workspace.join("quick.afl"), &with_import).unwrap();
    let bytes = b"fixture artifact";
    let hex = sha256_hex(bytes);
    let manifest = format!(
        r#"
schema = "afl-package/1"
package = "@ext/example@1"
imports = ["./child/package.toml"]

[[targets]]
kind = "rust"
os = "linux"
arch = "aarch64"
libc = "gnu"
bin_cas_sha256 = "sha256:{hex}"
native_deps_cas = []
"#
    );
    let manifest_path = package.join("package.toml");
    std::fs::write(&manifest_path, &manifest).unwrap();
    let child_path = child.join("package.toml");
    let child_manifest = "schema = \"afl-package/1\"\npackage = \"@ext/child@2\"\n";
    std::fs::write(&child_path, child_manifest).unwrap();
    let cas = package.join("cas");
    std::fs::create_dir(&cas).unwrap();
    let artifact = cas.join(&hex);
    std::fs::write(&artifact, bytes).unwrap();

    let check = || lang(root, &["check", "workflow/quick.afl"]);
    let lock = || lang(root, &["pkg", "lock", "workflow/quick.afl"]);
    refuses(check(), 3, "cannot read afl.lock");
    success(lock());
    success(check());
    let lock_path = workspace.join("afl.lock");
    let original = std::fs::read(&lock_path).unwrap();
    let document: Value = serde_json::from_slice(&original).unwrap();
    valid(&validator("afl-lock-v1.json"), &document);
    let descriptor: toml::Value = toml::from_str(&manifest).unwrap();
    valid(
        &validator("afl-package-v1.json"),
        &serde_json::to_value(descriptor).unwrap(),
    );
    assert_eq!(
        document["closure"]["imports"]["./pkg/package.toml"],
        "@ext/example@1"
    );
    let digest = document["closure_digest"].as_str().unwrap().to_owned();
    let source_path = workspace.join("quick.afl");

    std::fs::write(&source_path, format!("{with_import}\n")).unwrap();
    refuses(check(), 3, "does not match the resolved closure");
    std::fs::write(&source_path, &with_import).unwrap();

    std::fs::write(&child_path, format!("{child_manifest}# changed\n")).unwrap();
    refuses(check(), 3, "does not match the resolved closure");
    success(lock());
    success(check());
    assert!(
        afl_ir::package::load(&source_path, afl_ir::package::LockMode::Pinned(&digest)).is_err()
    );
    std::fs::write(&child_path, child_manifest).unwrap();
    std::fs::write(&lock_path, original).unwrap();

    let moved = workspace.join("moved");
    std::fs::rename(&package, &moved).unwrap();
    refuses(check(), 3, "cannot read package");
    symlink(&moved, &package).unwrap();
    refuses(check(), 3, "cannot read package");
    refuses(lock(), 3, "cannot read package");
    std::fs::remove_file(&package).unwrap();
    std::fs::rename(&moved, &package).unwrap();

    std::fs::remove_file(&child_path).unwrap();
    refuses(check(), 3, "cannot read package");
    let external = root.join("external.toml");
    std::fs::write(&external, child_manifest).unwrap();
    symlink(&external, &child_path).unwrap();
    refuses(check(), 3, "cannot read package");
    std::fs::remove_file(&child_path).unwrap();
    std::fs::write(&child_path, child_manifest).unwrap();

    std::fs::write(&artifact, "tampered").unwrap();
    refuses(check(), 3, "artifact digest mismatch");
    refuses(lock(), 3, "artifact digest mismatch");
    std::fs::remove_file(&artifact).unwrap();
    refuses(check(), 3, "cannot read artifact");
    let external = root.join("external.bin");
    std::fs::write(&external, bytes).unwrap();
    symlink(&external, &artifact).unwrap();
    refuses(check(), 3, "cannot read artifact");
    std::fs::remove_file(&artifact).unwrap();
    std::fs::write(&artifact, bytes).unwrap();
    success(check());

    std::fs::write(
        &source_path,
        with_import.replace("./pkg/package.toml", "./pkg/../pkg/package.toml"),
    )
    .unwrap();
    refuses(lock(), 3, "invalid relative path");

    let stable = workspace.join("packages/child/2");
    std::fs::create_dir_all(&stable).unwrap();
    let stable = stable.join("afl-package.toml");
    std::fs::write(&stable, child_manifest).unwrap();
    std::fs::write(
        &source_path,
        with_import.replace("./pkg/package.toml", "@ext/child@2"),
    )
    .unwrap();
    success(lock());
    success(check());
    std::fs::write(&stable, child_manifest.replace("child@2", "child@1")).unwrap();
    refuses(lock(), 3, "expected `@ext/child@2`");
}

#[test]
fn policy_starter_accepts_bounded_caps_and_rejects_authority_injections() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bounded = r#"afl 1
workflow bounds {
  policy {
    max_dev_rounds: Int<1..3>
    max_research_experiments: Int<1..6>
  }
}
"#;
    std::fs::write(root.join("bounds.afl"), bounded).unwrap();
    let policy_file = root.join("policy.toml");
    let check = || lang(root, &["check", "--policy", "policy.toml", "bounds.afl"]);
    let policy = |dev, research| {
        format!(
            "schema = \"afl/policy@9\"\nmax_dev_rounds = {dev}\nmax_research_experiments = {research}\n"
        )
    };
    for (dev, research) in [(1, 1), (2, 5), (3, 6)] {
        std::fs::write(&policy_file, policy(dev, research)).unwrap();
        success(check());
    }
    for (dev, research, key) in [
        (4, 6, "max_dev_rounds"),
        (3, 12, "max_research_experiments"),
    ] {
        std::fs::write(&policy_file, policy(dev, research)).unwrap();
        refuses(check(), 3, key);
    }
    std::fs::write(
        root.join("dev.afl"),
        include_str!("../../../afl-lang/tests/fixtures/af-dev-issue.afl"),
    )
    .unwrap();
    std::fs::write(
        root.join("research.afl"),
        include_str!("../../../afl-lang/tests/fixtures/autoresearch.afl"),
    )
    .unwrap();
    let dev = || lang(root, &["check", "dev.afl", "--policy", "policy.toml"]);
    let research = || lang(root, &["check", "research.afl", "--policy", "policy.toml"]);
    std::fs::write(&policy_file, policy(3, 6)).unwrap();
    success(dev());
    refuses(research(), 1, "E0901");
    std::fs::write(&policy_file, policy(4, 6)).unwrap();
    refuses(dev(), 3, "max_dev_rounds");
    std::fs::write(&policy_file, policy(3, 12)).unwrap();
    refuses(research(), 3, "max_research_experiments");

    std::fs::write(root.join("bounds.afl"), bounded.replace("1..3", "1..2")).unwrap();
    std::fs::write(&policy_file, policy(3, 6)).unwrap();
    refuses(check(), 3, "policy.max_dev_rounds must be in 1..=2");

    std::fs::write(
        &policy_file,
        policy(3, 6) + "[owners]\nmaintainers = ['self']\n",
    )
    .unwrap();
    refuses(check(), 3, "unknown field");
}
