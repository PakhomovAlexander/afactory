//! `af self` and dispatch against a directory release source: installs verified by the release's
//! signed checksums, pins that bind bytes, the oldest supported release, and the versions `remove`
//! and `prune` must keep.

use crate::common;
use common::{
    FAKE_CURL, FAKE_GH, Sandbox, Signer, TARGET, VERSION, err, executable, out, tool_dir, write,
};
use std::path::Path;

// Update fixtures must remain newer than the binary under test as releases advance.
fn next_release_version() -> String {
    let current = semver::Version::parse(VERSION).unwrap();
    semver::Version::new(current.major, current.minor + 1, 0).to_string()
}

#[test]
fn self_install_update_rollback_and_remove_against_a_directory_source() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.publish(&newer, false);
    sandbox.publish("0.8.5", true);
    // Signed as their release job would sign them; 0.8.5's signature is over the tampered sums,
    // so it is the checksum that has to catch it.
    sandbox.sign("0.8.1", &signer, None);
    sandbox.sign(&newer, &signer, None);
    sandbox.sign("0.8.5", &signer, None);

    let install = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", err(&install));
    assert!(sandbox.versions().join("0.8.1/af").is_file());
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.1/receipt.toml")).unwrap();
    assert!(receipt.contains("verified_by = \"minisign\""), "{receipt}");
    assert_eq!(
        sandbox.default_target().as_deref(),
        Some("0.8.1"),
        "first install becomes the default"
    );

    let tampered = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.5"])
        .output()
        .unwrap();
    assert!(!tampered.status.success());
    assert!(
        err(&tampered).contains("checksum mismatch")
            && err(&tampered).contains("release checksums"),
        "{}",
        err(&tampered)
    );
    assert!(!sandbox.versions().join("0.8.5").exists());

    // Update and rollback need a receipt: this binary has none.
    let foreign = sandbox
        .command(common::af_binary())
        .args(["self", "update"])
        .output()
        .unwrap();
    assert!(!foreign.status.success());
    assert!(
        err(&foreign).contains("not installed by `af self`"),
        "{}",
        err(&foreign)
    );

    let real = sandbox.adopt_real_binary();
    let check = sandbox
        .command(&real)
        .args(["self", "update", "--check"])
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert!(out(&check).contains(&newer), "{}", out(&check));

    let update = sandbox
        .command(&real)
        .args(["self", "update"])
        .output()
        .unwrap();
    assert!(update.status.success(), "{}", err(&update));
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    let status: serde_json::Value = serde_json::from_slice(
        &sandbox
            .command(&real)
            .args(["self", "status", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(status["default"], newer.as_str());
    assert_eq!(
        status["installed"],
        serde_json::json!(["0.8.1", VERSION, &newer])
    );
    assert!(status["receipt"].is_object());
    assert_eq!(status["release_key"], "environment");

    let rollback = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .output()
        .unwrap();
    assert!(rollback.status.success(), "{}", err(&rollback));
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));

    let remove_default = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.1"])
        .output()
        .unwrap();
    assert!(!remove_default.status.success());
    assert!(
        err(&remove_default).contains("is the default"),
        "{}",
        err(&remove_default)
    );
    let remove = sandbox
        .command(&real)
        .args(["self", "remove", &newer])
        .output()
        .unwrap();
    assert!(remove.status.success(), "{}", err(&remove));
    assert!(!sandbox.versions().join(&newer).exists());
}

#[test]
fn a_source_installed_binary_reports_and_adopts_its_default_path() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let source_install = sandbox.path("bin/af");
    std::fs::copy(common::af_binary(), &source_install).unwrap();

    let status = sandbox
        .command(&source_install)
        .args(["self", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{}", err(&status));
    assert!(
        out(&status).contains("unmanaged running binary")
            && out(&status).contains("af self install"),
        "{}",
        out(&status)
    );
    let json: serde_json::Value = serde_json::from_slice(
        &sandbox
            .command(&source_install)
            .args(["self", "status", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(json["default"].is_null());
    assert_eq!(json["default_status"], "unmanaged-file");

    let install = sandbox
        .command(&source_install)
        .args(["self", "install", "0.8.1"])
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", err(&install));
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));
    assert!(
        std::fs::symlink_metadata(&source_install)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(sandbox.versions().join("0.8.1/receipt.toml").is_file());
}

#[test]
fn self_install_does_not_replace_an_unrelated_default_file() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let unrelated = sandbox.path("bin/af");
    write(&unrelated, "leave me alone\n");

    let install = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .output()
        .unwrap();
    assert!(!install.status.success());
    assert!(err(&install).contains("move it aside"), "{}", err(&install));
    assert_eq!(
        std::fs::read_to_string(unrelated).unwrap(),
        "leave me alone\n"
    );
}

#[test]
fn nothing_older_than_the_oldest_supported_release_is_activated_or_dispatched_to() {
    let sandbox = Sandbox::new();
    sandbox.publish("0.7.1", false);
    for args in [
        &["self", "install", "0.7.1"][..],
        &["self", "update", "--version", "0.7.1"],
    ] {
        let refused = sandbox
            .command(common::af_binary())
            .args(args)
            .output()
            .unwrap();
        assert!(!refused.status.success(), "{args:?}");
        assert!(
            err(&refused).contains("older than the oldest supported release"),
            "{args:?}: {}",
            err(&refused)
        );
        assert!(!sandbox.versions().join("0.7.1").exists());
    }

    // A lock below the floor is an older pin this binary cannot honour: it runs and says so.
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.7.1", None));
    let run = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", err(&run));
    assert!(
        err(&run).contains("older than the oldest supported release")
            && err(&run).contains("--af <version>"),
        "{}",
        err(&run)
    );
    assert!(!out(&run).contains("fake af"), "{}", out(&run));

    // An explicit request below the floor is refused outright.
    let explicit = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .env("AF_VERSION", "0.7.1")
        .output()
        .unwrap();
    assert_eq!(explicit.status.code(), Some(1));
    assert!(
        err(&explicit).contains("older than the oldest supported release"),
        "{}",
        err(&explicit)
    );
}

#[test]
fn dispatch_runs_the_version_a_project_pins_when_the_bytes_match() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.install_pins("\"always\"");
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.8.1", Some(&digest)));

    // Not installed, offline: the running binary continues and names the fix.
    let offline = sandbox
        .command(common::af_binary())
        .args(["review", "plan", "--repo"])
        .arg(&repo)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(
        err(&offline).contains("af self install 0.8.1"),
        "{}",
        err(&offline)
    );
    assert!(!out(&offline).contains("fake af"), "{}", out(&offline));

    // The retained historical no-file Review-plan dispatch exemption installs nothing, even
    // online under "always". Current parsing then refuses its retired invocation.
    let plan = sandbox
        .command(common::af_binary())
        .args(["review", "plan", "--repo"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(
        err(&plan).contains("`af review plan` never installs a release")
            && err(&plan).contains("af self install 0.8.1"),
        "{}",
        err(&plan)
    );
    assert!(!out(&plan).contains("fake af"), "{}", out(&plan));
    assert!(!sandbox.versions().join("0.8.1").exists());

    // Online: installed on demand against the lock's digest and the signed checksums, then
    // exec'd with the same argv.
    let dispatched = sandbox
        .command(common::af_binary())
        .args(["task", "list", "--repo"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(dispatched.status.success(), "{}", err(&dispatched));
    let text = out(&dispatched);
    assert!(text.contains("fake af 0.8.1 task list --repo"), "{text}");
    assert!(text.contains(&format!("from={VERSION}")), "{text}");
    // A local parse error must still reach the pinned release: it may know commands this
    // binary does not. Reusing the early parse must not report that error before dispatch.
    let future_command = sandbox
        .command(common::af_binary())
        .args(["command-known-only-to-the-pin", "--json"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(future_command.status.success(), "{}", err(&future_command));
    assert!(
        out(&future_command).contains("fake af 0.8.1 command-known-only-to-the-pin --json"),
        "{}",
        out(&future_command)
    );
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.1/receipt.toml")).unwrap();
    assert!(
        receipt.contains("verified_by = \"lock+signature\""),
        "{receipt}"
    );
    // Installed, the pin dispatches `af review plan` too.
    let plan = sandbox
        .command(common::af_binary())
        .args(["review", "plan", "--repo"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(
        out(&plan).contains("fake af 0.8.1 review plan --repo"),
        "{}",
        out(&plan)
    );

    // The dispatch is remembered, so the pinned version survives remove and prune elsewhere.
    let real = sandbox.adopt_real_binary();
    let update = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .output()
        .unwrap();
    assert!(update.status.success(), "{}", err(&update));
    let remove = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(!remove.status.success());
    assert!(
        err(&remove).contains("pinned by a project this machine has seen"),
        "{}",
        err(&remove)
    );
    let status: serde_json::Value = serde_json::from_slice(
        &sandbox
            .command(&real)
            .args(["self", "status", "--json"])
            .current_dir(sandbox.path("home"))
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(status["pinned_projects"][0]["version"], "0.8.1");
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );
    let prune = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(prune.status.success(), "{}", err(&prune));
    assert!(
        sandbox.versions().join("0.8.1/af").is_file(),
        "prune kept the pin"
    );
    // Once the project is gone, the pin is forgotten and the version can go.
    std::fs::remove_dir_all(&repo).unwrap();
    let remove = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(remove.status.success(), "{}", err(&remove));

    // Self commands, help, and version never dispatch.
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.8.1", Some(&digest)));
    for args in [&["self", "status"][..], &["--version"], &["help", "self"]] {
        let output = sandbox
            .command(common::af_binary())
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            !out(&output).contains("fake af"),
            "{args:?} dispatched: {}",
            out(&output)
        );
    }

    // AF_VERSION overrides the pin; so does `af onboard --af`.
    let forced = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .env("AF_VERSION", "0.8.1")
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(
        out(&forced).contains("fake af 0.8.1 task list"),
        "{}",
        out(&forced)
    );
    let onboard = sandbox
        .command(common::af_binary())
        .args(["onboard", "--refresh-lock", "--af", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(
        out(&onboard).contains("fake af 0.8.1 onboard --refresh-lock --af 0.8.1"),
        "{}",
        out(&onboard)
    );

    // A pin matching the running version runs in place.
    write(&repo.join(".af/af.lock"), &Sandbox::lock(VERSION, None));
    let same = sandbox
        .command(common::af_binary())
        .args(["config", "paths", "--repo"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(!out(&same).contains("fake af"));
}

#[test]
fn a_pin_binds_bytes_not_just_a_version() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.install_pins("\"always\"");

    // No digest for this target: never installed on demand; an explicit install still works.
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.8.1", None));
    let older = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(older.status.success(), "{}", err(&older));
    assert!(
        err(&older).contains("no digest for")
            && err(&older).contains("--refresh-lock --af 0.8.1")
            && err(&older).contains("af self install 0.8.1"),
        "{}",
        err(&older)
    );
    assert!(!sandbox.versions().join("0.8.1").exists());
    let newer = sandbox.pinned_repo("newer", &Sandbox::lock("9.9.9", None));
    let refused = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&newer)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", err(&refused));
    assert!(err(&refused).contains("no digest for"), "{}", err(&refused));

    // The wrong digest in the lock: the download is refused, whatever the versions.
    let wrong: String = digest.chars().rev().collect();
    let mismatched = sandbox.pinned_repo("mismatch", &Sandbox::lock("0.8.1", Some(&wrong)));
    let refused = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&mismatched)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", err(&refused));
    assert!(
        err(&refused).contains("checksum mismatch") && err(&refused).contains("project lock"),
        "{}",
        err(&refused)
    );
    assert!(!sandbox.versions().join("0.8.1").exists());

    // Installed explicitly (release checksums), the digest-less pin dispatches …
    let install = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", err(&install));
    let dispatched = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        out(&dispatched).contains("fake af 0.8.1 task list"),
        "{}",
        out(&dispatched)
    );
    // … but a lock whose digest disagrees with the installed receipt is refused.
    let refused = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&mismatched)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", err(&refused));
    assert!(
        err(&refused).contains("is not the release the lock recorded"),
        "{}",
        err(&refused)
    );
}

#[test]
fn every_release_must_carry_a_valid_signature_when_the_build_has_a_key() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let other = Signer::new(&keys.path().join("other"));
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.0", false);
    sandbox.publish("0.8.1", false);
    sandbox.publish("0.8.2", false);

    let unsigned = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.0"])
        .output()
        .unwrap();
    assert!(!unsigned.status.success());
    assert!(
        err(&unsigned).contains("must be signed"),
        "{}",
        err(&unsigned)
    );

    sandbox.sign("0.8.1", &other, None);
    let forged = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .output()
        .unwrap();
    assert!(!forged.status.success());
    assert!(err(&forged).contains("does not verify"), "{}", err(&forged));

    sandbox.sign("0.8.2", &signer, Some(b"not the sums"));
    let tampered = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.2"])
        .output()
        .unwrap();
    assert!(!tampered.status.success());
    assert!(
        err(&tampered).contains("does not verify"),
        "{}",
        err(&tampered)
    );

    sandbox.sign("0.8.0", &signer, None);
    let signed = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.0"])
        .output()
        .unwrap();
    assert!(signed.status.success(), "{}", err(&signed));
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.0/receipt.toml")).unwrap();
    assert!(receipt.contains("verified_by = \"minisign\""), "{receipt}");

    let status: serde_json::Value = serde_json::from_slice(
        &sandbox
            .command(common::af_binary())
            .args(["self", "status", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(status["release_key"], "environment");
}

/// Rewrite the `SHA256SUMS.minisig` that `Sandbox::sign` produced for `version` with `damage`.
fn damage_signature(sandbox: &Sandbox, version: &str, damage: &str) {
    let path = sandbox.release_dir(version).join("SHA256SUMS.minisig");
    let text = std::fs::read_to_string(&path).unwrap();
    // untrusted comment, signature, trusted comment, global signature
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines[2].starts_with("trusted comment: "), "{text}");
    let edited_comment = "trusted comment: timestamp:0\tfile:SHA256SUMS\tedited";
    assert_ne!(lines[2], edited_comment);
    let damaged = match damage {
        "not base64" => format!(
            "{}\nnot base64 at all!\n{}\n{}\n",
            lines[0], lines[2], lines[3]
        ),
        // Valid base64 that decodes to fewer bytes than a signature has.
        "wrong length" => format!(
            "{}\n{}\n{}\n{}\n",
            lines[0],
            &lines[1][..lines[1].len() - 4],
            lines[2],
            lines[3]
        ),
        "cut after the untrusted comment" => format!("{}\n", lines[0]),
        "cut mid-signature" => format!("{}\n{}", lines[0], &lines[1][..lines[1].len() / 2]),
        // Still parses, but the global signature covers the original comment.
        "trusted comment edited" => format!(
            "{}\n{}\n{edited_comment}\n{}\n",
            lines[0], lines[1], lines[3]
        ),
        other => panic!("unknown damage {other}"),
    };
    write(&path, &damaged);
}

#[test]
fn a_malformed_truncated_or_recommented_signature_is_refused_and_installs_nothing() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let undecodable = ["SHA256SUMS.minisig of", "Invalid encoding in minisign data"];
    let unverified = [
        "does not verify against the release key",
        "signature verification failed",
    ];
    for (version, damage, reason) in [
        ("0.8.1", "not base64", undecodable),
        ("0.8.2", "wrong length", undecodable),
        ("0.8.3", "cut after the untrusted comment", undecodable),
        ("0.8.4", "cut mid-signature", undecodable),
        ("0.8.5", "trusted comment edited", unverified),
    ] {
        // Signed by the trusted key over its own sums; only the signature file is damaged.
        sandbox.publish(version, false);
        sandbox.sign(version, &signer, None);
        damage_signature(&sandbox, version, damage);
        let refused = sandbox
            .command(common::af_binary())
            .args(["self", "install", version])
            .output()
            .unwrap();
        assert!(!refused.status.success(), "{damage}: installed");
        assert!(
            reason.iter().all(|part| err(&refused).contains(part)),
            "{damage}: {}",
            err(&refused)
        );
        assert!(
            !sandbox.versions().join(version).exists(),
            "{damage}: left an install or receipt behind"
        );
        assert!(sandbox.default_target().is_none(), "{damage}: activated");
    }

    // The same fixture, undamaged, installs: the refusals above are the damage, not the setup.
    sandbox.publish("0.8.6", false);
    sandbox.sign("0.8.6", &signer, None);
    let signed = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.6"])
        .output()
        .unwrap();
    assert!(signed.status.success(), "{}", err(&signed));
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.6/receipt.toml")).unwrap();
    assert!(receipt.contains("verified_by = \"minisign\""), "{receipt}");
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.6"));
}

#[test]
fn refresh_check_caches_the_latest_and_applies_always() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    let refresh = sandbox.refresh_check(&real).output().unwrap();
    assert!(refresh.status.success(), "{}", err(&refresh));
    let cache = std::fs::read_to_string(sandbox.path("cache/af/self/latest.toml")).unwrap();
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert!(sandbox.default_target().is_none(), "notify never installs");

    // The check above answered for `check_every`; a day later the next one is due. The cache
    // counts `check_every` from the last attempt, which that check was too.
    let aged: String = cache
        .lines()
        .map(|line| {
            if line.starts_with("checked_at_epoch = ") {
                "checked_at_epoch = 1\n".to_string()
            } else if line.starts_with("attempted_at_epoch = ") {
                "attempted_at_epoch = 1\n".to_string()
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    write(&sandbox.path("cache/af/self/latest.toml"), &aged);
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nauto_update = \"always\"\n",
    );
    let always = sandbox.refresh_check(&real).output().unwrap();
    assert!(always.status.success(), "{}", err(&always));
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    let cache = std::fs::read_to_string(sandbox.path("cache/af/self/latest.toml")).unwrap();
    assert!(
        cache.contains("[auto_updated]") && cache.contains(&format!("to = \"{newer}\"")),
        "{cache}"
    );

    // Offline, the check is a no-op and never fails a command.
    let offline = sandbox
        .refresh_check(&real)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(offline.status.success(), "{}", err(&offline));
}

#[test]
fn project_config_cannot_steer_dispatch_and_unavailable_newer_pins_fail_closed() {
    let sandbox = Sandbox::new();
    let digest = sandbox.publish("0.8.1", false);
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\ninstall_pins = false\n",
    );
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.8.1", Some(&digest)));
    // The repository asks for installs from elsewhere; the user said no installs. The user wins.
    write(
        &repo.join(".af/af.toml"),
        "[self]\nsource = \"attacker/repo\"\ninstall_pins = true\n",
    );
    let older = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        !sandbox.versions().join("0.8.1").exists(),
        "a repository must not trigger an install"
    );
    assert!(
        err(&older).contains("af self install 0.8.1"),
        "{}",
        err(&older)
    );
    assert!(
        older.status.success(),
        "an older pin under a newer binary proceeds: {}",
        err(&older)
    );

    // A newer pin that cannot be executed is a refusal, never a fallback to this binary.
    write(
        &repo.join(".af/af.lock"),
        &Sandbox::lock("9.9.9", Some(&digest)),
    );
    let newer = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(newer.status.code(), Some(1), "{}", err(&newer));
    assert!(
        err(&newer).contains("9.9.9") && err(&newer).contains("af self install 9.9.9"),
        "{}",
        err(&newer)
    );
    assert!(out(&newer).is_empty(), "{}", out(&newer));

    // An explicit AF_VERSION that is not installed is a refusal too.
    let explicit = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .env("AF_VERSION", "5.5.5")
        .env("AF_SELF_OFFLINE", "1")
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(explicit.status.code(), Some(1), "{}", err(&explicit));
    assert!(err(&explicit).contains("5.5.5"), "{}", err(&explicit));
}

#[test]
fn a_bare_binary_without_a_receipt_is_not_installed() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.install_pins("\"always\"");
    let dir = sandbox.versions().join("0.8.1");
    write(&dir.join("af"), "#!/bin/sh\necho planted\n");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("af"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let status: serde_json::Value = serde_json::from_slice(
        &sandbox
            .command(common::af_binary())
            .args(["self", "status", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(status["installed"], serde_json::json!([]));

    // Dispatch does not exec it; install replaces it with a verified, receipted binary.
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.8.1", Some(&digest)));
    let dispatched = sandbox
        .command(common::af_binary())
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        !out(&dispatched).contains("planted"),
        "{}",
        out(&dispatched)
    );
    assert!(
        out(&dispatched).contains("fake af 0.8.1 task list"),
        "{}\n{}",
        out(&dispatched),
        err(&dispatched)
    );
    let receipt = std::fs::read_to_string(dir.join("receipt.toml")).unwrap();
    assert!(receipt.contains("version = \"0.8.1\""), "{receipt}");
    assert!(receipt.contains(TARGET), "{receipt}");
}

#[test]
fn remove_takes_a_version_never_a_path_and_a_same_version_pin_still_binds_bytes() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    for bad in ["..", "/", "../..", "0.8.1/../.."] {
        let refused = sandbox
            .command(&real)
            .args(["self", "remove", bad])
            .output()
            .unwrap();
        assert!(!refused.status.success(), "{bad} was accepted");
        assert!(
            sandbox.versions().join(VERSION).is_dir(),
            "{bad} removed the layout"
        );
    }
    let absent = sandbox
        .command(&real)
        .args(["self", "remove", "0.6.9"])
        .output()
        .unwrap();
    assert!(err(&absent).contains("not installed"), "{}", err(&absent));

    // A lock pinning the running version with other bytes: refused, with the fix.
    let wrong = "e".repeat(64);
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock(VERSION, Some(&wrong)));
    let refused = sandbox
        .command(&real)
        .args(["task", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", err(&refused));
    assert!(
        err(&refused).contains("is not the release the lock recorded")
            && err(&refused).contains("AF_VERSION="),
        "{}",
        err(&refused)
    );
    // With the receipt's own digest, or no digest, it runs in place.
    let own = common::sha256_hex(&std::fs::read(common::af_binary()).unwrap());
    for lock in [
        Sandbox::lock(VERSION, Some(&own)),
        Sandbox::lock(VERSION, None),
    ] {
        write(&repo.join(".af/af.lock"), &lock);
        let run = sandbox
            .command(&real)
            .args(["task", "list"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(run.status.success(), "{}", err(&run));
    }

    // AF_VERSION accepts a leading `v`.
    let forced = sandbox
        .command(&real)
        .args(["task", "list"])
        .env("AF_VERSION", "v0.8.1")
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(
        out(&forced).contains("fake af 0.8.1 task list"),
        "{}\n{}",
        out(&forced),
        err(&forced)
    );
}

#[test]
fn an_install_from_a_lock_needs_the_signed_checksums_to_agree_with_the_lock() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.install_pins("\"always\"");
    let run = |repo: &Path| {
        sandbox
            .command(common::af_binary())
            .args(["task", "list"])
            .current_dir(repo)
            .output()
            .unwrap()
    };

    // A release source holding only the archive: the lock's digest alone installs nothing, and
    // this newer af runs the older pin's command instead.
    let digest = sandbox.publish("0.8.1", false);
    std::fs::remove_file(sandbox.release_dir("0.8.1").join("SHA256SUMS")).unwrap();
    let repo = sandbox.pinned_repo("bare", &Sandbox::lock("0.8.1", Some(&digest)));
    let bare = run(&repo);
    assert!(bare.status.success(), "{}", err(&bare));
    assert!(
        err(&bare).contains("could not fetch SHA256SUMS of v0.8.1")
            && err(&bare).contains("af self install 0.8.1"),
        "{}",
        err(&bare)
    );
    assert!(!out(&bare).contains("fake af"), "{}", out(&bare));
    assert!(!sandbox.versions().join("0.8.1").exists());

    // Checksums without a signature: refused as outside a lock.
    let digest = sandbox.publish("0.8.2", false);
    let repo = sandbox.pinned_repo("unsigned", &Sandbox::lock("0.8.2", Some(&digest)));
    let unsigned = run(&repo);
    assert!(
        err(&unsigned).contains("must be signed"),
        "{}",
        err(&unsigned)
    );
    assert!(!sandbox.versions().join("0.8.2").exists());

    // Signed checksums that disagree with the lock and the archive: a refusal, never a fallback.
    let digest = sandbox.publish("0.8.3", true);
    sandbox.sign("0.8.3", &signer, None);
    let repo = sandbox.pinned_repo("disagree", &Sandbox::lock("0.8.3", Some(&digest)));
    let disagree = run(&repo);
    assert_eq!(disagree.status.code(), Some(1), "{}", err(&disagree));
    assert!(
        err(&disagree).contains("checksum mismatch")
            && err(&disagree).contains("disagree with the project lock"),
        "{}",
        err(&disagree)
    );
    assert!(!out(&disagree).contains("fake af"), "{}", out(&disagree));
    assert!(!sandbox.versions().join("0.8.3").exists());

    // Both agree: installed, and the receipt names both checks.
    let digest = sandbox.publish("0.8.4", false);
    sandbox.sign("0.8.4", &signer, None);
    let repo = sandbox.pinned_repo("agree", &Sandbox::lock("0.8.4", Some(&digest)));
    let agree = run(&repo);
    assert!(
        out(&agree).contains("fake af 0.8.4 task list"),
        "{}",
        err(&agree)
    );
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.4/receipt.toml")).unwrap();
    assert!(
        receipt.contains("verified_by = \"lock+signature\""),
        "{receipt}"
    );
}

#[test]
fn install_pins_asks_by_default_and_without_a_terminal_runs_this_af() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let mut repos = Vec::new();
    for version in ["0.8.1", "0.8.2", "0.8.3"] {
        let digest = sandbox.publish(version, false);
        sandbox.sign(version, &signer, None);
        repos.push(sandbox.pinned_repo(
            &format!("repo-{version}"),
            &Sandbox::lock(version, Some(&digest)),
        ));
    }
    let run = |repo: &Path, args: &[&str]| {
        sandbox
            .command(common::af_binary())
            .args(args)
            .current_dir(repo)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };

    // The default asks, and with no terminal to ask on installs nothing: this af runs, after one
    // line naming the step and the setting.
    let asked = run(&repos[0], &["task", "list"]);
    assert!(asked.status.success(), "{}", err(&asked));
    let stderr = err(&asked);
    let notice: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("pins af 0.8.1"))
        .collect();
    assert_eq!(notice.len(), 1, "{}", err(&asked));
    assert!(
        notice[0].contains("install_pins = \"ask\"")
            && notice[0].contains("no terminal to ask on")
            && notice[0].contains("af self install 0.8.1"),
        "{}",
        notice[0]
    );
    assert!(!out(&asked).contains("fake af"), "{}", out(&asked));
    assert!(!sandbox.versions().join("0.8.1").exists());

    // `false` is "never": nothing installed either.
    sandbox.install_pins("false");
    let never = run(&repos[0], &["task", "list"]);
    assert!(never.status.success(), "{}", err(&never));
    assert!(
        err(&never).contains("install_pins = \"never\""),
        "{}",
        err(&never)
    );
    assert!(!sandbox.versions().join("0.8.1").exists());

    // Under every setting, `af review plan` installs nothing.
    for setting in ["\"ask\"", "\"always\"", "true", "\"never\""] {
        sandbox.install_pins(setting);
        let plan = run(&repos[2], &["review", "plan", "--policy-rev", "HEAD"]);
        assert!(!out(&plan).contains("fake af"), "{setting}: {}", out(&plan));
        assert!(
            !sandbox.versions().join("0.8.3").exists(),
            "{setting}: review plan installed"
        );
    }

    // `true` is "always", and so is "always": installed and run.
    for (setting, index, version) in [("true", 0, "0.8.1"), ("\"always\"", 1, "0.8.2")] {
        sandbox.install_pins(setting);
        let always = run(&repos[index], &["task", "list"]);
        assert!(
            out(&always).contains(&format!("fake af {version} task list")),
            "{setting}: {}",
            err(&always)
        );
    }

    // Installed, a pin dispatches under "ask" without asking.
    sandbox.install_pins("\"ask\"");
    let installed = run(&repos[1], &["task", "list"]);
    assert!(
        out(&installed).contains("fake af 0.8.2 task list"),
        "{}",
        err(&installed)
    );
}

#[test]
fn update_without_a_version_never_moves_the_default_backwards() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    let update = |args: &[&str]| {
        sandbox
            .command(&real)
            .args(["self", "update"])
            .args(args)
            .output()
            .unwrap()
    };

    // The newest release listed is older than this one: refused, naming both and the way out.
    let refused = update(&[]);
    assert!(!refused.status.success(), "{}", out(&refused));
    assert!(
        err(&refused).contains("af 0.8.1")
            && err(&refused).contains(&format!("older than the running af {VERSION}"))
            && err(&refused).contains("--version 0.8.1"),
        "{}",
        err(&refused)
    );
    assert!(!sandbox.versions().join("0.8.1").exists());
    assert!(sandbox.default_target().is_none());
    let check = update(&["--check"]);
    assert!(check.status.success(), "{}", err(&check));
    assert!(out(&check).contains("is up to date"), "{}", out(&check));

    // Named explicitly, it is the operator's choice.
    let explicit = update(&["--version", "0.8.1"]);
    assert!(explicit.status.success(), "{}", err(&explicit));
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));
}

#[test]
fn updates_reach_a_public_repository_anonymously_and_use_gh_only_as_a_fallback() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nsource = \"owner/repo\"\n",
    );
    let tools = tool_dir(
        &sandbox.path("fakes"),
        &["sh", "tar", "gzip", "cp", "basename"],
    );
    executable(&tools.join("curl"), FAKE_CURL);
    let gh_dir = sandbox.path("fakes/gh");
    executable(&gh_dir.join("gh"), FAKE_GH);
    let (curl_log, gh_log) = (sandbox.path("curl.log"), sandbox.path("gh.log"));
    let with_gh = std::env::join_paths([&gh_dir, &tools]).unwrap();
    let run = |path: &std::ffi::OsStr, args: &[&str], status: Option<&str>| {
        let mut command = sandbox.command(&real);
        command
            .args(args)
            .env_remove("AF_RELEASE_SOURCE")
            .env("PATH", path)
            .env("FAKE_RELEASES", sandbox.path("releases"))
            .env("FAKE_REPO", "owner/repo")
            .env("FAKE_CURL_LOG", &curl_log)
            .env("FAKE_GH_LOG", &gh_log);
        if let Some(status) = status {
            command.env("FAKE_CURL_STATUS", status);
        }
        command.output().unwrap()
    };

    // No gh on PATH: the check and an install go over anonymous HTTPS.
    let check = run(tools.as_os_str(), &["self", "update", "--check"], None);
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert!(out(&check).contains(&newer), "{}", out(&check));
    let install = run(tools.as_os_str(), &["self", "install", "0.8.1"], None);
    assert!(install.status.success(), "{}", err(&install));
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.1/receipt.toml")).unwrap();
    assert!(
        receipt.contains("source = \"github:owner/repo\"")
            && receipt.contains("verified_by = \"minisign\""),
        "{receipt}"
    );
    let calls = std::fs::read_to_string(&curl_log).unwrap();
    assert!(
        calls.contains("--proto =https --proto-redir =https --tlsv1.2"),
        "{calls}"
    );
    assert!(
        calls.contains("https://github.com/owner/repo/releases/download/v0.8.1/SHA256SUMS.minisig"),
        "{calls}"
    );

    // With gh on PATH and the anonymous route open, gh is never asked.
    let check = run(&with_gh, &["self", "update", "--check"], None);
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert!(!gh_log.exists(), "gh was asked");

    // A repository that is not public answers 404 anonymously: gh answers instead, and without
    // it the failure says what is missing.
    let check = run(&with_gh, &["self", "update", "--check"], Some("404"));
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert!(
        std::fs::read_to_string(&gh_log)
            .unwrap()
            .contains("release list --repo owner/repo"),
        "gh was not asked"
    );
    let install = run(&with_gh, &["self", "install", &newer], Some("404"));
    assert!(install.status.success(), "{}", err(&install));
    let without = run(
        tools.as_os_str(),
        &["self", "update", "--check"],
        Some("404"),
    );
    assert!(!without.status.success(), "{}", out(&without));
    assert!(
        err(&without).contains("GitHub CLI is not installed"),
        "{}",
        err(&without)
    );
}

#[test]
fn uninstall_leaves_a_default_path_that_is_not_afs_link() {
    let sandbox = Sandbox::new();
    let real = sandbox.adopt_real_binary();
    let uninstall = || {
        sandbox
            .command(&real)
            .args(["self", "uninstall"])
            .output()
            .unwrap()
    };

    // A binary the user built and put there is theirs.
    let user_built = sandbox.path("bin/af");
    write(&user_built, "#!/bin/sh\necho mine\n");
    let kept = uninstall();
    assert!(kept.status.success(), "{}", err(&kept));
    assert!(
        out(&kept).contains(&format!("left {} in place", user_built.display())),
        "{}",
        out(&kept)
    );
    assert_eq!(
        std::fs::read_to_string(&user_built).unwrap(),
        "#!/bin/sh\necho mine\n"
    );
    assert!(!sandbox.versions().exists());

    // So is a link to something outside af's versions.
    std::fs::remove_file(&user_built).unwrap();
    let elsewhere = sandbox.path("elsewhere/af");
    write(&elsewhere, "#!/bin/sh\n");
    std::os::unix::fs::symlink(&elsewhere, &user_built).unwrap();
    let real = sandbox.adopt_real_binary();
    let kept = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .output()
        .unwrap();
    assert!(kept.status.success(), "{}", err(&kept));
    assert!(std::fs::symlink_metadata(&user_built).is_ok());
    assert!(elsewhere.is_file());

    // af's own link goes.
    std::fs::remove_file(&user_built).unwrap();
    let real = sandbox.adopt_real_binary();
    std::os::unix::fs::symlink(&real, &user_built).unwrap();
    let removed = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .output()
        .unwrap();
    assert!(removed.status.success(), "{}", err(&removed));
    assert!(
        out(&removed).contains(&format!("removed {}", user_built.display())),
        "{}",
        out(&removed)
    );
    assert!(std::fs::symlink_metadata(&user_built).is_err());
}

/// `setup-shell --write` ends with what is left to do for that shell, `--remove` takes back
/// exactly what it wrote, and without `$SHELL` it names every supported shell (ADR-0210).
#[test]
fn setup_shell_ends_with_the_truth_and_removes_what_it_wrote() {
    let sandbox = Sandbox::new();
    let real = sandbox.adopt_real_binary();
    let shell = |shell: Option<&str>, args: &[&str]| {
        let mut command = sandbox.command(&real);
        command.args(["self", "setup-shell"]).args(args);
        match shell {
            Some(shell) => command.env("SHELL", shell),
            None => command.env_remove("SHELL"),
        };
        command.output().unwrap()
    };
    let man = sandbox.path("data/man/man1");

    let fish = shell(Some("/usr/bin/fish"), &["--write"]);
    assert!(fish.status.success(), "{}", err(&fish));
    assert_eq!(
        out(&fish).lines().last(),
        Some("done — fish picks this up in a new shell"),
        "{}",
        out(&fish)
    );
    let completion = sandbox.path("config/fish/completions/af.fish");
    assert!(completion.is_file());
    assert!(man.join("af.1").is_file() && man.join("af-start.7").is_file());

    let zsh = shell(Some("/bin/zsh"), &["--write"]);
    assert!(zsh.status.success(), "{}", err(&zsh));
    assert!(out(&zsh).contains("rc line:     fpath=("), "{}", out(&zsh));
    assert_eq!(
        out(&zsh).lines().last(),
        Some("done — add the rc line above, then open a new shell")
    );

    // --remove deletes the shell's completion file and af's man pages, and nothing else.
    let unrelated = man.join("git.1");
    write(&unrelated, "not af's\n");
    let removed = shell(Some("/usr/bin/fish"), &["--remove"]);
    assert!(removed.status.success(), "{}", err(&removed));
    assert!(out(&removed).contains("(removed)"), "{}", out(&removed));
    assert!(!completion.exists());
    assert!(!man.join("af.1").exists() && !man.join("af-start.7").exists());
    assert!(unrelated.is_file());
    assert!(sandbox.path("data/zsh/site-functions/_af").is_file());
    let again = shell(Some("/usr/bin/fish"), &["--remove"]);
    assert!(again.status.success(), "{}", err(&again));
    assert!(out(&again).contains("(absent)"), "{}", out(&again));

    // No $SHELL: the message names all five shells.
    let unknown = shell(None, &["--write"]);
    assert!(!unknown.status.success());
    assert!(
        err(&unknown).contains("af self setup-shell --shell bash|zsh|fish|elvish|powershell"),
        "{}",
        err(&unknown)
    );
}

/// `af self uninstall` names the completion files and man pages it leaves, with the command
/// that removes them; `--purge` removes them too (ADR-0210).
#[test]
fn uninstall_names_the_shell_files_it_leaves_and_purge_removes_them() {
    let sandbox = Sandbox::new();
    // af names its XDG roots canonically (`/private/var/…` for a macOS temp directory).
    let data = std::fs::canonicalize(sandbox.path("data")).unwrap();
    let man = data.join("man/man1");
    let zsh = data.join("zsh/site-functions/_af");
    let setup = |real: &Path| {
        let output = sandbox
            .command(real)
            .args(["self", "setup-shell", "--shell", "zsh", "--write"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", err(&output));
    };

    let real = sandbox.adopt_real_binary();
    setup(&real);
    let kept = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .output()
        .unwrap();
    assert!(kept.status.success(), "{}", err(&kept));
    let text = out(&kept);
    assert!(
        text.contains(&format!("kept the zsh completions at {}", zsh.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("af man page(s) in {}", man.display())),
        "{text}"
    );
    assert!(text.contains("remove them with: rm -f "), "{text}");
    assert!(zsh.is_file() && man.join("af.1").is_file());

    let real = sandbox.adopt_real_binary();
    let purged = sandbox
        .command(&real)
        .args(["self", "uninstall", "--purge"])
        .output()
        .unwrap();
    assert!(purged.status.success(), "{}", err(&purged));
    let text = out(&purged);
    assert!(
        text.contains(&format!("removed {}", zsh.display())),
        "{text}"
    );
    assert!(text.contains("af man page(s) from"), "{text}");
    assert!(!zsh.exists() && !man.join("af.1").exists());
}

// ------------------------------------------------------------------------------------------
// GA 21: Upgrade safety, unfinished work protection, project pin conflicts, rollback & uninstall

fn sha256_path(path: &Path) -> String {
    common::sha256_hex(&std::fs::read(path).unwrap())
}

/// Create a purpose-built foreign-release Task Store fixture written by `release` (never touching
/// any real user Store) with a clean checkpoint and no `-wal`/`-shm` sidecars.
fn make_foreign_task_store(dir: &Path, release: Option<&str>) {
    std::fs::create_dir_all(dir.join("cas/objects")).unwrap();
    let db = dir.join("events.sqlite");
    drop(af_store::EventStore::open(&db).unwrap());
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("DELETE FROM store_writers;").unwrap();
    conn.execute(
        "INSERT INTO events (envelope, run_id, sequence, event_id, type, occurred_at, artifact_refs, payload)
         VALUES ('review.kernel/RunEvent@7', 'task:old-work', 0, 'evt00000000000000000000001', 'TaskTransition@9', '2026-01-01T00:00:00Z', '[]', '{}')",
        [],
    )
    .unwrap();
    if let Some(version) = release {
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
            [version],
        )
        .unwrap();
    }
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);
    let _ = std::fs::remove_file(dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(dir.join("events.sqlite-shm"));
}

/// Create a purpose-built AFL Store fixture (`$XDG_STATE_HOME/afl/runs.sqlite`) with one
/// in-flight run awaiting decision approval, cleanly checkpointed without WAL sidecars.
fn make_pending_afl_store(sandbox: &Sandbox, run_id: &str) -> std::path::PathBuf {
    let afl_dir = sandbox.path("state/afl");
    std::fs::create_dir_all(&afl_dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&afl_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let db = afl_dir.join("runs.sqlite");
    {
        let mut store = afl_engine::storage::Store::create(&db).unwrap();
        let header = afl_engine::storage::RunHeader {
            pin_digest: "sha256:fixture".into(),
            bytes: b"{}".to_vec(),
        };
        store.record_run(run_id, &header).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO decisions
             (run_id, frame_key, step_id, nonce, expires_at_ms, choice, op_id, args_jcs, preimage, revoked, denial_receipt)
             VALUES (?1, 'fk1:approve', 'approve', 'n-1', ?2, 'approve', ?3, ?4, ?5, 0, NULL)",
            rusqlite::params![
                run_id,
                i64::MAX,
                afl_engine::approval::STRUCTURAL_DECISION_OP,
                b"{}".as_slice(),
                b"preimage".as_slice(),
            ],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-wal"));
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-shm"));
    db
}

/// Mark the fixture AFL run terminal (succeeded) and clear its pending decision.
fn complete_afl_run(db: &Path, run_id: &str) {
    {
        let mut store = afl_engine::storage::Store::open(db).unwrap();
        store
            .record_checkpoint(
                run_id,
                &afl_engine::storage::FrameKey::new("fk1:$cli_terminal").unwrap(),
                b"{\"schema\":\"afl/cli-terminal@1\"}",
            )
            .unwrap();
    }
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "UPDATE decisions SET revoked = 1 WHERE run_id = ?1",
        [run_id],
    )
    .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);
    let _ = std::fs::remove_file(db.with_file_name("runs.sqlite-wal"));
    let _ = std::fs::remove_file(db.with_file_name("runs.sqlite-shm"));
}

/// Real canonical `af/scenario-store@18` fixture driven through `af scenario validate|start|decide|resume`.
struct ScenarioFixture {
    key: minisign::KeyPair,
    dir: std::path::PathBuf,
    db: std::path::PathBuf,
}

impl ScenarioFixture {
    fn start_waiting(sandbox: &Sandbox, real: &Path, run_id: &str) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = sandbox.path(&format!("scenario-fixture-{run_id}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state_root = sandbox.path("state");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700)).unwrap();

        let key = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let policy = dir.join("policy.json");
        let bundle = dir.join("bundle.json");
        let inputs = dir.join("inputs.json");
        write(
            &policy,
            &serde_json::json!({
                "schema": "af/scenario-policy@8",
                "adapters": {},
                "task_plans": [],
                "task_templates": [],
                "file_roots": [],
                "decision_keys": { "owner": key.pk.to_box().unwrap().into_string() }
            })
            .to_string(),
        );
        std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o600)).unwrap();
        write(&inputs, "{}");
        write(
            &bundle,
            &serde_json::json!({
                "schema": "af/scenario-bundle@12",
                "root": "main",
                "definitions": {
                    "main": {
                        "schema": "af/scenario@12",
                        "inputs": {},
                        "outputs": { "ok": "boolean" },
                        "steps": [{
                            "id": "approve-release",
                            "operation": { "kind": "decision", "owner": "owner" },
                            "inputs": {
                                "subject": { "source": "literal", "value": { "type": "text", "value": "release-1" } },
                                "revision": { "source": "literal", "value": { "type": "text", "value": "head-1" } }
                            },
                            "outputs": { "result": "decision" },
                            "when": null,
                            "max_attempts": 1,
                            "timeout_ms": 120000,
                            "on_timeout": "fail"
                        }],
                        "result": {
                            "ok": { "source": "literal", "value": { "type": "boolean", "value": true } }
                        },
                        "completion": [
                            { "source": "literal", "value": { "type": "boolean", "value": true } }
                        ],
                        "authority": {
                            "task_plans": [],
                            "task_templates": [],
                            "grants": [],
                            "decision_owners": ["owner"]
                        },
                        "limits": {
                            "max_tokens": 2000,
                            "max_wall_ms": 604800000,
                            "max_dispatches": 64
                        }
                    }
                }
            })
            .to_string(),
        );

        let pinned = sandbox
            .command(real)
            .current_dir(&dir)
            .args([
                "scenario",
                "validate",
                "--file",
                bundle.to_str().unwrap(),
                "--authority",
                policy.to_str().unwrap(),
                "--json",
            ])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            pinned.status.success(),
            "scenario validate failed: {}",
            err(&pinned)
        );
        let pinned_doc: serde_json::Value = serde_json::from_slice(&pinned.stdout).unwrap();
        let revision = pinned_doc["revision"].as_str().unwrap();

        let started = sandbox
            .command(real)
            .current_dir(&dir)
            .args([
                "scenario",
                "start",
                run_id,
                "--file",
                bundle.to_str().unwrap(),
                "--authority",
                policy.to_str().unwrap(),
                "--inputs",
                inputs.to_str().unwrap(),
                "--confirm-pin",
                revision,
                "--execute",
                "--json",
            ])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            started.status.success(),
            "scenario start failed: {}",
            err(&started)
        );
        let started_doc: serde_json::Value = serde_json::from_slice(&started.stdout).unwrap();
        assert_eq!(started_doc["status"], "waiting", "{started_doc}");

        let db = sandbox.path("state/af/scenarios/runs/scenarios.sqlite");
        assert!(
            db.is_file(),
            "expected canonical scenarios.sqlite at {db:?}"
        );
        Self { key, dir, db }
    }

    fn complete(&self, sandbox: &Sandbox, real: &Path, run_id: &str) {
        let payload = self.dir.join(format!("{run_id}-payload.bin"));
        let req_out = sandbox
            .command(real)
            .current_dir(&self.dir)
            .args([
                "scenario",
                "decision-payload",
                run_id,
                "--out",
                payload.to_str().unwrap(),
                "--json",
            ])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            req_out.status.success(),
            "decision-payload failed: {}",
            err(&req_out)
        );
        let request: serde_json::Value = serde_json::from_slice(&req_out.stdout).unwrap();
        let bytes = std::fs::read(&payload).unwrap();
        let signature = minisign::sign(
            Some(&self.key.pk),
            &self.key.sk,
            bytes.as_slice(),
            None,
            None,
        )
        .unwrap()
        .into_string();
        let signed = self.dir.join(format!("{run_id}-signed.json"));
        write(
            &signed,
            &serde_json::json!({
                "schema": "af/scenario-signed-decision@1",
                "request": request,
                "signature": signature
            })
            .to_string(),
        );

        let decided = sandbox
            .command(real)
            .current_dir(&self.dir)
            .args([
                "scenario",
                "decide",
                run_id,
                "--file",
                signed.to_str().unwrap(),
                "--json",
            ])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(decided.status.success(), "decide failed: {}", err(&decided));

        let resumed = sandbox
            .command(real)
            .current_dir(&self.dir)
            .args(["scenario", "resume", run_id, "--json"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(resumed.status.success(), "resume failed: {}", err(&resumed));
        let resumed_doc: serde_json::Value = serde_json::from_slice(&resumed.stdout).unwrap();
        assert_eq!(resumed_doc["status"], "succeeded", "{resumed_doc}");
    }
}

/// Compute the default local Task Store path under `sandbox.path("state")` for `repo`.
fn default_task_store_in(sandbox: &Sandbox, repo: &Path) -> std::path::PathBuf {
    let canonical = std::fs::canonicalize(repo).unwrap();
    let digest = common::sha256_hex(canonical.as_os_str().as_encoded_bytes());
    sandbox.path(&format!("state/af/task/local/{}", &digest[..16]))
}

#[test]
fn update_refuses_before_mutation_when_unfinished_work_exists_and_allows_safe_choices() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    // Activate VERSION as the initial managed default before creating unfinished work.
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // 1. Real unfinished AF Task opened by VERSION (without --execute) in a registered Store.
    let fixture_root = sandbox.path("task-fixture");
    std::fs::create_dir_all(&fixture_root).unwrap();
    let (repo, task_state) = crate::task_gc::fixture(&fixture_root);
    let opened = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "start", "--file", "gc-older.json", "--state"])
        .arg(&task_state)
        .arg("--json")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(opened.status.success(), "{}", err(&opened));
    let opened_doc: serde_json::Value = serde_json::from_slice(&opened.stdout).unwrap();
    let plan_id = opened_doc["plan_id"].as_str().unwrap().to_string();

    // 2. Purpose-built unfinished AFL run (pending decision approval) + genuine canonical waiting
    //    Scenario run created through `af scenario start`.
    let afl_db = make_pending_afl_store(&sandbox, "afl-pending-1");
    let scenario = ScenarioFixture::start_waiting(&sandbox, &real, "sc-waiting-1");
    let scenario_db = scenario.db.clone();

    // Snapshot Store digests before attempting any self-management operations.
    let task_db = task_state.join("events.sqlite");
    let task_before = sha256_path(&task_db);
    let afl_before = sha256_path(&afl_db);
    let scenario_before = sha256_path(&scenario_db);

    // `af self status` surfaces active work in human mode and matches `af/self-status@3` in JSON.
    let status_text = sandbox
        .command(&real)
        .args(["self", "status"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(status_text.status.success(), "{}", err(&status_text));
    assert!(
        out(&status_text).contains("active work:")
            && out(&status_text).contains("3 unfinished item(s)")
            && out(&status_text).contains("2 pending approval(s)"),
        "{}",
        out(&status_text)
    );
    let status_json = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(status_json.status.success(), "{}", err(&status_json));
    let status_doc: serde_json::Value = serde_json::from_slice(&status_json.stdout).unwrap();
    crate::schemas::valid(
        &crate::schemas::validator("self-status-v3.json"),
        &status_doc,
    );
    assert_eq!(status_doc["schema"], "af/self-status@3");
    let json_items = status_doc["active_work"]["items"].as_array().unwrap();
    assert_eq!(json_items.len(), 3, "{status_doc}");
    assert!(
        json_items.iter().any(|item| item["id"] == "gc-older")
            && json_items.iter().any(|item| item["id"] == "afl-pending-1")
            && json_items.iter().any(|item| item["id"] == "sc-waiting-1"),
        "{status_doc}"
    );

    // `af self update --check` still reports exit 10 and warns about unfinished work on stderr.
    let check = sandbox
        .command(&real)
        .args(["self", "update", "--check"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert!(out(&check).contains(&newer), "{}", out(&check));
    assert!(
        err(&check).contains("unfinished work detected")
            && err(&check).contains(&format!("af self install {newer}")),
        "{}",
        err(&check)
    );

    // Non-interactive `af self update` MUST refuse BEFORE downloading, installing, or mutating.
    let refused = sandbox
        .command(&real)
        .args(["self", "update"])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", out(&refused));
    let stderr = err(&refused);
    assert!(
        stderr.contains("refusing update")
            && stderr.contains("gc-older")
            && stderr.contains("afl-pending-1")
            && stderr.contains("sc-waiting-1")
            && stderr.contains("2 pending approval(s)")
            && stderr.contains("No implicit Store migration")
            && stderr.contains("Safe choices:")
            && stderr.contains(&format!("1. Finish unfinished work on af {VERSION}"))
            && stderr.contains(&format!(
                "2. Retain af {VERSION} and its Store(s) untouched"
            ))
            && stderr.contains(&format!("af self install {newer}"))
            && stderr.contains(&format!("3. Start af {newer} with fresh state"))
            && stderr.contains("af self rollback")
            && stderr.contains("nothing was changed"),
        "{stderr}"
    );
    assert!(
        !sandbox.versions().join(&newer).exists(),
        "new version must not be installed when refused"
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(sha256_path(&task_db), task_before);
    assert_eq!(sha256_path(&afl_db), afl_before);
    assert_eq!(sha256_path(&scenario_db), scenario_before);
    assert!(!afl_db.with_file_name("runs.sqlite-wal").exists());
    assert!(!afl_db.with_file_name("runs.sqlite-shm").exists());

    // Same-version `af self update --version <VERSION>` MUST also run authoritative Store
    // discovery and refuse fail-closed while unfinished work exists!
    let same_refused = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        same_refused.status.code(),
        Some(1),
        "same-version update must refuse while unfinished work exists: {}",
        out(&same_refused)
    );
    assert!(
        err(&same_refused).contains("refusing update")
            && err(&same_refused).contains("nothing was changed"),
        "{}",
        err(&same_refused)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(sha256_path(&task_db), task_before);

    // Safe Choice (2): `af self install <newer>` installs alongside without moving the default.
    let alongside = sandbox
        .command(&real)
        .args(["self", "install", &newer])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(alongside.status.success(), "{}", err(&alongside));
    assert!(sandbox.versions().join(&newer).join("af").is_file());
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(
        out(&alongside).contains(&format!("default remains af {VERSION}"))
            && out(&alongside).contains("untouched"),
        "{}",
        out(&alongside)
    );

    // Finish all unfinished work on the original VERSION runtime, proving the fixture remained
    // completely usable on its original binary.
    let finished = sandbox
        .command(&real)
        .current_dir(&repo)
        .args([
            "task",
            "run",
            "gc-older",
            "--confirm-plan",
            &plan_id,
            "--state",
        ])
        .arg(&task_state)
        .arg("--json")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(finished.status.success(), "{}", err(&finished));
    let finished_doc: serde_json::Value = serde_json::from_slice(&finished.stdout).unwrap();
    assert_eq!(finished_doc["result"]["acceptance"], "satisfied");
    complete_afl_run(&afl_db, "afl-pending-1");
    scenario.complete(&sandbox, &real, "sc-waiting-1");

    // Once all unfinished work is terminal, same-version update AND upgrade both succeed cleanly.
    let same_idle = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(same_idle.status.success(), "{}", err(&same_idle));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    let updated = sandbox
        .command(&real)
        .args(["self", "update"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(updated.status.success(), "{}", err(&updated));
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
}

#[test]
fn project_pin_conflicts_refuse_before_mutation_for_self_update_and_older_pin_stores() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let old_digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    // Also publish a tampered release to re-verify bad checksum refusal beside active fixtures.
    sandbox.publish("0.8.5", true);
    sandbox.sign("0.8.5", &signer, None);

    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Case 1: Inside a repo pinning uninstalled 0.8.1, `af self update` refuses before mutation.
    let repo = sandbox.pinned_repo("pinned-old", &Sandbox::lock("0.8.1", Some(&old_digest)));
    let refused_update = sandbox
        .command(&real)
        .args(["self", "update"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(
        refused_update.status.code(),
        Some(1),
        "{}",
        out(&refused_update)
    );
    assert!(
        err(&refused_update).contains("project pin conflict")
            && err(&refused_update).contains("pins af 0.8.1, which is not installed")
            && err(&refused_update).contains("af self install 0.8.1")
            && err(&refused_update).contains(&format!("af self install {newer}"))
            && err(&refused_update).contains("nothing was changed"),
        "{}",
        err(&refused_update)
    );
    assert!(!sandbox.versions().join(&newer).exists());
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // Case 2: Inside a repo with a refused nightly pin, `af self update` refuses before mutation.
    let bad_repo = sandbox.pinned_repo(
        "pinned-nightly",
        &Sandbox::lock("0.14.0-nightly.20261029", None),
    );
    let refused_bad = sandbox
        .command(&real)
        .args(["self", "update"])
        .current_dir(&bad_repo)
        .output()
        .unwrap();
    assert_eq!(refused_bad.status.code(), Some(1), "{}", out(&refused_bad));
    assert!(
        err(&refused_bad).contains("project pin conflict")
            && err(&refused_bad).contains("never pinned")
            && err(&refused_bad).contains("nothing was changed"),
        "{}",
        err(&refused_bad)
    );
    assert!(!sandbox.versions().join(&newer).exists());

    // Case 3: Repo pinned to older 0.8.1 (not installed, offline) whose default Task Store was
    // written by 0.8.1: dispatch MUST refuse before execution rather than opening 0.8.1's Store
    // with the newer VERSION binary!
    let old_store = default_task_store_in(&sandbox, &repo);
    make_foreign_task_store(&old_store, Some("0.8.1"));
    let old_db = old_store.join("events.sqlite");
    let before = sha256_path(&old_db);

    let refused_dispatch = sandbox
        .command(&real)
        .args(["task", "list"])
        .current_dir(&repo)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_dispatch.status.code(),
        Some(1),
        "{}",
        out(&refused_dispatch)
    );
    assert!(
        err(&refused_dispatch).contains("was written by af 0.8.1")
            && err(&refused_dispatch).contains("No implicit Store migration")
            && err(&refused_dispatch).contains("af self install 0.8.1")
            && err(&refused_dispatch).contains("--state <new-dir>"),
        "{}",
        err(&refused_dispatch)
    );
    // Byte-for-byte unchanged, no VERSION marker added, no WAL/SHM created.
    assert_eq!(sha256_path(&old_db), before);
    assert!(!old_store.join("events.sqlite-wal").exists());
    assert!(!old_store.join("events.sqlite-shm").exists());

    // Positive control: explicitly targeting fresh state (`--state <new-dir>`) does not conflict
    // with the untouched 0.8.1 Store.
    let fresh_state = sandbox.path("fresh-state");
    let fresh_run = sandbox
        .command(&real)
        .args(["task", "list", "--state"])
        .arg(&fresh_state)
        .current_dir(&repo)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(fresh_run.status.success(), "{}", err(&fresh_run));
    assert_eq!(sha256_path(&old_db), before);

    // Case 4: Bad checksum refusal leaves default, versions, and Stores completely untouched.
    let bad_checksum = sandbox
        .command(&real)
        .args(["self", "install", "0.8.5"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(!bad_checksum.status.success());
    assert!(
        err(&bad_checksum).contains("checksum mismatch"),
        "{}",
        err(&bad_checksum)
    );
    assert!(!sandbox.versions().join("0.8.5").exists());
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(sha256_path(&old_db), before);
}

#[test]
fn rollback_restores_prior_runtime_for_its_store_and_guards_active_current_work() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);

    // Install 0.8.1 first (becomes default), then adopt VERSION and switch default to VERSION.
    let install_old = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_old.status.success(), "{}", err(&install_old));
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));

    let real = sandbox.adopt_real_binary();
    let activate_new = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate_new.status.success(), "{}", err(&activate_new));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // Place a foreign Store owned by 0.8.1 under default task state.
    let old_store = sandbox.path("state/af/task/local/aaaaaaaaaaaaaaaa");
    make_foreign_task_store(&old_store, Some("0.8.1"));
    let old_db = old_store.join("events.sqlite");
    let old_before = sha256_path(&old_db);

    // `remove` and `prune` refuse while 0.8.1 owns state in configured Stores.
    let refused_remove = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(!refused_remove.status.success());
    assert!(
        err(&refused_remove).contains("refusing to remove af 0.8.1"),
        "{}",
        err(&refused_remove)
    );
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );
    let prune = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(prune.status.code(), Some(1), "{}", out(&prune));
    assert!(
        err(&prune).contains("refusing to prune installed releases"),
        "{}",
        err(&prune)
    );
    assert!(
        sandbox.versions().join("0.8.1/af").is_file(),
        "prune must refuse and keep 0.8.1 while foreign Store exists"
    );

    // Add active unfinished work owned by CURRENT (VERSION): rollback AWAY from VERSION must
    // refuse before mutation!
    let afl_db = make_pending_afl_store(&sandbox, "current-afl-run");
    let afl_before = sha256_path(&afl_db);
    let refused_rollback = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_rollback.status.code(),
        Some(1),
        "{}",
        out(&refused_rollback)
    );
    assert!(
        err(&refused_rollback).contains("refusing rollback")
            && err(&refused_rollback).contains("current-afl-run")
            && err(&refused_rollback).contains("nothing was changed"),
        "{}",
        err(&refused_rollback)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(sha256_path(&old_db), old_before);
    assert_eq!(sha256_path(&afl_db), afl_before);

    // Once VERSION's own work completes, rolling back TO 0.8.1 MUST SUCCEED even though 0.8.1's
    // Store is still present, restoring 0.8.1 as default with zero mutation to 0.8.1's Store!
    complete_afl_run(&afl_db, "current-afl-run");
    let rollback = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(rollback.status.success(), "{}", err(&rollback));
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));
    assert!(
        out(&rollback).contains("af 0.8.1 is the default again")
            && out(&rollback).contains("can now continue its 1 unfinished item(s)"),
        "{}",
        out(&rollback)
    );
    assert_eq!(sha256_path(&old_db), old_before);
    assert!(!old_store.join("events.sqlite-wal").exists());
    assert!(!old_store.join("events.sqlite-shm").exists());
}

#[test]
fn uninstall_preserves_stores_by_default_and_purge_refuses_while_unfinished_work_exists() {
    let sandbox = Sandbox::new();
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Create unfinished AFL run + foreign 0.8.1 Task Store.
    let afl_db = make_pending_afl_store(&sandbox, "uninstall-afl-1");
    let foreign_store = sandbox.path("state/af/task/local/bbbbbbbbbbbbbbbb");
    make_foreign_task_store(&foreign_store, Some("0.8.1"));
    let foreign_db = foreign_store.join("events.sqlite");
    let afl_before = sha256_path(&afl_db);
    let foreign_before = sha256_path(&foreign_db);

    // `--purge` MUST refuse before unlinking any binary, symlink, or Store!
    let refused_purge = sandbox
        .command(&real)
        .args(["self", "uninstall", "--purge"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_purge.status.code(),
        Some(1),
        "{}",
        out(&refused_purge)
    );
    assert!(
        err(&refused_purge).contains("purge refused:")
            && err(&refused_purge).contains("uninstall-afl-1"),
        "{}",
        err(&refused_purge)
    );
    assert!(sandbox.versions().join(VERSION).join("af").is_file());
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(sha256_path(&afl_db), afl_before);
    assert_eq!(sha256_path(&foreign_db), foreign_before);

    // Plain `af self uninstall` refuses while a live Store lock is held.
    let lock_path = foreign_store.join("running.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    let _held = nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .expect("lock fixture Store");
    let refused_live = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_live.status.code(),
        Some(1),
        "{}",
        out(&refused_live)
    );
    assert!(
        err(&refused_live).contains("holds a Store lock now"),
        "{}",
        err(&refused_live)
    );
    assert!(sandbox.versions().join(VERSION).join("af").is_file());
    drop(_held);
    std::fs::remove_file(&lock_path).unwrap();

    // Plain `af self uninstall` (without `--purge`) MUST ALSO refuse while unfinished work,
    // foreign-writer Stores, or unreadable/corrupt Stores exist (even with no live lock), because
    // deleting `versions/` would remove the runtime required to resume or resolve them!
    let refused_unfinished = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_unfinished.status.code(),
        Some(1),
        "non-purge uninstall must refuse while unfinished work exists: {}",
        out(&refused_unfinished)
    );
    assert!(
        err(&refused_unfinished).contains("uninstall refused:")
            && err(&refused_unfinished).contains("uninstall-afl-1"),
        "{}",
        err(&refused_unfinished)
    );
    assert!(sandbox.versions().join(VERSION).join("af").is_file());
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(sha256_path(&afl_db), afl_before);
    assert_eq!(sha256_path(&foreign_db), foreign_before);

    // Replace with a corrupt Store (no live lock) -> non-purge `af self uninstall` still refuses!
    std::fs::remove_file(&afl_db).unwrap();
    std::fs::remove_dir_all(&foreign_store).unwrap();
    let corrupt_store = sandbox.path("state/af/task/local/corrupt-uninstall");
    std::fs::create_dir_all(&corrupt_store).unwrap();
    std::fs::write(corrupt_store.join("events.sqlite"), b"corrupt-bytes").unwrap();
    let refused_corrupt = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_corrupt.status.code(),
        Some(1),
        "non-purge uninstall must refuse on corrupt Store: {}",
        out(&refused_corrupt)
    );
    assert!(
        err(&refused_corrupt).contains("uninstall refused:"),
        "{}",
        err(&refused_corrupt)
    );
    assert!(sandbox.versions().join(VERSION).join("af").is_file());
    std::fs::remove_dir_all(&corrupt_store).unwrap();

    // Once only clean/idle Stores remain, plain `af self uninstall` removes binaries & symlink
    // while preserving config, state, cache, and completed Stores untouched.
    let idle_store = sandbox.path("state/af/task/local/idle-preserved");
    std::fs::create_dir_all(idle_store.join("cas/objects")).unwrap();
    drop(af_store::EventStore::open(idle_store.join("events.sqlite")).unwrap());
    let _ = std::fs::remove_file(idle_store.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(idle_store.join("events.sqlite-shm"));
    let idle_before = sha256_path(&idle_store.join("events.sqlite"));

    let uninstalled = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(uninstalled.status.success(), "{}", err(&uninstalled));
    assert!(
        out(&uninstalled).contains("kept config, state, and cache"),
        "{}",
        out(&uninstalled)
    );
    assert!(!sandbox.versions().exists());
    assert!(std::fs::symlink_metadata(sandbox.path("bin/af")).is_err());
    assert_eq!(sha256_path(&idle_store.join("events.sqlite")), idle_before);
}

#[test]
fn wal_present_foreign_stores_never_create_shm_on_status_or_update() {
    use std::os::unix::fs::PermissionsExt as _;

    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.14.0", false);
    sandbox.sign("0.14.0", &signer, None);

    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let install_014 = sandbox
        .command(&real)
        .args(["self", "install", "0.14.0"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_014.status.success(), "{}", err(&install_014));

    let list_dir = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    // 1. WAL-present, SHM-absent foreign Task Store (0.15.0).
    let task_015 = sandbox.path("state/af/task/local/wal0150000000000");
    make_foreign_task_store(&task_015, Some("0.15.0"));
    std::fs::write(task_015.join("events.sqlite-wal"), vec![0x37u8; 4096]).unwrap();
    assert!(!task_015.join("events.sqlite-shm").exists());

    // 2. WAL-present, SHM-absent foreign Task Store (0.14.0) inside a read-only (0500) dir.
    let task_014 = sandbox.path("state/af/task/local/wal0140000000000");
    make_foreign_task_store(&task_014, Some("0.14.0"));
    std::fs::write(task_014.join("events.sqlite-wal"), vec![0x37u8; 4096]).unwrap();
    assert!(!task_014.join("events.sqlite-shm").exists());

    // 3. WAL-present, SHM-absent foreign AFL Store (afl/store@24).
    let afl_dir = sandbox.path("state/afl");
    std::fs::create_dir_all(&afl_dir).unwrap();
    let afl_db = afl_dir.join("runs.sqlite");
    {
        let conn = rusqlite::Connection::open(&afl_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE store_identity (format TEXT PRIMARY KEY, revision INTEGER NOT NULL);
             INSERT INTO store_identity VALUES ('afl/store@24', 0);
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-shm"));
    std::fs::write(afl_dir.join("runs.sqlite-wal"), vec![0x37u8; 4096]).unwrap();
    assert!(!afl_dir.join("runs.sqlite-shm").exists());

    let entries_015_before = list_dir(&task_015);
    let entries_014_before = list_dir(&task_014);
    let entries_afl_before = list_dir(&afl_dir);
    let digests_before = (
        sha256_path(&task_015.join("events.sqlite")),
        sha256_path(&task_015.join("events.sqlite-wal")),
        sha256_path(&task_014.join("events.sqlite")),
        sha256_path(&task_014.join("events.sqlite-wal")),
        sha256_path(&afl_db),
        sha256_path(&afl_dir.join("runs.sqlite-wal")),
    );

    // Make the 0.14.0 Store directory read-only (`0500`) to prove provenance survives strictly
    // immutable reads without needing write permission for `-shm`.
    std::fs::set_permissions(&task_014, std::fs::Permissions::from_mode(0o500)).unwrap();

    let status = sandbox
        .command(&real)
        .args(["self", "status"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    let status_json = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    let refused_update = sandbox
        .command(&real)
        .args(["self", "update", "--version", &newer])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let refused_remove = sandbox
        .command(&real)
        .args(["self", "remove", "0.14.0"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();

    // Always restore directory permissions before assertions so TempDir cleans up cleanly.
    std::fs::set_permissions(&task_014, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(status.status.success(), "{}", err(&status));
    assert!(out(&status).contains("active work:"), "{}", out(&status));
    assert!(status_json.status.success(), "{}", err(&status_json));
    let status_doc: serde_json::Value = serde_json::from_slice(&status_json.stdout).unwrap();
    assert!(
        status_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "uncheckpointed-wal"
                && item["writer_release"].is_null()
                && item["state"]
                    .as_str()
                    .is_some_and(|s| s.contains("af 0.14.0"))),
        "0.14.0 checkpointed header must survive 0500 immutable scan with conservative null owner: {status_doc}"
    );
    assert_eq!(
        refused_update.status.code(),
        Some(1),
        "{}",
        out(&refused_update)
    );
    assert!(
        !refused_remove.status.success()
            && err(&refused_remove).contains("refusing to remove af 0.14.0"),
        "0.14.0 must remain protected while WAL-bearing Store exists: {}",
        err(&refused_remove)
    );

    assert_eq!(list_dir(&task_015), entries_015_before);
    assert_eq!(list_dir(&task_014), entries_014_before);
    assert_eq!(list_dir(&afl_dir), entries_afl_before);
    assert!(!task_015.join("events.sqlite-shm").exists());
    assert!(!task_014.join("events.sqlite-shm").exists());
    assert!(!afl_dir.join("runs.sqlite-shm").exists());
    assert_eq!(
        (
            sha256_path(&task_015.join("events.sqlite")),
            sha256_path(&task_015.join("events.sqlite-wal")),
            sha256_path(&task_014.join("events.sqlite")),
            sha256_path(&task_014.join("events.sqlite-wal")),
            sha256_path(&afl_db),
            sha256_path(&afl_dir.join("runs.sqlite-wal")),
        ),
        digests_before
    );
}

#[test]
fn real_rollback_from_newer_binary_handles_prior_afl_and_scenario_stores() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);

    // Adopt VERSION (0.16.0) as default and install `<newer>` (0.17.0) beside it.
    let real = sandbox.adopt_real_binary();
    let activate_old = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate_old.status.success(), "{}", err(&activate_old));
    let install_new = sandbox
        .command(&real)
        .args(["self", "install", &newer])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_new.status.success(), "{}", err(&install_new));

    let switch_default_to_newer = |sb: &Sandbox, at_old: &str, at_new: &str| {
        write(
            &sb.path("state/af/self.toml"),
            &format!(
                "[[activations]]\nversion = \"{VERSION}\"\nat = \"{at_old}\"\n\n\
                 [[activations]]\nversion = \"{newer}\"\nat = \"{at_new}\"\n"
            ),
        );
        let link = sb.path("bin/af");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(sb.versions().join(&newer).join("af"), &link).unwrap();
    };

    // Case 2A: Same-schema AFL runs (`afl/store@38`) have no durable writer-release column, so a
    // run started via an alongside `AF_VERSION=<other>` binary while `VERSION` was still default
    // (or started while `<newer>` was default) MUST NOT be guessed from activation history or
    // mtime: non-interactive rollback MUST refuse, `remove <VERSION>` MUST refuse, and `prune`
    // MUST conservatively retain `<VERSION>`!
    let afl_db = make_pending_afl_store(&sandbox, "af-version-selected-afl-run");
    let afl_before = sha256_path(&afl_db);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let now_iso = |offset_secs: i64| -> String {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + offset_secs;
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', ?1, 'unixepoch')",
            [secs],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    // Even though `afl_db` predates `<newer>`'s activation, `AF_VERSION=<newer>` could have
    // started it before `<newer>` became default: rollback MUST refuse without confirmation!
    switch_default_to_newer(&sandbox, &now_iso(-120), &now_iso(0));

    let refused_2a_pre = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_2a_pre.status.code(),
        Some(1),
        "rollback must refuse unproven-writer AFL run (could have been started via AF_VERSION): {}",
        out(&refused_2a_pre)
    );
    assert!(
        err(&refused_2a_pre).contains("refusing rollback")
            && err(&refused_2a_pre).contains("af-version-selected-afl-run"),
        "{}",
        err(&refused_2a_pre)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    assert_eq!(sha256_path(&afl_db), afl_before);

    // Likewise, if `AF_VERSION=<VERSION>` starts an AFL run AFTER `<newer>` became default,
    // `af self remove <VERSION>` and `af self prune` MUST conservatively protect `<VERSION>`!
    switch_default_to_newer(&sandbox, &now_iso(-120), &now_iso(-5));
    std::thread::sleep(std::time::Duration::from_millis(20));
    let _ = std::fs::remove_file(&afl_db);
    let post_afl_db = make_pending_afl_store(&sandbox, "af-version-old-post-switch-run");

    let refused_remove = sandbox
        .command(&real)
        .args(["self", "remove", VERSION])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .output()
        .unwrap();
    assert_eq!(
        refused_remove.status.code(),
        Some(1),
        "{}",
        out(&refused_remove)
    );
    assert!(
        err(&refused_remove).contains(&format!("refusing to remove af {VERSION}")),
        "{}",
        err(&refused_remove)
    );
    assert!(sandbox.versions().join(VERSION).join("af").is_file());

    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );
    let prune = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .output()
        .unwrap();
    assert_eq!(prune.status.code(), Some(1), "{}", out(&prune));
    assert!(
        err(&prune).contains("refusing to prune installed releases"),
        "{}",
        err(&prune)
    );
    assert!(
        sandbox.versions().join(VERSION).join("af").is_file(),
        "prune must refuse and keep {VERSION} while unproven-writer AFL work exists"
    );

    let refused_2a = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(refused_2a.status.code(), Some(1), "{}", out(&refused_2a));
    assert!(
        err(&refused_2a).contains("refusing rollback")
            && err(&refused_2a).contains("af-version-old-post-switch-run"),
        "{}",
        err(&refused_2a)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    let _ = std::fs::remove_file(&post_afl_db);

    // Case 2B: Old-schema AFL Store (`afl/store@24`), EVEN WITH a plausible single-writer
    // `store_writers` table naming `VERSION`, MUST conservatively block non-interactive rollback
    // `<newer> -> VERSION`, `remove VERSION`, and `prune` because foreign AFL formats have no
    // admitted provenance contract!
    {
        let conn = rusqlite::Connection::open(&afl_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE store_identity (format TEXT PRIMARY KEY, revision INTEGER NOT NULL);
             INSERT INTO store_identity VALUES ('afl/store@24', 0);
             CREATE TABLE store_writers (af_version TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
            [VERSION],
        )
        .unwrap();
    }
    let old_afl_before = sha256_path(&afl_db);
    switch_default_to_newer(&sandbox, "2026-12-28T00:00:00Z", "2026-12-29T00:00:00Z");
    let refused_2b = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_2b.status.code(),
        Some(1),
        "old-schema AFL Store (even with store_writers) must block non-interactive rollback: {}",
        out(&refused_2b)
    );
    assert!(
        err(&refused_2b).contains("refusing rollback") && err(&refused_2b).contains("afl/store@24"),
        "{}",
        err(&refused_2b)
    );
    let refused_2b_rm = sandbox
        .command(&real)
        .args(["self", "remove", VERSION])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .output()
        .unwrap();
    assert_eq!(
        refused_2b_rm.status.code(),
        Some(1),
        "{}",
        out(&refused_2b_rm)
    );
    assert!(
        err(&refused_2b_rm).contains(&format!("refusing to remove af {VERSION}")),
        "{}",
        err(&refused_2b_rm)
    );
    let prune_2b = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .output()
        .unwrap();
    assert_eq!(prune_2b.status.code(), Some(1), "{}", out(&prune_2b));
    assert!(
        err(&prune_2b).contains("refusing to prune installed releases"),
        "{}",
        err(&prune_2b)
    );
    assert!(
        sandbox.versions().join(VERSION).join("af").is_file(),
        "prune must refuse and protect {VERSION} when foreign AFL Store exists"
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    assert_eq!(sha256_path(&afl_db), old_afl_before);
    let _ = std::fs::remove_file(&afl_db);

    // Case 2C: Genuine canonically validated Scenario Store (`af/scenario-store@18`, created by
    // VERSION while VERSION is default) proves ownership by VERSION, MUST NOT block rollback
    // `<newer> -> VERSION`, and reports restoration for VERSION.
    let reset_2c = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(reset_2c.status.success(), "{}", err(&reset_2c));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    let scenario_2c = ScenarioFixture::start_waiting(&sandbox, &real, "sc-canonical-rollback");
    let sc_before = sha256_path(&scenario_2c.db);
    switch_default_to_newer(&sandbox, "2026-12-28T00:00:00Z", "2026-12-29T00:00:00Z");
    let rollback_2c = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        rollback_2c.status.success(),
        "rollback over canonical VERSION Scenario Store failed: {}",
        err(&rollback_2c)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(
        out(&rollback_2c).contains("can now continue its 1 unfinished item(s)"),
        "{}",
        out(&rollback_2c)
    );
    assert_eq!(sha256_path(&scenario_2c.db), sc_before);

    // Case 2D: Foreign/missing `scenario-owner` with a document claiming `writer_version = VERSION`
    // (unvalidated format!) MUST NOT be treated as proven ownership: rollback, `remove`, and
    // `prune` MUST all conservatively block with unknown ownership!
    let runs_dir = sandbox.path("state/af/scenarios/runs");
    let sc_db = runs_dir.join("scenarios.sqlite");
    for (case_name, marker, body) in [
        (
            "foreign-marker-claims-rollback-target",
            Some("af/scenario-store@15\n"),
            serde_json::json!({
                "schema": "af/scenario-store@15",
                "writer_version": VERSION,
                "runs": { "sc-old": { "status": "waiting" } }
            })
            .to_string(),
        ),
        (
            "missing-marker-claims-rollback-target",
            None,
            serde_json::json!({ "writer_version": VERSION }).to_string(),
        ),
        (
            "current-marker-foreign-writer-paused",
            Some("af/scenario-store@18\n"),
            serde_json::json!({
                "schema": "af/scenario-store@18",
                "writer_version": VERSION,
                "runs": { "sc-paused": { "status": "paused" } },
                "drivers": {},
                "run_capacity": {},
                "ants": {},
                "roadmaps": {}
            })
            .to_string(),
        ),
    ] {
        let _ = std::fs::remove_file(runs_dir.join("scenario-owner"));
        if let Some(m) = marker {
            std::fs::write(runs_dir.join("scenario-owner"), m).unwrap();
        }
        let _ = std::fs::remove_file(&sc_db);
        {
            let conn = rusqlite::Connection::open(&sc_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
            )
            .unwrap();
            let digest = af_scenario::contract::digest(body.as_bytes());
            conn.execute(
                "INSERT INTO journal VALUES (1, ?1, ?2)",
                rusqlite::params![body, digest],
            )
            .unwrap();
        }
        switch_default_to_newer(&sandbox, "2026-12-28T00:00:00Z", "2026-12-29T00:00:00Z");

        let refused_rb = sandbox
            .command(&real)
            .args(["self", "rollback"])
            .current_dir(sandbox.path("home"))
            .env("AF_TEST_RUNNING_VERSION", &newer)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            refused_rb.status.code(),
            Some(1),
            "{case_name} must block rollback: {}",
            out(&refused_rb)
        );
        assert!(
            err(&refused_rb).contains("refusing rollback")
                && err(&refused_rb).contains("scenarios.sqlite"),
            "{case_name}: {}",
            err(&refused_rb)
        );
        assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

        let refused_rm = sandbox
            .command(&real)
            .args(["self", "remove", VERSION])
            .current_dir(sandbox.path("home"))
            .env("AF_TEST_RUNNING_VERSION", &newer)
            .output()
            .unwrap();
        assert_eq!(
            refused_rm.status.code(),
            Some(1),
            "{case_name} must block remove: {}",
            out(&refused_rm)
        );
        assert!(
            err(&refused_rm).contains(&format!("refusing to remove af {VERSION}")),
            "{case_name}: {}",
            err(&refused_rm)
        );

        let prune_res = sandbox
            .command(&real)
            .args(["self", "prune"])
            .current_dir(sandbox.path("home"))
            .env("AF_TEST_RUNNING_VERSION", &newer)
            .output()
            .unwrap();
        assert_eq!(prune_res.status.code(), Some(1), "{}", out(&prune_res));
        assert!(
            err(&prune_res).contains("refusing to prune installed releases"),
            "{case_name}: {}",
            err(&prune_res)
        );
        assert!(
            sandbox.versions().join(VERSION).join("af").is_file(),
            "{case_name}: prune must refuse and retain {VERSION}"
        );
    }

    // Case 2E: Missing/foreign `scenario-owner` combined with a corrupt Scenario journal MUST
    // NOT be suppressed during rollback!
    let _ = std::fs::remove_file(runs_dir.join("scenario-owner"));
    let _ = std::fs::remove_file(&sc_db);
    {
        let conn = rusqlite::Connection::open(&sc_db).unwrap();
        conn.execute_batch("CREATE TABLE journal (id INTEGER PRIMARY KEY, broken TEXT);")
            .unwrap();
    }
    switch_default_to_newer(&sandbox, "2026-12-28T00:00:00Z", "2026-12-29T00:00:00Z");
    let refused_2e = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_2e.status.code(),
        Some(1),
        "corrupt Scenario journal with missing marker must block rollback: {}",
        out(&refused_2e)
    );
    assert!(
        err(&refused_2e).contains("refusing rollback")
            && err(&refused_2e).contains("scenarios.sqlite"),
        "{}",
        err(&refused_2e)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
}

#[test]
fn live_afl_subrun_lock_blocks_uninstall_and_update() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);

    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Hold `runs.sqlite-afl-subrun` even before `runs.sqlite` exists.
    let afl_dir = sandbox.path("state/afl");
    std::fs::create_dir_all(&afl_dir).unwrap();
    let subrun_lock = afl_dir.join("runs.sqlite-afl-subrun");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&subrun_lock)
        .unwrap();
    let guard = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .expect("hold AFL subrun lock");

    let refused_uninstall = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_uninstall.status.code(),
        Some(1),
        "{}",
        out(&refused_uninstall)
    );
    assert!(
        err(&refused_uninstall).contains("holds a Store lock now"),
        "{}",
        err(&refused_uninstall)
    );
    assert!(sandbox.versions().join(VERSION).join("af").is_file());
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    let refused_update = sandbox
        .command(&real)
        .args(["self", "update", "--version", &newer])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_update.status.code(),
        Some(1),
        "{}",
        out(&refused_update)
    );
    assert!(
        err(&refused_update).contains("runs.sqlite-afl-subrun")
            && err(&refused_update).contains("nothing was changed"),
        "{}",
        err(&refused_update)
    );
    assert!(!sandbox.versions().join(&newer).exists());

    drop(guard);
    let ok_uninstall = sandbox
        .command(&real)
        .args(["self", "uninstall"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(ok_uninstall.status.success(), "{}", err(&ok_uninstall));
}

#[test]
fn nightly_channel_refusal_prints_valid_safe_choices_never_invalid_install_tag() {
    let keys = tempfile::tempdir().unwrap();
    let release = Signer::new(&keys.path().join("release"));
    let nightly = Signer::new(&keys.path().join("nightly"));
    let sandbox = Sandbox::new().with_key(&release);
    let nightly_tag = "nightly-2026.12.29";
    let nightly_ver = format!("{}-nightly.20261229", next_release_version());
    sandbox.publish_nightly(nightly_tag, &nightly_ver);
    sandbox.sign_tag(nightly_tag, &nightly, None);

    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    let _afl_db = make_pending_afl_store(&sandbox, "nightly-blocker-run");
    let refused = sandbox
        .command(&real)
        .args(["self", "channel", "nightly"])
        .current_dir(sandbox.path("home"))
        .env("AF_NIGHTLY_KEY", &nightly.public_key_file)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", out(&refused));
    let stderr = err(&refused);
    assert!(
        !stderr.contains("af self install nightly-") && !stderr.contains("AF_VERSION=nightly-"),
        "nightly refusal emitted invalid install/env command:\n{stderr}"
    );
    assert!(
        stderr.contains("af self channel nightly --no-update")
            && stderr.contains("nothing was changed"),
        "{stderr}"
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // Executing the exact printed safe choice succeeds without mutating the default binary.
    let no_update = sandbox
        .command(&real)
        .args(["self", "channel", "nightly", "--no-update"])
        .current_dir(sandbox.path("home"))
        .env("AF_NIGHTLY_KEY", &nightly.public_key_file)
        .output()
        .unwrap();
    assert!(no_update.status.success(), "{}", err(&no_update));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
}

#[test]
fn status_text_and_json_next_action_agree_across_idle_foreign_and_active_stores() {
    let sandbox = Sandbox::new();
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    let pre = format!("{}-rc.1", next_release_version());
    let expected_action = format!("af self install {pre}");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache_path = sandbox.path("cache/af/self/latest.toml");
    write(
        &cache_path,
        &format!(
            "schema = \"af/self-check@4\"\n\
             checked_at_epoch = {now}\n\
             latest = \"{VERSION}\"\n\
             latest_prerelease = \"{pre}\"\n\
             channel = \"stable\"\n"
        ),
    );

    // Case 0: Idle sandbox (zero blocking Stores) -> text and JSON BOTH keep `af self update --rc`.
    let text_0 = sandbox
        .command(&real)
        .args(["self", "status"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    let json_0 = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(text_0.status.success(), "{}", err(&text_0));
    assert!(json_0.status.success(), "{}", err(&json_0));
    let doc_0: serde_json::Value = serde_json::from_slice(&json_0.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &doc_0);
    assert_eq!(doc_0["schema"], "af/self-status@3");
    assert_eq!(doc_0["next_action"].as_str(), Some("af self update --rc"));
    assert!(doc_0["active_work"]["items"].as_array().unwrap().is_empty());
    assert!(
        out(&text_0).contains(&format!("(you run {VERSION}: af self update --rc)")),
        "{}",
        out(&text_0)
    );

    // Case A: Foreign 0.14.0 Store exists (whose finished state cannot be proven without opening
    // it under a newer binary) -> blocks `af self update --rc`, so text and JSON BOTH steer
    // identically to `af self install <pre>`.
    let foreign_014 = sandbox.path("state/af/task/local/foreign014000000");
    make_foreign_task_store(&foreign_014, Some("0.14.0"));
    let text_a = sandbox
        .command(&real)
        .args(["self", "status"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    let json_a = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(text_a.status.success(), "{}", err(&text_a));
    assert!(json_a.status.success(), "{}", err(&json_a));
    let doc_a: serde_json::Value = serde_json::from_slice(&json_a.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &doc_a);
    assert_eq!(doc_a["schema"], "af/self-status@3");
    assert_eq!(
        doc_a["next_action"].as_str(),
        Some(expected_action.as_str())
    );
    assert_eq!(
        doc_a["active_work"]["items"].as_array().unwrap().len(),
        1,
        "{doc_a}"
    );
    assert_eq!(
        doc_a["active_work"]["items"][0]["writer_release"].as_str(),
        Some("0.14.0")
    );
    assert!(
        out(&text_a).contains(&format!("(you run {VERSION}: {expected_action})")),
        "{}",
        out(&text_a)
    );

    // Case B: Adding an unproven-writer AFL run keeps text and JSON aligned on
    // `af self install <pre>` and lists both items in JSON `active_work`.
    let _afl_db = make_pending_afl_store(&sandbox, "status-parity-run");
    let text_b = sandbox
        .command(&real)
        .args(["self", "status"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    let json_b = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(text_b.status.success(), "{}", err(&text_b));
    assert!(json_b.status.success(), "{}", err(&json_b));
    let doc_b: serde_json::Value = serde_json::from_slice(&json_b.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &doc_b);
    assert_eq!(
        doc_b["next_action"].as_str(),
        Some(expected_action.as_str())
    );
    let items_b = doc_b["active_work"]["items"].as_array().unwrap();
    assert_eq!(items_b.len(), 2, "{doc_b}");
    assert!(
        items_b
            .iter()
            .any(|item| item["id"] == "status-parity-run" && item["writer_release"].is_null()),
        "{doc_b}"
    );
    assert!(
        out(&text_b).contains(&format!("(you run {VERSION}: {expected_action})")),
        "{}",
        out(&text_b)
    );
    assert!(out(&text_b).contains("active work:"), "{}", out(&text_b));

    // Case C: Plain stable update without pre-release keeps `next_action = null`.
    write(
        &cache_path,
        &format!(
            "schema = \"af/self-check@4\"\n\
             checked_at_epoch = {now}\n\
             latest = \"{}\"\n\
             channel = \"stable\"\n",
            next_release_version()
        ),
    );
    let json_c = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(json_c.status.success(), "{}", err(&json_c));
    let doc_c: serde_json::Value = serde_json::from_slice(&json_c.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &doc_c);
    assert!(doc_c["next_action"].is_null(), "{doc_c}");
}

#[test]
fn corrupt_scenario_journal_and_discovery_failures_block_mutations_and_purge() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);

    // Install 0.8.1 first (activation 1), then adopt VERSION (activation 2, active default).
    let install_old = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_old.status.success(), "{}", err(&install_old));
    let real = sandbox.adopt_real_binary();
    let activate_cur = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate_cur.status.success(), "{}", err(&activate_cur));
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );

    // Case 1: Corrupt Scenario journal DB behind valid `scenario-owner` marker MUST NOT be
    // treated as empty: `status --json`, `update`, `rollback`, `remove`, `prune`, and
    // `uninstall --purge` all fail closed and leave the Store untouched.
    let sc_runs = sandbox.path("state/af/scenarios/runs");
    std::fs::create_dir_all(&sc_runs).unwrap();
    af_store::EventStore::open(sandbox.path("state/af/scenarios/events.sqlite")).unwrap();
    std::fs::write(sc_runs.join("scenario-owner"), "af/scenario-store@18\n").unwrap();
    let sc_db = sc_runs.join("scenarios.sqlite");
    {
        let conn = rusqlite::Connection::open(&sc_db).unwrap();
        conn.execute_batch("CREATE TABLE journal (id INTEGER PRIMARY KEY, broken TEXT);")
            .unwrap();
    }
    let sc_before = sha256_path(&sc_db);

    let status_json = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(status_json.status.success(), "{}", err(&status_json));
    let doc: serde_json::Value = serde_json::from_slice(&status_json.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &doc);
    assert!(
        doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "scenarios.sqlite"
                && item["kind"] == "unreadable_store"
                && item["writer_release"].is_null()),
        "{doc}"
    );

    for (args, expected) in [
        (
            &["self", "update", "--version", newer.as_str()][..],
            "refusing update",
        ),
        (&["self", "rollback"][..], "refusing rollback"),
        (&["self", "remove", "0.8.1"][..], "refusing to remove"),
        (
            &["self", "prune"][..],
            "refusing to prune installed releases",
        ),
        (&["self", "uninstall", "--purge"][..], "purge refused:"),
    ] {
        let out_res = sandbox
            .command(&real)
            .args(args)
            .current_dir(sandbox.path("home"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            out_res.status.code(),
            Some(1),
            "{args:?}: {}",
            out(&out_res)
        );
        assert!(
            err(&out_res).contains(expected),
            "{args:?}: {}",
            err(&out_res)
        );
    }
    assert!(
        sandbox.versions().join("0.8.1/af").is_file(),
        "prune must refuse and retain 0.8.1 while corrupt Scenario Store exists"
    );
    assert_eq!(sha256_path(&sc_db), sc_before);

    // Case 1b-1f: Missing row 1, tampered checksum, shallow non-canonical `{"status":"succeeded"}`,
    // unrecognized status (`paused`) on VERSION, and foreign-`writer_version` (`0.8.1`) with
    // `"paused"` MUST each fail closed across `status --json`, `update`, `rollback`, `remove`,
    // `prune`, and `uninstall --purge`!
    for (case_name, setup_sql) in [
        ("missing-row-1", None),
        (
            "tampered-checksum",
            Some((
                serde_json::json!({
                    "schema": "af/scenario-store@18",
                    "writer_version": VERSION,
                    "runs": { "sc-tampered": { "status": "succeeded" } }
                })
                .to_string(),
                af_scenario::contract::digest(b"stale-original-document"),
            )),
        ),
        (
            "shallow-terminal-run",
            Some({
                let doc = serde_json::json!({
                    "schema": "af/scenario-store@18",
                    "writer_version": VERSION,
                    "runs": { "sc-shallow": { "status": "succeeded" } },
                    "drivers": {},
                    "run_capacity": {},
                    "ants": {},
                    "roadmaps": {}
                })
                .to_string();
                let digest = af_scenario::contract::digest(doc.as_bytes());
                (doc, digest)
            }),
        ),
        (
            "unrecognized-status",
            Some({
                let doc = serde_json::json!({
                    "schema": "af/scenario-store@18",
                    "writer_version": VERSION,
                    "runs": { "sc-weird": { "status": "paused" } },
                    "drivers": {},
                    "run_capacity": {},
                    "ants": {},
                    "roadmaps": {}
                })
                .to_string();
                let digest = af_scenario::contract::digest(doc.as_bytes());
                (doc, digest)
            }),
        ),
        (
            "foreign-writer-paused",
            Some({
                let doc = serde_json::json!({
                    "schema": "af/scenario-store@18",
                    "writer_version": "0.8.1",
                    "runs": { "sc-foreign-paused": { "status": "paused" } },
                    "drivers": {},
                    "run_capacity": {},
                    "ants": {},
                    "roadmaps": {}
                })
                .to_string();
                let digest = af_scenario::contract::digest(doc.as_bytes());
                (doc, digest)
            }),
        ),
    ] {
        let _ = std::fs::remove_file(&sc_db);
        {
            let conn = rusqlite::Connection::open(&sc_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
            )
            .unwrap();
            if let Some((doc, digest)) = setup_sql {
                conn.execute(
                    "INSERT INTO journal VALUES (1, ?1, ?2)",
                    rusqlite::params![doc, digest],
                )
                .unwrap();
            }
        }
        let st = sandbox
            .command(&real)
            .args(["self", "status", "--json"])
            .current_dir(sandbox.path("home"))
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(st.status.success(), "{case_name}: {}", err(&st));
        let st_doc: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
        assert!(
            st_doc["active_work"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == "scenarios.sqlite"
                    && item["kind"] == "unreadable_store"
                    && item["writer_release"].is_null()),
            "{case_name}: {st_doc}"
        );

        for (args, expected) in [
            (
                &["self", "update", "--version", newer.as_str()][..],
                "refusing update",
            ),
            (&["self", "rollback"][..], "refusing rollback"),
            (&["self", "remove", "0.8.1"][..], "refusing to remove"),
            (
                &["self", "prune"][..],
                "refusing to prune installed releases",
            ),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .args(args)
                .current_dir(sandbox.path("home"))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{case_name} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(expected),
                "{case_name} {args:?}: {}",
                err(&res)
            );
        }
        assert!(
            sandbox.versions().join("0.8.1/af").is_file(),
            "{case_name}: prune must refuse and retain 0.8.1"
        );
    }

    // Case 1g/1h/1i: Symlinked `runs/scenarios.sqlite`, directory `runs/scenarios.sqlite`, and
    // partially-initialized Store (`scenario-owner` + `runs/` present, `scenarios.sqlite` missing)
    // MUST each block `remove`, `prune`, and `uninstall --purge`!
    let dummy_target = sandbox.path("dummy-target.sqlite");
    std::fs::write(&dummy_target, b"").unwrap();
    for case_name in ["symlink-db", "dir-db", "missing-db-with-owner"] {
        let _ = std::fs::remove_dir_all(sandbox.path("state/af/scenarios"));
        std::fs::create_dir_all(&sc_runs).unwrap();
        std::fs::write(sc_runs.join("scenario-owner"), "af/scenario-store@18\n").unwrap();
        match case_name {
            "symlink-db" => std::os::unix::fs::symlink(&dummy_target, &sc_db).unwrap(),
            "dir-db" => std::fs::create_dir_all(&sc_db).unwrap(),
            "missing-db-with-owner" => {}
            _ => unreachable!(),
        }
        for (args, expected) in [
            (&["self", "remove", "0.8.1"][..], "refusing to remove"),
            (
                &["self", "prune"][..],
                "refusing to prune installed releases",
            ),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .args(args)
                .current_dir(sandbox.path("home"))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{case_name} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(expected),
                "{case_name} {args:?}: {}",
                err(&res)
            );
        }
        assert!(
            sandbox.versions().join("0.8.1/af").is_file(),
            "{case_name}: prune must refuse and retain 0.8.1"
        );
    }
    std::fs::remove_dir_all(sandbox.path("state/af/scenarios")).unwrap();

    // Case 2: Invalid `workspaces.toml` (`version = 2` AND truncated `version = 1` without
    // `workspaces`) MUST fail closed across `update`, `remove`, `prune`, and `uninstall --purge`.
    for (case_name, ws_body) in [
        ("v2-workspaces", "version = 2\nworkspaces = []\n"),
        ("truncated-v1", "version = 1\n"),
    ] {
        let ws_file = sandbox.path("state/af/project/p-strict/workspaces.toml");
        write(&ws_file, ws_body);
        for (args, expected) in [
            (
                &["self", "update", "--version", newer.as_str()][..],
                "workspaces.toml",
            ),
            (&["self", "remove", "0.8.1"][..], "refusing to remove"),
            (
                &["self", "prune"][..],
                "refusing to prune installed releases",
            ),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .args(args)
                .current_dir(sandbox.path("home"))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{case_name} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(expected),
                "{case_name} {args:?}: {}",
                err(&res)
            );
        }
        std::fs::remove_dir_all(sandbox.path("state/af/project/p-strict")).unwrap();
    }

    // Case 3: Multi-writer Task Store (written by BOTH `0.8.1` and `VERSION`) MUST NOT assign
    // ownership solely to the last recorded writer (`VERSION`), so `remove 0.8.1` and `prune`
    // MUST protect `0.8.1`!
    let multi_dir = sandbox.path("state/af/task/local/multiwriter00001");
    make_foreign_task_store(&multi_dir, Some("0.8.1"));
    {
        let conn = rusqlite::Connection::open(multi_dir.join("events.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
            [VERSION],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(multi_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(multi_dir.join("events.sqlite-shm"));
    let refused_multi_remove = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_multi_remove.status.code(),
        Some(1),
        "{}",
        out(&refused_multi_remove)
    );
    assert!(
        err(&refused_multi_remove).contains("refusing to remove af 0.8.1"),
        "{}",
        err(&refused_multi_remove)
    );
    let prune_multi = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(prune_multi.status.code(), Some(1), "{}", out(&prune_multi));
    assert!(
        err(&prune_multi).contains("refusing to prune installed releases"),
        "{}",
        err(&prune_multi)
    );
    assert!(
        sandbox.versions().join("0.8.1/af").is_file(),
        "prune must refuse and protect earlier writer 0.8.1 of a multi-writer Store"
    );
    std::fs::remove_dir_all(&multi_dir).unwrap();

    // Case 3b: Existing `events.sqlite` containing unrelated tables (no `events` or
    // `store_writers` table) AND an empty Task Store with a symlinked `-wal` sidecar pointing to
    // a non-empty WAL MUST both report `UnreadableStore { writer_release: null }` and block
    // mutations + purge!
    let unrelated_dir = sandbox.path("state/af/task/local/unrelated0000001");
    std::fs::create_dir_all(&unrelated_dir).unwrap();
    {
        let conn = rusqlite::Connection::open(unrelated_dir.join("events.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE scratch (id INTEGER PRIMARY KEY, label TEXT);
             INSERT INTO scratch VALUES (1, 'foreign');",
        )
        .unwrap();
    }
    let st_unrel = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(st_unrel.status.success(), "{}", err(&st_unrel));
    let unrel_doc: serde_json::Value = serde_json::from_slice(&st_unrel.stdout).unwrap();
    assert!(
        unrel_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "events.sqlite"
                && item["kind"] == "unreadable_store"
                && item["writer_release"].is_null()),
        "{unrel_doc}"
    );
    let refused_unrel_purge = sandbox
        .command(&real)
        .args(["self", "uninstall", "--purge"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_unrel_purge.status.code(),
        Some(1),
        "{}",
        out(&refused_unrel_purge)
    );
    assert!(
        err(&refused_unrel_purge).contains("purge refused:"),
        "{}",
        err(&refused_unrel_purge)
    );
    std::fs::remove_dir_all(&unrelated_dir).unwrap();

    let sym_wal_target = sandbox.path("non-empty-target.wal");
    std::fs::write(&sym_wal_target, vec![0x44u8; 4096]).unwrap();
    let sym_task_dir = sandbox.path("state/af/task/local/symwal0000000001");
    std::fs::create_dir_all(sym_task_dir.join("cas/objects")).unwrap();
    drop(af_store::EventStore::open(sym_task_dir.join("events.sqlite")).unwrap());
    let _ = std::fs::remove_file(sym_task_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(sym_task_dir.join("events.sqlite-shm"));
    std::os::unix::fs::symlink(&sym_wal_target, sym_task_dir.join("events.sqlite-wal")).unwrap();
    let refused_sym_remove = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_sym_remove.status.code(),
        Some(1),
        "{}",
        out(&refused_sym_remove)
    );
    assert!(
        err(&refused_sym_remove).contains("refusing to remove af 0.8.1"),
        "{}",
        err(&refused_sym_remove)
    );
    let refused_sym_purge = sandbox
        .command(&real)
        .args(["self", "uninstall", "--purge"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        refused_sym_purge.status.code(),
        Some(1),
        "{}",
        out(&refused_sym_purge)
    );
    assert!(
        err(&refused_sym_purge).contains("symlink or not a regular file"),
        "{}",
        err(&refused_sym_purge)
    );
    std::fs::remove_dir_all(&sym_task_dir).unwrap();

    // Case 4: Corrupt `stores.toml` AND corrupt Project `workspaces.toml` MUST surface as
    // discovery failures and block `update`, `rollback`, `remove`, `prune`, and `uninstall --purge`.
    write(
        &sandbox.path("state/af/stores.toml"),
        "not valid toml = [[[",
    );
    write(
        &sandbox.path("state/af/project/p-corrupt/workspaces.toml"),
        "not valid toml = [[[",
    );

    let status_disc = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(status_disc.status.success(), "{}", err(&status_disc));
    let disc_doc: serde_json::Value = serde_json::from_slice(&status_disc.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &disc_doc);
    let disc_items = disc_doc["active_work"]["items"].as_array().unwrap();
    assert!(
        disc_items.iter().any(|item| item["id"] == "stores.toml")
            && disc_items
                .iter()
                .any(|item| item["id"] == "workspaces.toml"),
        "{disc_doc}"
    );

    for (args, expected) in [
        (
            &["self", "update", "--version", newer.as_str()][..],
            "stores.toml",
        ),
        (&["self", "rollback"][..], "stores.toml"),
        (&["self", "remove", "0.8.1"][..], "refusing to remove"),
        (
            &["self", "prune"][..],
            "refusing to prune installed releases",
        ),
        (&["self", "uninstall", "--purge"][..], "purge refused:"),
    ] {
        let out_res = sandbox
            .command(&real)
            .args(args)
            .current_dir(sandbox.path("home"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            out_res.status.code(),
            Some(1),
            "{args:?}: {}",
            out(&out_res)
        );
        assert!(
            err(&out_res).contains(expected),
            "{args:?}: {}",
            err(&out_res)
        );
    }
    assert!(
        sandbox.versions().join("0.8.1/af").is_file(),
        "prune must refuse and retain 0.8.1 while Store discovery fails"
    );
}

#[test]
fn pinned_fallback_resolves_workspace_selector_and_refuses_older_workspace_store() {
    let sandbox = Sandbox::new();
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Create a real git repository + linked worktree so Project Workspace registration works.
    let repo = sandbox.path("ws-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let res = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(res.status.success(), "git {args:?}: {}", err(&res));
    };
    run_git(&repo, &["init", "-q", "-b", "main"]);
    run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let worktree = sandbox.path("ws-legacy-wt");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "legacy",
            worktree.to_str().unwrap(),
        ],
    );

    // Register Workspace `legacy` pointing to a dedicated Task Store (while the repo's default
    // Task Store remains completely absent/empty!).
    let ws_state = sandbox.path("ws-legacy-state");
    let add_ws = sandbox
        .command(&real)
        .current_dir(&repo)
        .args([
            "project",
            "workspace",
            "add",
            worktree.to_str().unwrap(),
            "--label",
            "legacy",
            "--state",
            ws_state.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(add_ws.status.success(), "{}", err(&add_ws));

    // Populate the Workspace's Task Store as an older `0.8.1` Store, and pin the repo to
    // uninstalled `0.8.1`.
    make_foreign_task_store(&ws_state, Some("0.8.1"));
    let ws_db = ws_state.join("events.sqlite");
    let ws_before = sha256_path(&ws_db);
    write(&repo.join(".af/af.lock"), &Sandbox::lock("0.8.1", None));

    // Verify default Task Store is absent while `--workspace legacy` resolves to `ws_state`.
    assert!(!default_task_store_in(&sandbox, &repo).exists());

    let refused_ws = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--workspace", "legacy"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(refused_ws.status.code(), Some(1), "{}", out(&refused_ws));
    assert!(
        err(&refused_ws).contains("was written by af 0.8.1")
            && err(&refused_ws).contains("No implicit Store migration"),
        "{}",
        err(&refused_ws)
    );
    assert_eq!(sha256_path(&ws_db), ws_before);
    assert!(!ws_state.join("events.sqlite-wal").exists());
    assert!(!ws_state.join("events.sqlite-shm").exists());

    // `af review resume ID --workspace LABEL` and `af provider doctor ID --workspace LABEL`
    // MUST resolve `--workspace` identically and refuse pinned fallback even when the repo's
    // default Task Store is absent!
    for args in [
        &["review", "resume", "rev-1", "--workspace", "legacy"][..],
        &["review", "show", "rev-1", "--workspace", "legacy"][..],
        &[
            "provider",
            "doctor",
            "rev-1",
            "--confirm-plan",
            "plan-1",
            "--workspace",
            "legacy",
        ][..],
    ] {
        let refused = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(args)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(
            refused.status.code(),
            Some(1),
            "{args:?}: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("was written by af 0.8.1")
                && err(&refused).contains("No implicit Store migration"),
            "{args:?}: {}",
            err(&refused)
        );
        assert_eq!(sha256_path(&ws_db), ws_before);
        assert!(!ws_state.join("events.sqlite-wal").exists());
        assert!(!ws_state.join("events.sqlite-shm").exists());
    }

    // Also test `af review resume rev-1 --workspace legacy` against a WAL-bearing Workspace Store
    // (symlinked `-wal` pointing to a non-empty WAL) and a mixed-release Workspace Store!
    let wal_target = sandbox.path("ws-non-empty.wal");
    std::fs::write(&wal_target, vec![0x33u8; 4096]).unwrap();
    {
        let conn = rusqlite::Connection::open(&ws_db).unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
            [VERSION],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(ws_state.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(ws_state.join("events.sqlite-shm"));
    let ws_mixed_before = sha256_path(&ws_db);

    let refused_review_mixed = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["review", "resume", "rev-1", "--workspace", "legacy"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_review_mixed.status.code(),
        Some(1),
        "{}",
        out(&refused_review_mixed)
    );
    assert!(
        err(&refused_review_mixed).contains("multiple releases")
            && err(&refused_review_mixed).contains("0.8.1"),
        "{}",
        err(&refused_review_mixed)
    );
    assert_eq!(sha256_path(&ws_db), ws_mixed_before);

    std::os::unix::fs::symlink(&wal_target, ws_state.join("events.sqlite-wal")).unwrap();
    let refused_review_sym_wal = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["review", "resume", "rev-1", "--workspace", "legacy"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_review_sym_wal.status.code(),
        Some(1),
        "{}",
        out(&refused_review_sym_wal)
    );
    assert!(
        err(&refused_review_sym_wal).contains("symlink or not a regular file"),
        "{}",
        err(&refused_review_sym_wal)
    );
    std::fs::remove_file(ws_state.join("events.sqlite-wal")).unwrap();
    let ws_before = sha256_path(&ws_db);

    // Existing `events.sqlite` containing unrelated tables (no `events`/`store_writers`) MUST
    // refuse pinned fallback rather than being treated as an empty Store!
    let unrelated_state = sandbox.path("ws-unrelated-db-state");
    std::fs::create_dir_all(&unrelated_state).unwrap();
    {
        let conn = rusqlite::Connection::open(unrelated_state.join("events.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE other_app (id INTEGER PRIMARY KEY, payload TEXT);
             INSERT INTO other_app VALUES (1, 'keep me');",
        )
        .unwrap();
    }
    let unrelated_before = sha256_path(&unrelated_state.join("events.sqlite"));
    let refused_unrelated = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--state"])
        .arg(&unrelated_state)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_unrelated.status.code(),
        Some(1),
        "{}",
        out(&refused_unrelated)
    );
    assert!(
        err(&refused_unrelated).contains("missing required `events` table"),
        "{}",
        err(&refused_unrelated)
    );
    assert_eq!(
        sha256_path(&unrelated_state.join("events.sqlite")),
        unrelated_before
    );

    // Unknown `--workspace` under an uninstalled older pin fails closed rather than falling back.
    let refused_unknown_ws = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--workspace", "no-such-workspace"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_unknown_ws.status.code(),
        Some(1),
        "{}",
        out(&refused_unknown_ws)
    );
    assert!(
        err(&refused_unknown_ws).contains("could not safely determine the target Task Store"),
        "{}",
        err(&refused_unknown_ws)
    );

    // Positive control: explicit fresh `--state` succeeds without touching `ws_state`.
    let fresh_state = sandbox.path("ws-fresh-state");
    let ok_fresh = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--state"])
        .arg(&fresh_state)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(ok_fresh.status.success(), "{}", err(&ok_fresh));
    assert_eq!(sha256_path(&ws_db), ws_before);

    // Mixed-release Task Store (written by both `0.8.1` and `VERSION`, with ONLY a completed
    // terminal Task — zero unfinished Tasks!) MUST still fail closed under pinned fallback!
    let mixed_fixture_root = sandbox.path("mixed-task-fixture");
    std::fs::create_dir_all(&mixed_fixture_root).unwrap();
    let (mixed_repo, mixed_state) = crate::task_gc::fixture(&mixed_fixture_root);
    let started = sandbox
        .command(&real)
        .current_dir(&mixed_repo)
        .args(["task", "start", "--file", "gc-older.json", "--state"])
        .arg(&mixed_state)
        .arg("--json")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", err(&started));
    let started_doc: serde_json::Value = serde_json::from_slice(&started.stdout).unwrap();
    let plan_id = started_doc["plan_id"].as_str().unwrap();
    let ran = sandbox
        .command(&real)
        .current_dir(&mixed_repo)
        .args([
            "task",
            "run",
            "gc-older",
            "--confirm-plan",
            plan_id,
            "--state",
        ])
        .arg(&mixed_state)
        .arg("--json")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", err(&ran));
    {
        let conn = rusqlite::Connection::open(mixed_state.join("events.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(mixed_state.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(mixed_state.join("events.sqlite-shm"));
    let mixed_before = sha256_path(&mixed_state.join("events.sqlite"));

    let refused_mixed_task = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--state"])
        .arg(&mixed_state)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_mixed_task.status.code(),
        Some(1),
        "{}",
        out(&refused_mixed_task)
    );
    assert!(
        err(&refused_mixed_task).contains("multiple releases")
            && err(&refused_mixed_task).contains("0.8.1"),
        "{}",
        err(&refused_mixed_task)
    );
    assert_eq!(
        sha256_path(&mixed_state.join("events.sqlite")),
        mixed_before
    );
    assert!(!mixed_state.join("events.sqlite-wal").exists());
    assert!(!mixed_state.join("events.sqlite-shm").exists());

    // Mixed-release Project Store (recording both `0.8.1` and `VERSION`) MUST fail closed
    // BEFORE replaying workspace selection under an uninstalled older pin!
    let checkout = af_project::require_checkout(&repo).unwrap();
    let project_dir = af_project::store_directory(&sandbox.path("state"), &checkout.project_id);
    let project_db = project_dir.join("events.sqlite");
    {
        let conn = rusqlite::Connection::open(&project_db).unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-shm"));
    let project_before = sha256_path(&project_db);

    let refused_mixed_project = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--workspace", "legacy"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_mixed_project.status.code(),
        Some(1),
        "{}",
        out(&refused_mixed_project)
    );
    assert!(
        err(&refused_mixed_project).contains("multiple releases")
            && err(&refused_mixed_project).contains("0.8.1"),
        "{}",
        err(&refused_mixed_project)
    );
    assert_eq!(sha256_path(&project_db), project_before);
    assert!(!project_dir.join("events.sqlite-wal").exists());
    assert!(!project_dir.join("events.sqlite-shm").exists());

    // `af project show` and symlinked Project WAL MUST also refuse pinned fallback!
    let refused_project_show = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_project_show.status.code(),
        Some(1),
        "{}",
        out(&refused_project_show)
    );
    assert!(
        err(&refused_project_show).contains("multiple releases"),
        "{}",
        err(&refused_project_show)
    );
    std::os::unix::fs::symlink(&wal_target, project_dir.join("events.sqlite-wal")).unwrap();
    let refused_proj_sym_wal = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["review", "resume", "rev-1", "--workspace", "legacy"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_proj_sym_wal.status.code(),
        Some(1),
        "{}",
        out(&refused_proj_sym_wal)
    );
    assert!(
        err(&refused_proj_sym_wal).contains("symlink or not a regular file"),
        "{}",
        err(&refused_proj_sym_wal)
    );
    std::fs::remove_file(project_dir.join("events.sqlite-wal")).unwrap();
}

#[test]
fn pinned_fallback_guards_project_store_on_backlog_report_lazy_register_and_sqlitex_tables() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Create a git repository, adopt its Project Store once, then rewrite the Project Store's
    // sole durable writer to an older uninstalled release `0.8.1` and pin `.af/af.lock` to `0.8.1`.
    let repo = sandbox.path("pinned-project-repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );

    let init_project = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(init_project.status.success(), "{}", err(&init_project));

    let checkout = af_project::require_checkout(&repo).unwrap();
    let project_dir = af_project::store_directory(&sandbox.path("state"), &checkout.project_id);
    let project_db = project_dir.join("events.sqlite");
    assert!(project_db.is_file(), "{}", project_db.display());
    {
        let conn = rusqlite::Connection::open(&project_db).unwrap();
        conn.execute("DELETE FROM store_writers", []).unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-shm"));
    let project_before = sha256_path(&project_db);

    // Ensure the repo's default Task Store does NOT exist so every refusal below must come
    // from guarding the Project Store rather than any default Task Store.
    let default_task_dir = sandbox.path("state/af/task/local");
    if default_task_dir.exists() {
        std::fs::remove_dir_all(&default_task_dir).unwrap();
    }

    // Now pin `.af/af.lock` to uninstalled older release `0.8.1`.
    write(&repo.join(".af/af.lock"), &Sandbox::lock("0.8.1", None));

    // Case 1: `af backlog` and `af report` (both write and read-only subcommands, inside the
    // repo and via top-level `--repo <repo>` from outside) MUST refuse pinned fallback rather
    // than opening or calling `project::adopt` on the `0.8.1` Project Store!
    let dummy_grant = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    let repo_str = repo.to_string_lossy().into_owned();
    let outside = sandbox.path("home");
    for (cwd, args) in [
        (
            repo.as_path(),
            vec![
                "backlog",
                "record",
                "--title",
                "bug",
                "--observed",
                "observed behavior",
            ],
        ),
        (repo.as_path(), vec!["backlog", "list"]),
        (repo.as_path(), vec!["backlog", "outbox"]),
        (
            repo.as_path(),
            vec![
                "report",
                "record",
                "--title",
                "rep",
                "--observed",
                "observed report",
            ],
        ),
        (
            repo.as_path(),
            vec!["report", "collection", "--grant-id", dummy_grant, "show"],
        ),
        (
            outside.as_path(),
            vec!["--repo", repo_str.as_str(), "backlog", "list"],
        ),
        (
            outside.as_path(),
            vec![
                "--repo",
                repo_str.as_str(),
                "report",
                "record",
                "--title",
                "rep-out",
                "--observed",
                "from outside",
            ],
        ),
        (repo.as_path(), vec!["storage", "--json"]),
    ] {
        let output = sandbox
            .command(&real)
            .current_dir(cwd)
            .args(&args)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", out(&output));
        let stderr = err(&output);
        assert!(
            stderr.contains("Project Store")
                && stderr.contains("was written by af 0.8.1")
                && stderr.contains("No implicit Store migration"),
            "{args:?}: {stderr}"
        );
        assert_eq!(sha256_path(&project_db), project_before, "{args:?}");
        assert!(!project_dir.join("events.sqlite-wal").exists(), "{args:?}");
        assert!(!project_dir.join("events.sqlite-shm").exists(), "{args:?}");
    }

    // Case 2: Commands that call `project::register_lazily` (`af task plan`, `af task start`,
    // `af review plan`, `af review run`, and `af onboard --apply`) MUST refuse pinned fallback
    // even when given an explicit fresh `--state <fresh-dir>` and no `--workspace`!
    let dummy_file = sandbox.path("dummy-task.json");
    write(&dummy_file, "{}");
    let fresh_state = sandbox.path("fresh-lazy-state");
    let dummy_str = dummy_file.to_string_lossy().into_owned();
    let fresh_str = fresh_state.to_string_lossy().into_owned();
    for args in [
        vec!["task", "plan", "--file", &dummy_str, "--state", &fresh_str],
        vec!["task", "start", "--file", &dummy_str, "--state", &fresh_str],
        vec![
            "review", "plan", "--file", &dummy_str, "--state", &fresh_str,
        ],
        vec!["review", "run", "--file", &dummy_str, "--state", &fresh_str],
        vec!["onboard", "--apply"],
    ] {
        let output = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(&args)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", out(&output));
        let stderr = err(&output);
        assert!(
            stderr.contains("Project Store")
                && stderr.contains("was written by af 0.8.1")
                && stderr.contains("No implicit Store migration"),
            "{args:?}: {stderr}"
        );
        assert_eq!(sha256_path(&project_db), project_before, "{args:?}");
        assert!(!project_dir.join("events.sqlite-wal").exists(), "{args:?}");
        assert!(!project_dir.join("events.sqlite-shm").exists(), "{args:?}");
        assert!(
            !fresh_state.exists(),
            "{args:?} must refuse before creating fresh state"
        );
    }

    // Positive control: read-only `af task list --state <fresh>` does NOT call
    // `project::register_lazily` or open the Project Store, so it succeeds while leaving the
    // `0.8.1` Project Store untouched.
    let ok_fresh_list = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--state", &fresh_str])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(ok_fresh_list.status.success(), "{}", err(&ok_fresh_list));
    assert_eq!(sha256_path(&project_db), project_before);
    assert!(!project_dir.join("events.sqlite-wal").exists());
    assert!(!project_dir.join("events.sqlite-shm").exists());

    // Case 3: SQL `LIKE` wildcard `_` regression — a legal user table named `sqliteXnotes` in an
    // otherwise valid empty `events.sqlite` MUST be rejected fail-closed by BOTH pinned fallback
    // AND `af self status --json` / `af self uninstall --purge`, whereas SQLite's own internal
    // `sqlite_stat1` table (created by `ANALYZE`) MUST remain allowed.
    let wildcard_state = sandbox.path("state/af/task/local/wildcard00000000");
    std::fs::create_dir_all(&wildcard_state).unwrap();
    drop(af_store::EventStore::open(wildcard_state.join("events.sqlite")).unwrap());
    {
        let conn = rusqlite::Connection::open(wildcard_state.join("events.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sqliteXnotes (id INTEGER PRIMARY KEY, note TEXT);
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    let _ = std::fs::remove_file(wildcard_state.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(wildcard_state.join("events.sqlite-shm"));
    let wildcard_before = sha256_path(&wildcard_state.join("events.sqlite"));

    let refused_wildcard = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--state"])
        .arg(&wildcard_state)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_wildcard.status.code(),
        Some(1),
        "{}",
        out(&refused_wildcard)
    );
    assert!(
        err(&refused_wildcard).contains("sqliteXnotes"),
        "{}",
        err(&refused_wildcard)
    );
    assert_eq!(
        sha256_path(&wildcard_state.join("events.sqlite")),
        wildcard_before
    );
    assert!(!wildcard_state.join("events.sqlite-wal").exists());
    assert!(!wildcard_state.join("events.sqlite-shm").exists());

    let status_wildcard = sandbox
        .command(&real)
        .current_dir(&outside)
        .args(["self", "status", "--json"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(
        status_wildcard.status.success(),
        "{}",
        err(&status_wildcard)
    );
    let status_doc: serde_json::Value = serde_json::from_slice(&status_wildcard.stdout).unwrap();
    crate::schemas::valid(
        &crate::schemas::validator("self-status-v3.json"),
        &status_doc,
    );
    assert!(
        status_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "unreadable_store"
                && item["writer_release"].is_null()
                && item["state"]
                    .as_str()
                    .is_some_and(|s| s.contains("sqliteXnotes"))),
        "{status_doc}"
    );
    let purge_wildcard = sandbox
        .command(&real)
        .current_dir(&outside)
        .args(["self", "uninstall", "--purge"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        purge_wildcard.status.code(),
        Some(1),
        "{}",
        out(&purge_wildcard)
    );
    assert!(
        err(&purge_wildcard).contains("purge refused:"),
        "{}",
        err(&purge_wildcard)
    );

    // Positive control: `ANALYZE` creates SQLite internal `sqlite_stat1`, which is ignored.
    let stat_state = sandbox.path("sqlite-stat1-state");
    std::fs::create_dir_all(&stat_state).unwrap();
    drop(af_store::Cas::open(stat_state.join("cas")).unwrap());
    drop(af_store::EventStore::open(stat_state.join("events.sqlite")).unwrap());
    {
        let conn = rusqlite::Connection::open(stat_state.join("events.sqlite")).unwrap();
        conn.execute_batch("ANALYZE; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(stat_state.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(stat_state.join("events.sqlite-shm"));
    let ok_stat = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "list", "--state"])
        .arg(&stat_state)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(ok_stat.status.success(), "{}", err(&ok_stat));
}

#[test]
fn round6_unreadable_locks_scenario_target_state_and_enrolled_projects_fail_closed() {
    use std::os::unix::fs::PermissionsExt as _;

    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let non_root = !nix::unistd::geteuid().is_root();

    // Set up primary git repo (clean Project Store owned by VERSION initially).
    let repo = sandbox.path("r6-pinned-repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init-r6-repo1",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let init_proj = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(init_proj.status.success(), "{}", err(&init_proj));
    let checkout = af_project::require_checkout(&repo).unwrap();
    let project_dir = af_project::store_directory(&sandbox.path("state"), &checkout.project_id);
    // Pin `.af/af.lock` to uninstalled older release `0.8.1`.
    write(&repo.join(".af/af.lock"), &Sandbox::lock("0.8.1", None));

    // --- Case 1: Unreadable (`chmod 000`) & symlinked lock files fail closed across Project,
    // Task, and AFL Stores (never treated as unlocked!). ---
    if non_root {
        let proj_lock = project_dir.join("project.lock");
        std::fs::write(&proj_lock, b"").unwrap();
        std::fs::set_permissions(&proj_lock, std::fs::Permissions::from_mode(0o000)).unwrap();
        let refused_proj_lock = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(["project", "show"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        std::fs::set_permissions(&proj_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            refused_proj_lock.status.code(),
            Some(1),
            "{}",
            out(&refused_proj_lock)
        );
        assert!(
            err(&refused_proj_lock).contains("lock check failed")
                && err(&refused_proj_lock).contains("cannot open lock file"),
            "{}",
            err(&refused_proj_lock)
        );

        // Unreadable Task Store lock blocks status --json, uninstall --purge, AND pinned fallback.
        let locked_task_dir = sandbox.path("state/af/task/local/r6unreadablelock");
        std::fs::create_dir_all(&locked_task_dir).unwrap();
        drop(af_store::EventStore::open(locked_task_dir.join("events.sqlite")).unwrap());
        let task_lock = locked_task_dir.join("af-running.lock");
        std::fs::write(&task_lock, b"").unwrap();
        std::fs::set_permissions(&task_lock, std::fs::Permissions::from_mode(0o000)).unwrap();

        let status_lock = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "status", "--json"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        let purge_lock = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "uninstall", "--purge"])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let pin_task_lock = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(["task", "list", "--state"])
            .arg(&locked_task_dir)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        std::fs::set_permissions(&task_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_dir_all(&locked_task_dir).unwrap();

        assert!(status_lock.status.success(), "{}", err(&status_lock));
        let status_doc: serde_json::Value = serde_json::from_slice(&status_lock.stdout).unwrap();
        assert!(
            status_doc["active_work"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "unreadable_store"
                    && item["writer_release"].is_null()
                    && item["state"]
                        .as_str()
                        .is_some_and(|s| s.contains("cannot open lock file"))),
            "{status_doc}"
        );
        assert_eq!(purge_lock.status.code(), Some(1), "{}", out(&purge_lock));
        assert!(
            err(&purge_lock).contains("purge refused:"),
            "{}",
            err(&purge_lock)
        );
        assert_eq!(
            pin_task_lock.status.code(),
            Some(1),
            "{}",
            out(&pin_task_lock)
        );
        assert!(
            err(&pin_task_lock).contains("lock check failed"),
            "{}",
            err(&pin_task_lock)
        );

        // Unreadable AFL subrun lock blocks status --json and uninstall --purge.
        let afl_dir = sandbox.path("state/afl");
        std::fs::create_dir_all(&afl_dir).unwrap();
        let afl_lock = afl_dir.join("runs.sqlite-afl-subrun");
        std::fs::write(&afl_lock, b"").unwrap();
        std::fs::set_permissions(&afl_lock, std::fs::Permissions::from_mode(0o000)).unwrap();
        let purge_afl = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "uninstall", "--purge"])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        std::fs::set_permissions(&afl_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_dir_all(&afl_dir).unwrap();
        assert_eq!(purge_afl.status.code(), Some(1), "{}", out(&purge_afl));
        assert!(
            err(&purge_afl).contains("purge refused:"),
            "{}",
            err(&purge_afl)
        );
    }

    // Remove repo1's Project Store so Cases 2 & 3 start with a completely absent Project Store
    // for the current checkout!
    std::fs::remove_dir_all(&project_dir).unwrap();

    // --- Case 2: Scenario definition targeting an older-release Task Store via `target.state`
    // (NO `--task-state` flag!) MUST fail closed on `af scenario start --execute`, `resume`, and
    // `drive` (including malformed definitions and idle Scenario Stores holding matching runs). ---
    let sc_defs = sandbox.path("r6-scenario-defs");
    std::fs::create_dir_all(&sc_defs).unwrap();
    std::fs::set_permissions(&sc_defs, std::fs::Permissions::from_mode(0o700)).unwrap();
    let legacy_task_state = sandbox.path("r6-legacy-task-store");
    let repo_abs = std::fs::canonicalize(&repo).unwrap();
    let plan_id = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    let rev_id = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    let policy = sc_defs.join("policy.json");
    let bundle = sc_defs.join("bundle.json");
    let inputs = sc_defs.join("inputs.json");
    write(
        &policy,
        &serde_json::json!({
            "schema": "af/scenario-policy@8",
            "adapters": {},
            "task_plans": [plan_id],
            "task_templates": [],
            "file_roots": [],
            "decision_keys": {}
        })
        .to_string(),
    );
    std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o600)).unwrap();
    write(&inputs, "{}");
    write(
        &bundle,
        &serde_json::json!({
            "schema": "af/scenario-bundle@12",
            "root": "main",
            "definitions": {
                "main": {
                    "schema": "af/scenario@12",
                    "inputs": {},
                    "outputs": { "ok": "boolean" },
                    "steps": [{
                        "id": "run-legacy-task",
                        "operation": {
                            "kind": "task",
                            "target": {
                                "repo": repo_abs.to_string_lossy(),
                                "state": legacy_task_state.to_string_lossy(),
                                "task_id": "legacy-task-1",
                                "plan_id": plan_id,
                                "revision_id": rev_id,
                                "max_tokens": 1000
                            }
                        },
                        "inputs": {},
                        "outputs": { "result": "task" },
                        "when": null,
                        "max_attempts": 1,
                        "timeout_ms": 120000,
                        "on_timeout": "fail"
                    }],
                    "result": {
                        "ok": { "source": "literal", "value": { "type": "boolean", "value": true } }
                    },
                    "completion": [
                        { "source": "literal", "value": { "type": "boolean", "value": true } }
                    ],
                    "authority": {
                        "task_plans": [plan_id],
                        "task_templates": [],
                        "grants": [],
                        "decision_owners": []
                    },
                    "limits": {
                        "max_tokens": 2000,
                        "max_wall_ms": 604800000,
                        "max_dispatches": 64
                    }
                }
            }
        })
        .to_string(),
    );

    // First, while `legacy_task_state` does NOT yet exist, create a genuine canonical Scenario
    // Store at `idle_sc_state`, admit a run referencing `legacy_task_state`, and cancel it so
    // `idle_sc_state` is IDLE (zero active runs) yet holds a run referencing `legacy_task_state`.
    let idle_sc_state = sandbox.path("r6-idle-scenario-store");
    let validated = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args([
            "scenario",
            "validate",
            "--file",
            bundle.to_str().unwrap(),
            "--authority",
            policy.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(validated.status.success(), "{}", err(&validated));
    let validated_doc: serde_json::Value = serde_json::from_slice(&validated.stdout).unwrap();
    let pin_rev = validated_doc["revision"].as_str().unwrap();

    let admitted = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args([
            "scenario",
            "start",
            "sc-idle-ref",
            "--file",
            bundle.to_str().unwrap(),
            "--authority",
            policy.to_str().unwrap(),
            "--inputs",
            inputs.to_str().unwrap(),
            "--confirm-pin",
            pin_rev,
            "--state",
            idle_sc_state.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(admitted.status.success(), "{}", err(&admitted));
    let cancelled = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args([
            "scenario",
            "cancel",
            "sc-idle-ref",
            "--reason",
            "idle-fixture",
            "--state",
            idle_sc_state.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(cancelled.status.success(), "{}", err(&cancelled));

    // Now populate `legacy_task_state` as an older-release `0.8.1` Task Store.
    make_foreign_task_store(&legacy_task_state, Some("0.8.1"));
    let legacy_db = legacy_task_state.join("events.sqlite");
    let legacy_before = sha256_path(&legacy_db);

    // 2a: `af scenario start --execute` with a FRESH Scenario Store and NO `--task-state` flag
    // MUST refuse fail-closed by inspecting `target.state` in `--file`!
    let fresh_sc_state = sandbox.path("r6-fresh-scenario-store");
    let refused_sc_start = sandbox
        .command(&real)
        .current_dir(&repo)
        .args([
            "scenario",
            "start",
            "sc-new-legacy",
            "--file",
            bundle.to_str().unwrap(),
            "--authority",
            policy.to_str().unwrap(),
            "--inputs",
            inputs.to_str().unwrap(),
            "--confirm-pin",
            pin_rev,
            "--execute",
            "--state",
            fresh_sc_state.to_str().unwrap(),
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_sc_start.status.code(),
        Some(1),
        "{}",
        out(&refused_sc_start)
    );
    assert!(
        err(&refused_sc_start).contains("was written by af 0.8.1")
            && err(&refused_sc_start).contains("No implicit Store migration"),
        "{}",
        err(&refused_sc_start)
    );
    assert!(
        !fresh_sc_state.exists(),
        "fresh Scenario Store must not be created on refused start"
    );
    assert_eq!(sha256_path(&legacy_db), legacy_before);
    assert!(!legacy_task_state.join("events.sqlite-wal").exists());
    assert!(!legacy_task_state.join("events.sqlite-shm").exists());

    // 2b: Malformed Scenario definition MUST fail closed under pinned fallback.
    let bad_bundle = sc_defs.join("bad-bundle.json");
    write(&bad_bundle, "{ not valid json");
    let refused_bad_def = sandbox
        .command(&real)
        .current_dir(&repo)
        .args([
            "scenario",
            "start",
            "sc-bad",
            "--file",
            bad_bundle.to_str().unwrap(),
            "--authority",
            policy.to_str().unwrap(),
            "--inputs",
            inputs.to_str().unwrap(),
            "--confirm-pin",
            pin_rev,
            "--state",
            fresh_sc_state.to_str().unwrap(),
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_bad_def.status.code(),
        Some(1),
        "{}",
        out(&refused_bad_def)
    );
    assert!(
        err(&refused_bad_def).contains("could not safely inspect Scenario definition"),
        "{}",
        err(&refused_bad_def)
    );

    // 2c: `af scenario resume` and `af scenario drive` against the IDLE Scenario Store whose
    // recorded run references `legacy_task_state` MUST refuse fail-closed!
    for args in [
        vec![
            "scenario",
            "resume",
            "sc-idle-ref",
            "--state",
            idle_sc_state.to_str().unwrap(),
        ],
        vec![
            "scenario",
            "drive",
            "sc-idle-ref",
            "--once",
            "--state",
            idle_sc_state.to_str().unwrap(),
        ],
    ] {
        let output = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(&args)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", out(&output));
        assert!(
            err(&output).contains("was written by af 0.8.1"),
            "{args:?}: {}",
            err(&output)
        );
        assert_eq!(sha256_path(&legacy_db), legacy_before, "{args:?}");
        assert!(
            !legacy_task_state.join("events.sqlite-wal").exists(),
            "{args:?}"
        );
        assert!(
            !legacy_task_state.join("events.sqlite-shm").exists(),
            "{args:?}"
        );
    }

    // --- Case 3: `af ant tick` & `af ant scheduler run` with an IDLE Scenario Store, NO Project
    // Store for the current checkout, and a SECOND enrolled Project Store written by `0.8.1`
    // sharing that Scenario Store MUST BOTH refuse fail-closed! ---
    // Create a clean empty/idle Scenario Store (`tick_sc_state`) with zero runs referencing
    // `legacy_task_state`, so refusal MUST come purely from the second enrolled Project Store!
    let tick_sc_state = sandbox.path("r6-tick-scenario-store");
    let clean_bundle = sc_defs.join("clean-bundle.json");
    let clean_policy = sc_defs.join("clean-policy.json");
    let clean_key = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    write(
        &clean_policy,
        &serde_json::json!({
            "schema": "af/scenario-policy@8",
            "adapters": {},
            "task_plans": [],
            "task_templates": [],
            "file_roots": [],
            "decision_keys": { "owner": clean_key.pk.to_box().unwrap().into_string() }
        })
        .to_string(),
    );
    std::fs::set_permissions(&clean_policy, std::fs::Permissions::from_mode(0o600)).unwrap();
    write(
        &clean_bundle,
        &serde_json::json!({
            "schema": "af/scenario-bundle@12",
            "root": "main",
            "definitions": {
                "main": {
                    "schema": "af/scenario@12",
                    "inputs": {},
                    "outputs": { "ok": "boolean" },
                    "steps": [{
                        "id": "approve-clean",
                        "operation": { "kind": "decision", "owner": "owner" },
                        "inputs": {
                            "subject": { "source": "literal", "value": { "type": "text", "value": "clean-1" } },
                            "revision": { "source": "literal", "value": { "type": "text", "value": "rev-1" } }
                        },
                        "outputs": { "result": "decision" },
                        "when": null,
                        "max_attempts": 1,
                        "timeout_ms": 120000,
                        "on_timeout": "fail"
                    }],
                    "result": {
                        "ok": { "source": "literal", "value": { "type": "boolean", "value": true } }
                    },
                    "completion": [
                        { "source": "literal", "value": { "type": "boolean", "value": true } }
                    ],
                    "authority": {
                        "task_plans": [],
                        "task_templates": [],
                        "grants": [],
                        "decision_owners": ["owner"]
                    },
                    "limits": {
                        "max_tokens": 1000,
                        "max_wall_ms": 604800000,
                        "max_dispatches": 16
                    }
                }
            }
        })
        .to_string(),
    );
    let clean_val = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args([
            "scenario",
            "validate",
            "--file",
            clean_bundle.to_str().unwrap(),
            "--authority",
            clean_policy.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(clean_val.status.success(), "{}", err(&clean_val));
    let clean_rev =
        serde_json::from_slice::<serde_json::Value>(&clean_val.stdout).unwrap()["revision"]
            .as_str()
            .unwrap()
            .to_string();
    let clean_start = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args([
            "scenario",
            "start",
            "sc-clean-done",
            "--file",
            clean_bundle.to_str().unwrap(),
            "--authority",
            clean_policy.to_str().unwrap(),
            "--inputs",
            inputs.to_str().unwrap(),
            "--confirm-pin",
            &clean_rev,
            "--state",
            tick_sc_state.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(clean_start.status.success(), "{}", err(&clean_start));
    let clean_cancel = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args([
            "scenario",
            "cancel",
            "sc-clean-done",
            "--reason",
            "idle-clean-store",
            "--state",
            tick_sc_state.to_str().unwrap(),
            "--json",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(clean_cancel.status.success(), "{}", err(&clean_cancel));
    let tick_sc_canonical = std::fs::canonicalize(&tick_sc_state).unwrap();

    // Create SECOND distinct git repository `repo_two` and initialize its Project Store as `0.8.1`.
    let repo_two = sandbox.path("r6-second-enrolled-repo");
    std::fs::create_dir_all(&repo_two).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo_two)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init-r6-repo2-distinct-root",
            ])
            .current_dir(&repo_two)
            .status()
            .unwrap()
            .success()
    );
    let init_proj_two = sandbox
        .command(&real)
        .current_dir(&repo_two)
        .args(["project", "show"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(init_proj_two.status.success(), "{}", err(&init_proj_two));
    let checkout_two = af_project::require_checkout(&repo_two).unwrap();
    assert_ne!(checkout_two.project_id, checkout.project_id);
    let project_two_dir =
        af_project::store_directory(&sandbox.path("state"), &checkout_two.project_id);
    let project_two_db = project_two_dir.join("events.sqlite");
    {
        let conn = rusqlite::Connection::open(&project_two_db).unwrap();
        conn.execute("DELETE FROM store_writers", []).unwrap();
        conn.execute(
            "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(project_two_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(project_two_dir.join("events.sqlite-shm"));
    let project_two_before = sha256_path(&project_two_db);

    // Enroll `repo_two` against `tick_sc_canonical` via `backlog-schedule.json`.
    let enrollment_path = project_two_dir.join(af_project::backlog::batch::ENROLLMENT_FILE);
    let fresh_enrolled_task_state = sandbox.path("r6-enrolled-task-state");
    let repo_two_abs = std::fs::canonicalize(&repo_two).unwrap();
    write(
        &enrollment_path,
        &serde_json::json!({
            "schema": "af/backlog-schedule@3",
            "revision": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "paused": false,
            "scope": {
                "owner": "maintainer",
                "project_id": checkout_two.project_id,
                "scenario_state": tick_sc_canonical.to_string_lossy(),
                "repo": repo_two_abs.to_string_lossy(),
                "commit": "0000000000000000000000000000000000000000",
                "trusted_ref": null,
                "file": ".af/backlog.toml",
                "task_state": fresh_enrolled_task_state.to_string_lossy(),
                "template_scope": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "bindings": null,
                "providers": {
                    "path": "/tmp/providers.toml",
                    "digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                },
                "scenario_id": "backlog-daily",
                "intake_authority": "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                "batch_policy": "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                "intake_policy": "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "destination": "local",
                "github_observer": null,
                "limits": {
                    "max_tokens": 1000,
                    "max_wall_ms": 60000,
                    "max_dispatches": 4
                }
            }
        })
        .to_string(),
    );
    std::fs::set_permissions(&enrollment_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Confirm repo1 itself has NO Project Store on disk.
    assert!(!project_dir.exists());

    // BOTH `af ant tick` AND `af ant scheduler run` invoked from `repo` (pinned to unavailable
    // `0.8.1`) MUST refuse fail-closed because second enrolled Project Store `project_two_dir`
    // sharing `tick_sc_state` was written by `0.8.1`!
    for args in [
        vec!["ant", "tick", "--state", tick_sc_state.to_str().unwrap()],
        vec![
            "ant",
            "scheduler",
            "run",
            "--for-seconds",
            "1",
            "--state",
            tick_sc_state.to_str().unwrap(),
        ],
    ] {
        let output = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(&args)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", out(&output));
        let stderr = err(&output);
        assert!(
            stderr.contains("Project Store")
                && stderr.contains("was written by af 0.8.1")
                && stderr.contains("No implicit Store migration"),
            "{args:?}: {stderr}"
        );
        assert_eq!(sha256_path(&project_two_db), project_two_before, "{args:?}");
        assert!(
            !project_two_dir.join("events.sqlite-wal").exists(),
            "{args:?}"
        );
        assert!(
            !project_two_dir.join("events.sqlite-shm").exists(),
            "{args:?}"
        );
    }

    // Corrupt `backlog-schedule.json` MUST also fail closed on `af ant tick`!
    write(&enrollment_path, "{ corrupt json");
    let refused_corrupt_enroll = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["ant", "tick", "--state", tick_sc_state.to_str().unwrap()])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_corrupt_enroll.status.code(),
        Some(1),
        "{}",
        out(&refused_corrupt_enroll)
    );
    assert!(
        err(&refused_corrupt_enroll).contains("could not safely parse backlog enrollment"),
        "{}",
        err(&refused_corrupt_enroll)
    );

    // Positive control: once `repo_two` is unenrolled (no `backlog-schedule.json`), `af ant tick`
    // against the clean idle `tick_sc_state` succeeds cleanly and never writes to `project_two_db`!
    std::fs::remove_file(&enrollment_path).unwrap();
    let ok_tick = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["ant", "tick", "--state", tick_sc_state.to_str().unwrap()])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(ok_tick.status.success(), "{}", err(&ok_tick));
    assert_eq!(sha256_path(&project_two_db), project_two_before);
    assert!(
        std::fs::symlink_metadata(project_two_dir.join("events.sqlite-wal"))
            .map_or(true, |m| m.len() == 0),
        "unenrolled 0.8.1 Project Store must never receive any WAL frames"
    );
}

#[test]
fn project_store_locks_wal_corrupt_db_and_pending_state_block_transitions_and_status() {
    use std::os::unix::fs::PermissionsExt as _;

    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    let rc_newer = format!("{newer}-rc.1");
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish(&rc_newer, true);
    sandbox.sign(&rc_newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);

    // Activate 0.8.1 first, then adopt & activate VERSION so rollback & remove/prune have a
    // non-default installed release (0.8.1) to test release protection against.
    let install_old = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_old.status.success(), "{}", err(&install_old));
    let real = sandbox.adopt_real_binary();
    let activate_cur = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate_cur.status.success(), "{}", err(&activate_cur));
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );

    // Create a git repository and register its Project Store with NO active Workspace Task Store.
    let repo = sandbox.path("proj-store-guard-repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init-proj-guard",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let init = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", err(&init));

    let checkout = af_project::require_checkout(&repo).unwrap();
    let project_dir = af_project::store_directory(&sandbox.path("state"), &checkout.project_id);
    let project_db = project_dir.join("events.sqlite");
    assert!(project_db.is_file());
    // Checkpoint and clear sidecars; confirm clean idle Project Store reports 0 active items.
    {
        let conn = rusqlite::Connection::open(&project_db).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-shm"));
    let clean_db_sha = sha256_path(&project_db);

    let clean_status = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "status", "--json"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(clean_status.status.success(), "{}", err(&clean_status));
    let clean_doc: serde_json::Value = serde_json::from_slice(&clean_status.stdout).unwrap();
    crate::schemas::valid(
        &crate::schemas::validator("self-status-v3.json"),
        &clean_doc,
    );
    assert!(
        clean_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "clean idle Project Store must not emit false positives: {clean_doc}"
    );

    let assert_all_blocked = |label: &str, expected_kind: &str, expected_id: &str| {
        let status_text = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "status"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            status_text.status.success(),
            "{label}: {}",
            err(&status_text)
        );
        assert!(
            out(&status_text).contains("active work:"),
            "{label}: human status must report active work: {}",
            out(&status_text)
        );

        let status_json = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "status", "--json"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            status_json.status.success(),
            "{label}: {}",
            err(&status_json)
        );
        let doc: serde_json::Value = serde_json::from_slice(&status_json.stdout).unwrap();
        crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &doc);
        assert!(
            doc["active_work"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == expected_kind
                    && item["id"] == expected_id
                    && item["writer_release"].is_null()),
            "{label}: expected ({expected_kind}, {expected_id}, null) in {doc}"
        );

        for (args, expected_err) in [
            (
                &["self", "update", "--version", newer.as_str()][..],
                "refusing update",
            ),
            (&["self", "channel", "rc"][..], "refusing channel switch"),
            (&["self", "rollback"][..], "refusing rollback"),
            (&["self", "remove", "0.8.1"][..], "refusing to remove"),
            (
                &["self", "prune"][..],
                "refusing to prune installed releases",
            ),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .current_dir(sandbox.path("home"))
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{label} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(expected_err),
                "{label} {args:?}: {}",
                err(&res)
            );
        }

        assert!(
            sandbox.versions().join("0.8.1/af").is_file(),
            "{label}: prune must refuse and protect 0.8.1 while Project Store is blocked"
        );
        assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
        assert!(
            !sandbox.versions().join(&newer).exists(),
            "{label}: refused update must not download or install {newer}"
        );
    };

    // (a) Held `project.lock` with NO active Workspace Task Store.
    let lock_path = project_dir.join("project.lock");
    {
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let _lock_guard =
            nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock)
                .unwrap();
        assert_all_blocked("held project.lock", "store_lock", "project.lock");
    }
    let _ = std::fs::remove_file(&lock_path);

    // (b1) Symlinked `project.lock`.
    let dummy = sandbox.path("dummy-proj-lock");
    write(&dummy, "");
    std::os::unix::fs::symlink(&dummy, &lock_path).unwrap();
    assert_all_blocked("symlinked project.lock", "unreadable_store", "project-lock");
    std::fs::remove_file(&lock_path).unwrap();

    // (b2) Unreadable `chmod 000` `project.lock` (non-root).
    if !nix::unistd::geteuid().is_root() {
        write(&lock_path, "");
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_all_blocked("chmod 000 project.lock", "unreadable_store", "project-lock");
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&lock_path).unwrap();
    }

    // (c) Non-empty `events.sqlite-wal` (SHM-absent) MUST block WITHOUT creating `events.sqlite-shm`!
    let wal_path = project_dir.join("events.sqlite-wal");
    std::fs::write(&wal_path, b"uncheckpointed-project-wal-frames").unwrap();
    assert_all_blocked(
        "non-empty project WAL",
        "unreadable_store",
        "uncheckpointed-wal",
    );
    assert!(
        !project_dir.join("events.sqlite-shm").exists(),
        "status/transitions must never create events.sqlite-shm on WAL-present Project Store"
    );
    assert_eq!(sha256_path(&project_db), clean_db_sha);
    std::fs::remove_file(&wal_path).unwrap();

    // (d) Unfinished `removals/` and `pending-surveys/` entries.
    let removals_dir = project_dir.join("removals");
    std::fs::create_dir_all(&removals_dir).unwrap();
    write(&removals_dir.join("ws-interrupted.toml"), "version = 2\n");
    let rem_update = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "update", "--version", &newer])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(rem_update.status.code(), Some(1), "{}", out(&rem_update));
    assert!(
        err(&rem_update).contains("pending-removal"),
        "{}",
        err(&rem_update)
    );
    std::fs::remove_dir_all(&removals_dir).unwrap();

    // (e) Corrupt Project SQLite state (invalid payload + corrupt SQLite bytes).
    let backup = std::fs::read(&project_db).unwrap();
    {
        let conn = rusqlite::Connection::open(&project_db).unwrap();
        conn.execute(
            "UPDATE events SET payload = '{\"corrupt\":true}' WHERE run_id = 'project'",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(project_dir.join("events.sqlite-shm"));
    assert_all_blocked("corrupt Project log", "unreadable_store", "events.sqlite");

    std::fs::write(&project_db, b"not-a-valid-sqlite-database").unwrap();
    assert_all_blocked(
        "corrupt Project SQLite bytes",
        "unreadable_store",
        "events.sqlite",
    );

    // Restore valid DB -> status is clean again and update succeeds!
    std::fs::write(&project_db, &backup).unwrap();
    let ok_update = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "update", "--version", &newer])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(ok_update.status.success(), "{}", err(&ok_update));
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
}

fn init_empty_git_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ])
            .current_dir(repo)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn symlinked_workspace_store_and_pin_guard_store_fail_closed() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let inst_newer = sandbox
        .command(&real)
        .args(["self", "install", &newer])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(inst_newer.status.success(), "{}", err(&inst_newer));

    // Create a git repository and register its Project Store cleanly.
    let repo = sandbox.path("repo-ws-symlink");
    init_empty_git_repo(&repo);
    let show = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .output()
        .unwrap();
    assert!(show.status.success(), "{}", err(&show));

    let project_dir = std::fs::read_dir(sandbox.path("state/af/project"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
        .expect("project store dir");

    // Idle empty target directory + symlink pointing to it.
    let idle_target = sandbox.path("idle-target-dir");
    std::fs::create_dir_all(&idle_target).unwrap();
    let symlink_store = sandbox.path("symlink-task-store");
    std::os::unix::fs::symlink(&idle_target, &symlink_store).unwrap();
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    // (a) Project `workspaces.toml` naming the symlinked Task Store directory MUST fail closed
    // across `status --json`, `update`, `remove`, and `uninstall --purge` even though
    // `idle_target` itself is an empty directory!
    write(
        &project_dir.join("workspaces.toml"),
        &format!(
            "version = 1\n\
             [[workspaces]]\n\
             id = \"w-sym\"\n\
             label = \"sym-ws\"\n\
             path = \"{}\"\n\
             state = \"{}\"\n",
            canonical_repo.display(),
            symlink_store.display(),
        ),
    );
    let st = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "status", "--json"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(st.status.success(), "{}", err(&st));
    let st_doc: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    assert!(
        st_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "unreadable_store"
                && item["id"] == "workspaces.toml"
                && item["writer_release"].is_null()),
        "{st_doc}"
    );
    for (args, expected) in [
        (
            &["self", "update", "--version", newer.as_str()][..],
            "refusing update",
        ),
        (
            &["self", "remove", newer.as_str()][..],
            "refusing to remove",
        ),
        (&["self", "uninstall", "--purge"][..], "purge refused:"),
    ] {
        let res = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1), "{args:?}: {}", out(&res));
        assert!(err(&res).contains(expected), "{args:?}: {}", err(&res));
    }
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // (b) Pin guard invoked on a symlinked Store path (both `--state <symlink>`,
    // `--state <symlink>/` trailing slash, and `--workspace sym-ws` resolving through
    // `workspaces.toml`) MUST fail closed BEFORE `resolve_filesystem_path` resolves the link!
    write(
        &repo.join(".af/af.lock"),
        "version = 1\n\n[af]\nversion = \"0.8.1\"\n",
    );
    let trailing_slash = format!("{}/", symlink_store.display());
    for (label, args) in [
        (
            "task plan --state <symlink>",
            vec![
                "task".to_string(),
                "plan".to_string(),
                "--file".to_string(),
                "dummy.toml".to_string(),
                "--state".to_string(),
                symlink_store.display().to_string(),
            ],
        ),
        (
            "task plan --state <symlink>/",
            vec![
                "task".to_string(),
                "plan".to_string(),
                "--file".to_string(),
                "dummy.toml".to_string(),
                "--state".to_string(),
                trailing_slash,
            ],
        ),
        (
            "review resume --workspace sym-ws",
            vec![
                "review".to_string(),
                "resume".to_string(),
                "t-1".to_string(),
                "--workspace".to_string(),
                "sym-ws".to_string(),
            ],
        ),
        (
            "scenario show --state <symlink>",
            vec![
                "scenario".to_string(),
                "show".to_string(),
                "--state".to_string(),
                symlink_store.display().to_string(),
                "run-1".to_string(),
            ],
        ),
    ] {
        let refused = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(&args)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(
            refused.status.code(),
            Some(1),
            "{label} must fail closed on symlinked Store path: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("refusing to run") && err(&refused).contains("symlink"),
            "{label}: {}",
            err(&refused)
        );
    }
}

#[test]
fn scenario_missing_result_views_and_non_canonical_journal_fail_closed() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let inst_newer = sandbox
        .command(&real)
        .args(["self", "install", &newer])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(inst_newer.status.success(), "{}", err(&inst_newer));

    // Create a genuine canonical idle Scenario Store via `af_scenario::store::World::empty()`
    // with all three canonical tables (`result_views`, `scheduler`, `journal`).
    let sc_dir = sandbox.path("state/af/scenarios");
    let runs_dir = sc_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).unwrap();
    af_store::Cas::open(sc_dir.join("cas")).unwrap();
    drop(af_store::EventStore::open(sc_dir.join("events.sqlite")).unwrap());
    let _ = std::fs::remove_file(sc_dir.join("events.sqlite-wal"));
    let _ = std::fs::remove_file(sc_dir.join("events.sqlite-shm"));
    write(&runs_dir.join("scenario-owner"), "af/scenario-store@18\n");

    let sc_db = runs_dir.join("scenarios.sqlite");
    let world = af_scenario::store::World {
        schema: "af/scenario-store@18".into(),
        writer_version: VERSION.into(),
        runs: std::collections::BTreeMap::new(),
        drivers: std::collections::BTreeMap::new(),
        run_capacity: std::collections::BTreeMap::new(),
        ants: std::collections::BTreeMap::new(),
        roadmaps: std::collections::BTreeMap::new(),
    };
    let canonical = serde_json::to_string(&world).unwrap();
    let canonical_digest = af_scenario::contract::digest(canonical.as_bytes());
    {
        let conn = rusqlite::Connection::open(&sc_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE result_views (kind TEXT NOT NULL, label TEXT NOT NULL, document TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(kind,label)); \
             CREATE TABLE scheduler (id INTEGER PRIMARY KEY CHECK(id=1), started INTEGER NOT NULL, heartbeat INTEGER NOT NULL, stop INTEGER NOT NULL, error TEXT); \
             CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO journal VALUES (1, ?1, ?2)",
            rusqlite::params![canonical, canonical_digest],
        )
        .unwrap();
    }

    // Positive control: canonical idle Scenario Store reports zero active work.
    let ok_st = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "status", "--json"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(ok_st.status.success(), "{}", err(&ok_st));
    let ok_doc: serde_json::Value = serde_json::from_slice(&ok_st.stdout).unwrap();
    assert!(
        ok_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{ok_doc}"
    );

    let assert_all_refused = |label: &str, needle: &str| {
        let st = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "status", "--json"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(st.status.success(), "{label}: {}", err(&st));
        let doc: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
        assert!(
            doc["active_work"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "unreadable_store"
                    && item["id"] == "scenarios.sqlite"
                    && item["writer_release"].is_null()
                    && item["state"].as_str().is_some_and(|s| s.contains(needle))),
            "{label}: {doc}"
        );
        for (args, expected) in [
            (
                &["self", "update", "--version", newer.as_str()][..],
                "refusing update",
            ),
            (
                &["self", "remove", newer.as_str()][..],
                "refusing to remove",
            ),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .current_dir(sandbox.path("home"))
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{label} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(expected),
                "{label} {args:?}: {}",
                err(&res)
            );
        }
    };

    // (a) Drop `result_views` from the otherwise idle Scenario Store -> fails closed!
    {
        let conn = rusqlite::Connection::open(&sc_db).unwrap();
        conn.execute_batch("DROP TABLE result_views;").unwrap();
    }
    assert_all_refused(
        "missing result_views",
        "missing required `result_views` table",
    );

    // (b) Restore `result_views`, then pretty-print the idle `World` with a matching updated
    // SHA-256 digest -> non-canonical journal spelling fails closed!
    let pretty = serde_json::to_string_pretty(&world).unwrap();
    let pretty_digest = af_scenario::contract::digest(pretty.as_bytes());
    {
        let conn = rusqlite::Connection::open(&sc_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE result_views (kind TEXT NOT NULL, label TEXT NOT NULL, document TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(kind,label));",
        )
        .unwrap();
        conn.execute(
            "UPDATE journal SET document = ?1, digest = ?2 WHERE id = 1",
            rusqlite::params![pretty, pretty_digest],
        )
        .unwrap();
    }
    assert_all_refused(
        "pretty-printed non-canonical journal",
        "non-canonical document encoding",
    );
}

#[test]
fn foreign_installed_release_task_and_project_stores_block_upgrade() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let inst_old = sandbox
        .command(&real)
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(inst_old.status.success(), "{}", err(&inst_old));

    // (a) Registered Task Store solely written by another installed release `0.8.1` (empty WAL,
    // unfinished Task) MUST block `af self update --version <newer>` rather than being skipped!
    let foreign_task = sandbox.path("state/af/task/local/foreign-081-task");
    make_foreign_task_store(&foreign_task, Some("0.8.1"));
    let refused_task = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "update", "--version", &newer])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_task.status.code(),
        Some(1),
        "foreign 0.8.1 Task Store must block upgrade: {}",
        out(&refused_task)
    );
    assert!(
        err(&refused_task).contains("refusing update") && err(&refused_task).contains("af 0.8.1"),
        "{}",
        err(&refused_task)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    std::fs::remove_dir_all(&foreign_task).unwrap();

    // (b) Project Store solely written by another installed release `0.8.1` (empty WAL) MUST also
    // block `af self update --version <newer>`!
    let foreign_proj = sandbox.path("state/af/project/p-foreign-081");
    make_foreign_task_store(&foreign_proj, Some("0.8.1"));
    let refused_proj = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "update", "--version", &newer])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_proj.status.code(),
        Some(1),
        "foreign 0.8.1 Project Store must block upgrade: {}",
        out(&refused_proj)
    );
    assert!(
        err(&refused_proj).contains("refusing update") && err(&refused_proj).contains("af 0.8.1"),
        "{}",
        err(&refused_proj)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
}

#[test]
fn transition_synchronization_prevents_toctou_between_scan_and_activation() {
    use std::os::unix::fs::PermissionsExt as _;

    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let inst_old = sandbox
        .command(&real)
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(inst_old.status.success(), "{}", err(&inst_old));

    // (a) Mid-install TOCTOU: inject unfinished/WAL-bearing work AFTER `af self update`'s
    // pre-download scan succeeds (while `tar` unpacks the staged release) and BEFORE
    // `set_default_locked`. Authoritative `guard_transition` inside the exclusive transition lock
    // MUST detect the new Store and refuse before changing `$XDG_BIN_HOME/af`!
    let real_tar = ["/usr/bin/tar", "/bin/tar"]
        .into_iter()
        .find(|candidate| Path::new(candidate).is_file())
        .expect("system tar binary");
    let tools_dir = sandbox.path("tools");
    std::fs::create_dir_all(&tools_dir).unwrap();
    let injected_store = sandbox.path("state/af/task/local/mid-install-race");
    let tar_wrapper = tools_dir.join("tar");
    write(
        &tar_wrapper,
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             mkdir -p \"{}\"\n\
             printf 'mid-install-wal-frames' > \"{}/events.sqlite-wal\"\n\
             exec \"{}\" \"$@\"\n",
            injected_store.display(),
            injected_store.display(),
            real_tar,
        ),
    );
    std::fs::set_permissions(&tar_wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let wrapped_path = format!("{}:{orig_path}", tools_dir.display());

    let mid_race = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .env("PATH", &wrapped_path)
        .args(["self", "update", "--version", &newer])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        mid_race.status.code(),
        Some(1),
        "update must refuse when unfinished work appears during installation: {}",
        out(&mid_race)
    );
    assert!(
        err(&mid_race).contains("refusing update") && err(&mid_race).contains("events.sqlite-wal"),
        "{}",
        err(&mid_race)
    );
    assert_eq!(
        sandbox.default_target().as_deref(),
        Some(VERSION),
        "default must remain on {VERSION} after mid-install TOCTOU refusal"
    );
    std::fs::remove_dir_all(&injected_store).unwrap();

    // (b) Holding the shared machine transition lock blocks guarded transitions and destructive
    // release operations (`update`, `remove`, `prune`, `uninstall`) while STILL allowing safe
    // alongside installation (`af self install <v>`) without changing the default!
    let lock_path = sandbox.path("state/af/transition.lock");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let shared_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    let shared_guard =
        nix::fcntl::Flock::lock(shared_file, nix::fcntl::FlockArg::LockSharedNonblock).unwrap();

    for args in [
        &["self", "update", "--version", newer.as_str()][..],
        &["self", "remove", "0.8.1"][..],
        &["self", "prune"][..],
        &["self", "uninstall"][..],
    ] {
        let refused = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            refused.status.code(),
            Some(1),
            "{args:?} must refuse while shared transition lock is held: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("machine transition lock"),
            "{args:?}: {}",
            err(&refused)
        );
    }
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(sandbox.path("data/af/versions/0.8.1/af").is_file());

    // Safe Choice #2 (`af self install <v>` alongside an existing default) still succeeds!
    sandbox.publish("0.8.2", false);
    sandbox.sign("0.8.2", &signer, None);
    let alongside = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "install", "0.8.2"])
        .output()
        .unwrap();
    assert!(alongside.status.success(), "{}", err(&alongside));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    drop(shared_guard);

    // (c) Holding the exclusive machine transition lock blocks a concurrent old-version
    // Store-mutating command (`af project show`) until the transition switches `$XDG_BIN_HOME/af`
    // to `<newer>`; once released, the delayed old-version binary observes the switched default
    // and refuses admission BEFORE creating a Project Store!
    let repo = sandbox.path("repo-delayed-writer");
    init_empty_git_repo(&repo);
    let excl_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    let excl_guard =
        nix::fcntl::Flock::lock(excl_file, nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap();

    let mut delayed = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert!(
        delayed.try_wait().unwrap().is_none(),
        "Store-mutating command must wait while exclusive transition lock is held"
    );

    // Switch default symlink to `<newer>` inside the exclusive lock, then drop the lock.
    let bin_link = sandbox.path("bin/af");
    let _ = std::fs::remove_file(&bin_link);
    std::os::unix::fs::symlink(
        sandbox.path(&format!("data/af/versions/{newer}/af")),
        &bin_link,
    )
    .unwrap();
    drop(excl_guard);

    let delayed_out = delayed.wait_with_output().unwrap();
    assert_eq!(
        delayed_out.status.code(),
        Some(1),
        "delayed old-version binary must refuse admission after default switched: {}",
        out(&delayed_out)
    );
    assert!(
        err(&delayed_out).contains("default af release changed"),
        "{}",
        err(&delayed_out)
    );
    assert!(
        !sandbox.path("state/af/project").exists(),
        "refused old-version writer must not create any Project Store"
    );
}

#[test]
fn scenario_result_views_drift_and_generated_columns_block_transitions() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let newer = next_release_version();
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    let inst_newer = sandbox
        .command(&real)
        .args(["self", "install", &newer])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(inst_newer.status.success(), "{}", err(&inst_newer));

    // Create and complete a genuine canonical Scenario run so the Store is idle while retaining
    // its transactionally derived `result_views` row.
    let sc = ScenarioFixture::start_waiting(&sandbox, &real, "sc-views-check");
    sc.complete(&sandbox, &real, "sc-views-check");

    let clean_st = sandbox
        .command(&real)
        .current_dir(sandbox.path("home"))
        .args(["self", "status", "--json"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(clean_st.status.success(), "{}", err(&clean_st));
    let clean_doc: serde_json::Value = serde_json::from_slice(&clean_st.stdout).unwrap();
    assert!(
        clean_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "completed canonical Scenario Store must be clean: {clean_doc}"
    );

    let (orig_doc, orig_digest): (String, String) = {
        let conn = rusqlite::Connection::open(&sc.db).unwrap();
        conn.query_row(
            "SELECT document, digest FROM result_views WHERE kind = 'run' AND label = 'sc-views-check'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };

    let assert_all_blocked = |label: &str, needle: &str| {
        let st = sandbox
            .command(&real)
            .current_dir(sandbox.path("home"))
            .args(["self", "status", "--json"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(st.status.success(), "{label}: {}", err(&st));
        let doc: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
        assert!(
            doc["active_work"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "unreadable_store"
                    && item["id"] == "scenarios.sqlite"
                    && item["writer_release"].is_null()
                    && item["state"].as_str().is_some_and(|s| s.contains(needle))),
            "{label}: {doc}"
        );
        for (args, expected) in [
            (
                &["self", "update", "--version", newer.as_str()][..],
                "refusing update",
            ),
            (
                &["self", "remove", newer.as_str()][..],
                "refusing to remove",
            ),
            (&["self", "uninstall"][..], "uninstall refused:"),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .current_dir(sandbox.path("home"))
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{label} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(expected),
                "{label} {args:?}: {}",
                err(&res)
            );
        }
    };

    // (a) Delete the retained run's `result_views` row -> MUST fail closed!
    {
        let conn = rusqlite::Connection::open(&sc.db).unwrap();
        conn.execute(
            "DELETE FROM result_views WHERE kind = 'run' AND label = 'sc-views-check'",
            [],
        )
        .unwrap();
    }
    assert_all_blocked(
        "deleted result_views row",
        "missing derived `run/sc-views-check` view",
    );

    // (b) Insert a canonical, validly-digested STALE `Recorded` view -> MUST fail closed!
    let mut stale: af_scenario::presentation::Recorded = serde_json::from_str(&orig_doc).unwrap();
    stale.status = "failed".to_string();
    stale.error = Some("stale-projection".to_string());
    let stale_doc = serde_json::to_string(&stale).unwrap();
    let stale_digest = af_scenario::contract::digest(stale_doc.as_bytes());
    {
        let conn = rusqlite::Connection::open(&sc.db).unwrap();
        conn.execute(
            "INSERT INTO result_views VALUES ('run', 'sc-views-check', ?1, ?2)",
            rusqlite::params![stale_doc, stale_digest],
        )
        .unwrap();
    }
    assert_all_blocked(
        "stale canonical result_views row",
        "stale or inconsistent `run/sc-views-check` view",
    );

    // Restore valid row, then add a VIRTUAL generated column (invisible to `PRAGMA table_info`,
    // detected by `PRAGMA table_xinfo`) -> MUST fail closed!
    {
        let conn = rusqlite::Connection::open(&sc.db).unwrap();
        conn.execute(
            "UPDATE result_views SET document = ?1, digest = ?2 WHERE kind = 'run' AND label = 'sc-views-check'",
            rusqlite::params![orig_doc, orig_digest],
        )
        .unwrap();
        conn.execute_batch(
            "ALTER TABLE journal ADD COLUMN sneak_gen INTEGER GENERATED ALWAYS AS (length(document)) VIRTUAL;",
        )
        .unwrap();
    }
    assert_all_blocked(
        "virtual generated column on journal",
        "generated or hidden column `sneak_gen`",
    );
}

#[test]
fn first_default_install_matching_running_version_and_uninstalled_managed_binary_fail_closed() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(VERSION, false);
    sandbox.sign(VERSION, &signer, None);

    // (a) With NO existing default (`default == None`) and a foreign-writer Store present,
    // `af self install <VERSION>` (matching `running_version()`!) MUST still scan Stores and
    // refuse BEFORE activating `<VERSION>` as the default!
    let foreign_store = sandbox.path("state/af/task/local/foreign-before-first-default");
    make_foreign_task_store(&foreign_store, Some("0.8.1"));
    let refused_first = sandbox
        .command(common::af_binary())
        .current_dir(sandbox.path("home"))
        .args(["self", "install", VERSION])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_first.status.code(),
        Some(1),
        "first-default install matching running_version() must fail closed on foreign Store: {}",
        out(&refused_first)
    );
    assert!(
        err(&refused_first).contains("af 0.8.1")
            && err(&refused_first).contains("no default was activated"),
        "{}",
        err(&refused_first)
    );
    assert!(
        sandbox.default_target().is_none(),
        "default symlink must remain absent after refused first-default install"
    );

    // Also verify unreadable/corrupt Store blocks first-default `af self install <VERSION>`.
    std::fs::remove_dir_all(&foreign_store).unwrap();
    let corrupt_store = sandbox.path("state/af/task/local/corrupt-before-first-default");
    std::fs::create_dir_all(&corrupt_store).unwrap();
    std::fs::write(corrupt_store.join("events.sqlite"), b"corrupt-db").unwrap();
    let refused_corrupt = sandbox
        .command(common::af_binary())
        .current_dir(sandbox.path("home"))
        .args(["self", "install", VERSION])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_corrupt.status.code(),
        Some(1),
        "{}",
        out(&refused_corrupt)
    );
    assert!(sandbox.default_target().is_none());
    std::fs::remove_dir_all(&corrupt_store).unwrap();

    // (b) Managed binary whose receipt was removed by `uninstall` BEFORE `acquire_shared_admission`
    // runs MUST NOT fall back to "unmanaged": it refuses admission and creates ZERO Store files!
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Delete receipt.toml (simulating uninstall teardown racing ahead of shared lock lookup).
    std::fs::remove_file(sandbox.versions().join(VERSION).join("receipt.toml")).unwrap();
    let repo = sandbox.path("repo-missing-receipt");
    init_empty_git_repo(&repo);
    let refused_writer = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_writer.status.code(),
        Some(1),
        "managed binary with deleted receipt must refuse Store admission: {}",
        out(&refused_writer)
    );
    assert!(
        err(&refused_writer).contains("uninstalled or removed"),
        "{}",
        err(&refused_writer)
    );
    assert!(
        !sandbox.path("state/af/project").exists(),
        "refused uninstalled managed binary must not create any Project Store"
    );
}

#[test]
fn round_10_same_version_update_channel_rollback_exemption_and_release_removal_refusals() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    // Publish 0.8.1 and 0.8.2 (`0.8.2` is newest stable tag in this release source, so
    // `af self channel stable` targets 0.8.2).
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.publish("0.8.2", false);
    sandbox.sign("0.8.2", &signer, None);

    // Install 0.8.1 as first default, adopt VERSION and activate VERSION (so rollback target is
    // 0.8.1), and install 0.8.2 alongside.
    let install_owner = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_owner.status.success(), "{}", err(&install_owner));
    let real = sandbox.adopt_real_binary();
    let activate_version = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(
        activate_version.status.success(),
        "{}",
        err(&activate_version)
    );
    let install_unrelated = sandbox
        .command(&real)
        .args(["self", "install", "0.8.2"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(
        install_unrelated.status.success(),
        "{}",
        err(&install_unrelated)
    );
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );

    // Create a foreign-writer Task Store owned solely by `0.8.1`.
    let foreign_store = sandbox.path("state/af/task/local/sole-owner-081");
    make_foreign_task_store(&foreign_store, Some("0.8.1"));

    // Item 1: `af self update --version <VERSION>` (same-version) MUST scan and refuse!
    let same_ver_refused = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        same_ver_refused.status.code(),
        Some(1),
        "same-version update must refuse when foreign Store exists: {}",
        out(&same_ver_refused)
    );
    assert!(
        err(&same_ver_refused).contains("refusing update"),
        "{}",
        err(&same_ver_refused)
    );

    // Item 2: `af self update --version 0.8.1` AND `af self channel stable` MUST refuse even
    // though `0.8.1` is the sole Store owner!
    let update_to_owner = sandbox
        .command(&real)
        .args(["self", "update", "--version", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        update_to_owner.status.code(),
        Some(1),
        "update targeting sole owner must still refuse: {}",
        out(&update_to_owner)
    );
    assert!(
        err(&update_to_owner).contains("refusing update"),
        "{}",
        err(&update_to_owner)
    );

    let channel_refused = sandbox
        .command(&real)
        .args(["self", "channel", "stable"])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        channel_refused.status.code(),
        Some(1),
        "channel switch must refuse while foreign-writer Store exists: {}",
        out(&channel_refused)
    );
    assert!(
        err(&channel_refused).contains("refusing channel switch"),
        "{}",
        err(&channel_refused)
    );

    // Item 3: `af self remove 0.8.2` (unrelated unpinned non-default release!) AND `af self prune`
    // MUST BOTH refuse while `0.8.1`'s foreign Store exists!
    let remove_unrelated = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.2"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        remove_unrelated.status.code(),
        Some(1),
        "remove of unrelated release must refuse while blocking Store exists: {}",
        out(&remove_unrelated)
    );
    assert!(
        err(&remove_unrelated).contains("refusing to remove af 0.8.2"),
        "{}",
        err(&remove_unrelated)
    );
    assert!(sandbox.versions().join("0.8.2/af").is_file());

    let prune_refused = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert_eq!(
        prune_refused.status.code(),
        Some(1),
        "prune must refuse while blocking Store exists: {}",
        out(&prune_refused)
    );
    assert!(
        err(&prune_refused).contains("refusing to prune installed releases"),
        "{}",
        err(&prune_refused)
    );
    assert!(sandbox.versions().join("0.8.1/af").is_file());
    assert!(sandbox.versions().join("0.8.2/af").is_file());

    // Item 2 positive control: `af self rollback` TO sole owner `0.8.1` SUCCEEDS!
    let rollback_ok = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        rollback_ok.status.success(),
        "rollback to sole owner 0.8.1 must succeed: {}",
        err(&rollback_ok)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));

    // Also test `af self channel stable` targeting `0.8.2` when `0.8.2` itself is the sole owner:
    // switch default back to VERSION, recreate foreign Store owned solely by `0.8.2`, and verify
    // `af self channel stable` (whose newest stable is `0.8.2`!) REFUSES!
    std::fs::remove_dir_all(&foreign_store).unwrap();
    let reactivate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(reactivate.status.success(), "{}", err(&reactivate));
    make_foreign_task_store(&foreign_store, Some("0.8.2"));
    let channel_to_owner = sandbox
        .command(&real)
        .args(["self", "channel", "stable"])
        .current_dir(sandbox.path("home"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        channel_to_owner.status.code(),
        Some(1),
        "channel switch targeting sole owner 0.8.2 must refuse: {}",
        out(&channel_to_owner)
    );
    assert!(
        err(&channel_to_owner).contains("refusing channel switch"),
        "{}",
        err(&channel_to_owner)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // Clean Stores: `remove 0.8.2`, `prune`, and same-version `update --version <VERSION>` all
    // succeed once idle!
    std::fs::remove_dir_all(&foreign_store).unwrap();
    let remove_ok = sandbox
        .command(&real)
        .args(["self", "remove", "0.8.2"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(remove_ok.status.success(), "{}", err(&remove_ok));
    assert!(!sandbox.versions().join("0.8.2").exists());

    let prune_ok = sandbox
        .command(&real)
        .args(["self", "prune"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(prune_ok.status.success(), "{}", err(&prune_ok));
    assert!(!sandbox.versions().join("0.8.1").exists());
}

#[test]
fn round_10_dot_and_parent_dir_symlink_store_paths_and_missing_dangling_default_admission() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);

    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));

    // Item 4: Symlinked Store directory spelled with `/.`, `/./`, and `/sub/..` in
    // `workspaces.toml`, `stores.toml`, and pin-guard `--state` MUST fail closed!
    let repo = sandbox.path("repo-dot-symlink");
    init_empty_git_repo(&repo);
    let real_target = sandbox.path("real-target-dir");
    std::fs::create_dir_all(real_target.join("sub")).unwrap();
    let sym_store = sandbox.path("sym-store-link");
    std::os::unix::fs::symlink(&real_target, &sym_store).unwrap();

    let dot_spelling = format!("{}/.", sym_store.display());
    let dot_slash_spelling = format!("{}/./", sym_store.display());
    let sub_parent_spelling = format!("{}/sub/..", sym_store.display());

    // 4a. `workspaces.toml` entries with `/.`, `/./`, and `/sub/..`.
    let proj_dir = sandbox.path("state/af/project/0123456789abcdef");
    std::fs::create_dir_all(&proj_dir).unwrap();
    drop(af_store::EventStore::open(proj_dir.join("events.sqlite")).unwrap());
    for bad_path in [&dot_spelling, &dot_slash_spelling, &sub_parent_spelling] {
        write(
            &proj_dir.join("workspaces.toml"),
            &format!(
                "version = 1\n\n[[workspaces]]\nid = \"ws-1\"\nlabel = \"dot-ws\"\npath = \"{}\"\nstate = \"{bad_path}\"\n",
                repo.display()
            ),
        );
        let refused = sandbox
            .command(&real)
            .args(["self", "update", "--version", &newer])
            .current_dir(sandbox.path("home"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            refused.status.code(),
            Some(1),
            "workspaces.toml {bad_path} must block update: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("workspaces.toml"),
            "{bad_path}: {}",
            err(&refused)
        );
    }
    std::fs::remove_dir_all(sandbox.path("state/af/project")).unwrap();

    // 4b. `stores.toml` entries with `/.`, `/./`, and `/sub/..`.
    for bad_path in [&dot_spelling, &dot_slash_spelling, &sub_parent_spelling] {
        write(
            &sandbox.path("state/af/stores.toml"),
            &format!(
                "version = 2\n\n[[store]]\npath = \"{bad_path}\"\nkind = \"task\"\nfirst_use_unix_ms = 1\nlast_use_unix_ms = 1\n"
            ),
        );
        let refused = sandbox
            .command(&real)
            .args(["self", "update", "--version", &newer])
            .current_dir(sandbox.path("home"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            refused.status.code(),
            Some(1),
            "stores.toml {bad_path} must block update: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("stores.toml"),
            "{bad_path}: {}",
            err(&refused)
        );
    }
    std::fs::remove_file(sandbox.path("state/af/stores.toml")).unwrap();

    // 4c. Pin-guard `--state <symlink>/.`, `--state <symlink>/./`, `--state <symlink>/sub/..`.
    write(
        &repo.join(".af/af.lock"),
        "version = 1\n\n[af]\nversion = \"0.8.1\"\n",
    );
    for bad_path in [&dot_spelling, &dot_slash_spelling, &sub_parent_spelling] {
        let refused_pin = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(["task", "plan", "--file", "dummy.toml", "--state", bad_path])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(
            refused_pin.status.code(),
            Some(1),
            "pin guard must refuse --state {bad_path}: {}",
            out(&refused_pin)
        );
        assert!(
            err(&refused_pin).contains("symlink"),
            "--state {bad_path}: {}",
            err(&refused_pin)
        );
    }
    std::fs::remove_file(repo.join(".af/af.lock")).unwrap();

    // Item 5: Managed binary invoked directly MUST require a valid `bin/af` symlink pointing to
    // `versions/<running>/af` — missing, dangling, external-target, or non-symlink `bin/af` MUST
    // all fail closed with zero Store creation!
    let bin_link = sandbox.path("bin/af");
    let outside_bin = sandbox.path("outside/af");
    write(&outside_bin, "#!/bin/sh\nexit 0\n");

    for case in ["missing", "dangling", "external", "regular-file"] {
        let _ = std::fs::remove_file(&bin_link);
        match case {
            "missing" => {}
            "dangling" => {
                std::os::unix::fs::symlink(sandbox.path("nowhere/af"), &bin_link).unwrap();
            }
            "external" => {
                std::os::unix::fs::symlink(&outside_bin, &bin_link).unwrap();
            }
            "regular-file" => {
                write(&bin_link, "#!/bin/sh\nexit 0\n");
            }
            _ => unreachable!(),
        }
        let refused = sandbox
            .command(&real)
            .current_dir(&repo)
            .args(["project", "show"])
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert_eq!(
            refused.status.code(),
            Some(1),
            "managed binary with {case} bin/af must refuse Store admission: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("no valid default"),
            "{case}: {}",
            err(&refused)
        );
        assert!(
            !sandbox.path("state/af/project").exists(),
            "{case}: refused managed binary must create ZERO Project Store files"
        );
    }

    // Explicit `AF_VERSION=<VERSION>` still authorizes execution cleanly, and restoring a valid
    // `bin/af` symlink restores default admission.
    let explicit_ok = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_VERSION", VERSION)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(
        explicit_ok.status.success(),
        "AF_VERSION={VERSION} should authorize managed binary: {}",
        err(&explicit_ok)
    );
}

#[test]
fn round_11_mixed_writers_dispatched_from_auth_challenge_and_orphan_scenario_wal() {
    let newer = next_release_version();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);

    // Install 0.8.1 as first default, adopt VERSION and activate VERSION (so rollback target is
    // 0.8.1).
    let install_old = sandbox
        .command(common::af_binary())
        .args(["self", "install", "0.8.1"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(install_old.status.success(), "{}", err(&install_old));
    let real = sandbox.adopt_real_binary();
    let activate = sandbox
        .command(&real)
        .args(["self", "update", "--version", VERSION])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(activate.status.success(), "{}", err(&activate));
    write(
        &sandbox.path("config/af/config.toml"),
        "[self]\nkeep_versions = 1\n",
    );

    // Item 1: Checkpointed mixed-writer (`[VERSION, 0.8.1]`) Task Store AND Project Store with
    // zero unfinished Tasks MUST fail closed BEFORE replay across status, update, rollback,
    // remove, prune, uninstall, and uninstall --purge!
    let make_mixed = |dir: &Path| {
        std::fs::create_dir_all(dir.join("cas/objects")).unwrap();
        drop(af_store::EventStore::open(dir.join("events.sqlite")).unwrap());
        {
            let conn = rusqlite::Connection::open(dir.join("events.sqlite")).unwrap();
            conn.execute_batch("DELETE FROM store_writers;").unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(dir.join("events.sqlite-shm"));
    };

    for (label, dir, expected_id) in [
        (
            "mixed Task Store",
            sandbox.path("state/af/task/local/mixed-task-round11"),
            "foreign-store",
        ),
        (
            "mixed Project Store",
            sandbox.path("state/af/project/1122334455667788"),
            "foreign-project-store",
        ),
    ] {
        make_mixed(&dir);
        let st = sandbox
            .command(&real)
            .args(["self", "status", "--json"])
            .current_dir(sandbox.path("home"))
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(st.status.success(), "{label}: {}", err(&st));
        let st_doc: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
        assert!(
            st_doc["active_work"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "unreadable_store"
                    && item["id"] == expected_id
                    && item["writer_release"].is_null()
                    && item["state"]
                        .as_str()
                        .is_some_and(|s| s.contains("multiple releases") && s.contains("0.8.1"))),
            "{label}: {st_doc}"
        );
        for (args, needle) in [
            (
                &["self", "update", "--version", newer.as_str()][..],
                "refusing update",
            ),
            (&["self", "rollback"][..], "refusing rollback"),
            (&["self", "remove", "0.8.1"][..], "refusing to remove"),
            (&["self", "prune"][..], "refusing to prune"),
            (&["self", "uninstall"][..], "uninstall refused:"),
            (&["self", "uninstall", "--purge"][..], "purge refused:"),
        ] {
            let res = sandbox
                .command(&real)
                .args(args)
                .current_dir(sandbox.path("home"))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(
                res.status.code(),
                Some(1),
                "{label} {args:?}: {}",
                out(&res)
            );
            assert!(
                err(&res).contains(needle),
                "{label} {args:?}: {}",
                err(&res)
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Item 4: Unregistered default Scenario directory (`$XDG_STATE_HOME/af/scenarios`) with NO
    // `runs/` and NO `events.sqlite` containing a non-empty orphan `events.sqlite-wal` MUST block
    // status, update, remove, prune, uninstall, and uninstall --purge without deleting the WAL!
    let scenarios_dir = sandbox.path("state/af/scenarios");
    std::fs::create_dir_all(&scenarios_dir).unwrap();
    let orphan_wal = scenarios_dir.join("events.sqlite-wal");
    std::fs::write(&orphan_wal, vec![0x5Au8; 4096]).unwrap();
    let wal_before = sha256_path(&orphan_wal);

    let st_wal = sandbox
        .command(&real)
        .args(["self", "status", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(st_wal.status.success(), "{}", err(&st_wal));
    let st_wal_doc: serde_json::Value = serde_json::from_slice(&st_wal.stdout).unwrap();
    assert!(
        st_wal_doc["active_work"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "unreadable_store"
                && item["id"] == "uncheckpointed-wal"
                && item["writer_release"].is_null()),
        "orphan events.sqlite-wal in default Scenario dir must appear in status: {st_wal_doc}"
    );
    for (args, needle) in [
        (
            &["self", "update", "--version", newer.as_str()][..],
            "refusing update",
        ),
        (&["self", "remove", "0.8.1"][..], "refusing to remove"),
        (&["self", "prune"][..], "refusing to prune"),
        (&["self", "uninstall"][..], "uninstall refused:"),
        (&["self", "uninstall", "--purge"][..], "purge refused:"),
    ] {
        let res = sandbox
            .command(&real)
            .args(args)
            .current_dir(sandbox.path("home"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1), "{args:?}: {}", out(&res));
        assert!(err(&res).contains(needle), "{args:?}: {}", err(&res));
    }
    assert!(
        orphan_wal.is_file() && sha256_path(&orphan_wal) == wal_before,
        "refused purge must leave orphan events.sqlite-wal untouched"
    );
    std::fs::remove_dir_all(&scenarios_dir).unwrap();

    // Switch default to `<newer>` so `real` (VERSION) is now superseded.
    let updated = sandbox
        .command(&real)
        .args(["self", "update", "--version", &newer])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    assert!(updated.status.success(), "{}", err(&updated));
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    // Item 2: A browser child hand-off carrying `AF_DISPATCHED_FROM=<VERSION>` (without
    // `AF_VERSION` or a matching `.af/af.lock`) MUST NOT bypass default-version admission once
    // the default moved to `<newer>`!
    let repo = sandbox.path("repo-browser-handoff");
    init_empty_git_repo(&repo);
    let _ = std::fs::remove_dir_all(sandbox.path("state/af/project"));
    let refused_handoff = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["project", "show"])
        .env("AF_DISPATCHED_FROM", VERSION)
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_handoff.status.code(),
        Some(1),
        "AF_DISPATCHED_FROM alone must not bypass superseded-default check: {}",
        out(&refused_handoff)
    );
    assert!(
        err(&refused_handoff).contains(&format!("changed to af {newer}")),
        "{}",
        err(&refused_handoff)
    );
    assert!(
        !sandbox.path("state/af/project").exists(),
        "refused superseded browser hand-off must create ZERO Project Store files"
    );

    // Item 3: `af lang auth-challenge` on the superseded managed binary MUST acquire shared
    // transition admission and refuse BEFORE opening/creating `runs.sqlite`!
    let afl_state = sandbox.path("state/afl");
    std::fs::create_dir_all(&afl_state).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&afl_state, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let inputs_file = sandbox.path("inputs.json");
    write(&inputs_file, "{}");
    let refused_challenge = sandbox
        .command(&real)
        .current_dir(&repo)
        .args([
            "lang",
            "auth-challenge",
            &format!("sha256:{}", "a".repeat(64)),
            "--inputs",
            inputs_file.to_str().unwrap(),
            "--on-behalf-of",
            "operator@example.com",
        ])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(
        refused_challenge.status.code(),
        Some(3),
        "superseded af lang auth-challenge must refuse admission: {}",
        out(&refused_challenge)
    );
    assert!(
        err(&refused_challenge).contains(&format!("changed to af {newer}")),
        "{}",
        err(&refused_challenge)
    );
    assert!(
        !afl_state.join("runs.sqlite").exists(),
        "refused auth-challenge must not create or mutate runs.sqlite"
    );
}
