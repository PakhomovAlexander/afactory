use std::{
    path::Path,
    process::{Command, Output},
};

#[path = "../../../tests/it/support/schemas.rs"]
mod schemas;
#[path = "../../../tests/it/lang_cli/trust_cases.rs"]
mod trust_cases;

use trust_cases::{QUICKSTART, TrustFixture, refuses, success};

fn run_cli(root: &Path, host: &Path, args: &[&str]) -> Output {
    // Run the real CLI dispatcher in the existing unit-test subprocess. Its
    // libtest header precedes CLI stdout, and cli_main exits with the CLI status.
    let argv: Vec<_> = ["lang"].into_iter().chain(args.iter().copied()).collect();
    let mut output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--nocapture",
            "--format",
            "terse",
            "--exact",
            "lang::lifecycle::tests::fixture_process",
        ])
        .env("AF_TEST_AFL_ARGS", serde_json::to_string(&argv).unwrap())
        .env("AF_TEST_AFL_HOST_FILE", host)
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("AF_SELF_OFFLINE", "1")
        .env("AF_VERSION", "unavailable")
        .current_dir(root)
        .output()
        .unwrap();
    output.stdout = output
        .stdout
        .strip_prefix(b"\nrunning 1 test\n")
        .unwrap_or_else(|| panic!("fixture did not dispatch the CLI: {output:?}"))
        .to_vec();
    output
}

#[test]
fn init_trust_example_requires_an_anchor() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let host = tempfile::NamedTempFile::new().unwrap();
    let run = |args: &[&str]| run_cli(root, host.path(), args);
    success(run(&[
        "init",
        "quick.afl",
        "--from",
        "@af/review/quick_pr_check",
    ]));
    refuses(
        run(&["check", "quick.afl", "--trust", "afl-trust.example.toml"]),
        3,
        "machine admission policy",
    );
}

#[test]
fn offline_compilation_authenticates_trust_and_applies_signed_ceilings() {
    let host = tempfile::NamedTempFile::new().unwrap();
    trust_cases::offline_compilation_authenticates_trust_and_applies_signed_ceilings(
        |root, args| run_cli(root, host.path(), args),
    );
}

#[test]
fn signed_policy_binds_each_mutation_to_protected_patterns_and_required_groups() {
    let host = tempfile::NamedTempFile::new().unwrap();
    trust_cases::signed_policy_binds_each_mutation_to_protected_patterns_and_required_groups(
        |root, args| run_cli(root, host.path(), args),
    );
}

#[test]
fn offline_trust_uses_machine_anchor_and_refuses_owner_override() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let fixture = TrustFixture::new();
    let host = root.join("host.toml");
    std::fs::write(&host, fixture.host("", &fixture.admin)).unwrap();
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    std::fs::write(root.join("trust.toml"), fixture.sign(&fixture.body())).unwrap();
    std::fs::write(
        root.join("policy.toml"),
        "schema = \"afl/policy@9\"\nallowed_repos = ['example/test-only']\n",
    )
    .unwrap();
    let check = [
        "check",
        "quick.afl",
        "--trust",
        "trust.toml",
        "--policy",
        "policy.toml",
    ];
    success(run_cli(root, &host, &check));
    let mut with_owner = check.to_vec();
    with_owner.extend([
        "--trust-anchor",
        "missing-owner.toml",
        "--trust-anchor-digest",
        "sha256:unused",
    ]);
    refuses(
        run_cli(root, &host, &with_owner),
        3,
        "an owner-supplied anchor cannot override machine admission",
    );
}

#[test]
fn offline_trust_accepts_host_admission_with_execution_and_cluster_sections() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let fixture = TrustFixture::new();
    let host = root.join("host.toml");
    let body = format!(
        "{}\n[execution.clock]\nmax_slew_ppm = 100\nutc_error_ms = 20\n\n[cluster]\nmode = \"standalone\"\n",
        fixture.host("", &fixture.admin)
    );
    std::fs::write(&host, body).unwrap();
    std::fs::write(root.join("quick.afl"), QUICKSTART).unwrap();
    std::fs::write(root.join("trust.toml"), fixture.sign(&fixture.body())).unwrap();
    std::fs::write(
        root.join("policy.toml"),
        "schema = \"afl/policy@9\"\nallowed_repos = ['example/test-only']\n",
    )
    .unwrap();
    success(run_cli(
        root,
        &host,
        &[
            "check",
            "quick.afl",
            "--trust",
            "trust.toml",
            "--policy",
            "policy.toml",
        ],
    ));
}
