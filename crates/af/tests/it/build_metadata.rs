//! Git metadata dependencies must work in both normal checkouts and linked worktrees.
use std::{path::Path, process::Command};

use crate::help_hygiene::build::emit_git_metadata;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn build_metadata_watches_existing_git_paths_and_current_branch() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    git(&repo, &["config", "user.name", "fixture"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "initial"]);
    let worktree = temp.path().join("worktree");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-qb",
            "linked",
            worktree.to_str().unwrap(),
        ],
    );
    for checkout in [&repo, &worktree] {
        // Packing the main checkout's refs also packs the linked branch. A new
        // commit guarantees a loose ref at the start of each checkout's cases.
        git(checkout, &["commit", "--allow-empty", "-qm", "loose"]);
        for packed in [false, true] {
            if packed {
                git(checkout, &["pack-refs", "--all", "--prune"]);
            }
            let mut directives = Vec::new();
            emit_git_metadata(checkout, |line| directives.push(line));
            let expected = git(checkout, &["rev-parse", "--short=12", "HEAD"]);
            assert!(directives.contains(&format!("cargo:rustc-env=AF_GIT_COMMIT={expected}")));
            let watches: Vec<_> = directives
                .iter()
                .filter_map(|line| line.strip_prefix("cargo:rerun-if-changed="))
                .collect();
            assert!(!watches.is_empty());
            assert!(
                watches
                    .iter()
                    .map(Path::new)
                    .all(|path| path.is_absolute() && path.exists()),
                "{watches:?}"
            );
            let head = git(
                checkout,
                &["rev-parse", "--path-format=absolute", "--git-path", "HEAD"],
            );
            assert!(watches.contains(&head.as_str()));
            let branch = git(checkout, &["symbolic-ref", "HEAD"]);
            let branch_path = git(
                checkout,
                &["rev-parse", "--path-format=absolute", "--git-path", &branch],
            );
            assert_eq!(Path::new(&branch_path).is_file(), !packed);
            if !packed {
                assert!(watches.contains(&branch_path.as_str()));
            }
            assert!(
                watches
                    .iter()
                    .any(|watch| Path::new(&branch_path).starts_with(watch)),
                "new loose refs must invalidate metadata: {watches:?}"
            );
            if packed {
                let packed_path = git(
                    checkout,
                    &[
                        "rev-parse",
                        "--path-format=absolute",
                        "--git-path",
                        "packed-refs",
                    ],
                );
                assert!(watches.contains(&packed_path.as_str()));
            }
            git(checkout, &["commit", "--allow-empty", "-qm", "advance"]);
            let mut advanced = Vec::new();
            emit_git_metadata(checkout, |line| advanced.push(line));
            let next = git(checkout, &["rev-parse", "--short=12", "HEAD"]);
            assert_ne!(expected, next);
            assert!(advanced.contains(&format!("cargo:rustc-env=AF_GIT_COMMIT={next}")));
        }
    }
}
