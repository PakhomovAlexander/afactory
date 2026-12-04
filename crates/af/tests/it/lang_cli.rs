use crate::common::{af, err, out};
use crate::schemas::{valid, validator};
use serde_json::Value;

const QUICKSTART: &str = include_str!("../../../afl-lang/tests/fixtures/quickstart.afl");
const MISSING: &str = include_str!("../../../afl-ir/tests/fixtures/missing-authorized-choices.afl");

#[test]
fn check_and_compile_quickstart_are_offline() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("quick.afl");
    std::fs::write(&file, QUICKSTART).unwrap();
    // A deliberately unusable Store location and pinned-release selector must
    // remain untouched. Only the source file needs to be available.
    let run = |args: &[&str]| {
        af().current_dir(dir.path())
            .env("AF_VERSION", "unavailable")
            .env("XDG_STATE_HOME", &file)
            .args(args)
            .output()
            .unwrap()
    };
    let check = run(&["lang", "check", "--json", "quick.afl"]);
    assert!(check.status.success(), "{}", err(&check));
    let check: Value = serde_json::from_str(&out(&check)).unwrap();
    valid(&validator("afl-diagnostics-v1.json"), &check);
    assert_eq!(check["schema"], "afl/diagnostics@1");
    assert_eq!(check["error_count"], 0);
    let compile = run(&["lang", "compile", "quick.afl", "--opt=none", "--json"]);
    assert!(compile.status.success(), "{}", err(&compile));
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
