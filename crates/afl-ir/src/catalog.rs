//! Closed signatures for the bundled packages used by the RC1 compiler.
use crate::model::{Trust, Type};

pub(crate) const AGENT: &str = "@std/agent@1";
pub(crate) const GIT: &str = "@af/git@1";
pub(crate) const GITHUB: &str = "@af/github@2";
pub(crate) const REVIEW: &str = "@af/review@1";
pub(crate) const EXEC: &str = "@std/exec@1";
pub(crate) const NOTIFY: &str = "@std/notify@1";
pub(crate) const TYPES: &str = "@std/types@1";

pub(crate) const REPO: &str = "@af/git@1.RepoSlug";
pub(crate) const SHA: &str = "@af/git@1.Sha";
pub(crate) const BRANCH: &str = "@af/git@1.Branch";

pub(crate) const PACKAGES: &[&str] = &[AGENT, GIT, GITHUB, REVIEW, EXEC, NOTIFY, TYPES];

pub(crate) fn known_package(package: &str) -> bool {
    PACKAGES.contains(&package) || package == "@std/control@1"
}

pub(crate) fn deferred(name: &str) -> bool {
    name.starts_with("@af/bench@")
        || name.starts_with("@std/bytestore@")
        || name.starts_with("@std/memory@")
        || name.starts_with("@std/calendar@")
        || name.starts_with("@std/control@")
            && name
                .split('.')
                .next_back()
                .is_some_and(|op| op.split('@').next() == Some("spawn_subrun"))
        || matches!(
            name,
            "@std/agent@1.triage_untrusted" | "@std/agent@1.triage_untrusted@1"
        )
}

pub(crate) fn domain(package: &str, name: &str) -> Option<Type> {
    match (package, name) {
        (GIT, "RepoSlug" | "Sha" | "Branch") | (TYPES, "Url" | "Slug" | "DateIso" | "Email") => {
            Some(Type::scalar(&format!("{package}.{name}")))
        }
        _ => schema(&format!("{package}/{name}")),
    }
}

pub(crate) fn ty(spec: &str) -> Type {
    if let Some(item) = spec.strip_prefix("[]") {
        return Type::list(ty(item));
    }
    if let Some(item) = spec.strip_prefix('?') {
        return Type::Optional(Box::new(ty(item)));
    }
    schema(spec).unwrap_or_else(|| Type::scalar(spec))
}

pub(crate) const REPORT: &str = "@std/agent@1/ReviewReport";
pub(crate) const EVAL: &str = "@std/agent@1/EvalVerdict";
pub(crate) const PATCH: &str = "@af/git@1/PatchCandidate";

pub(crate) fn schema(id: &str) -> Option<Type> {
    let fields = match id {
        REPORT => &[("blockers", "Int"), ("summary", "Text")][..],
        EVAL => &[("accepted", "Bool"), ("reason", "Text")],
        PATCH => &[("patch_ref", "ArtifactRef")],
        _ => return None,
    };
    Some(Type::Schema(
        id.into(),
        fields
            .iter()
            .map(|(name, spec)| ((*name).into(), ty(spec)))
            .collect(),
    ))
}

pub(crate) struct Operation {
    pub args: &'static [(&'static str, &'static str)],
    pub optional: &'static [&'static str],
    pub fields: &'static [(&'static str, &'static str)],
    pub verified_fields: &'static [&'static str],
    pub observation: bool,
    pub monitor_watch: bool,
    pub completion: Trust,
    pub min_pc: Trust,
    pub exclusion: bool,
    pub reconcile: bool,
    pub remote_mutation: bool,
}

impl Operation {
    fn new(
        args: &'static [(&'static str, &'static str)],
        fields: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            args,
            optional: &[],
            fields,
            verified_fields: &[],
            observation: false,
            monitor_watch: false,
            completion: Trust::TaskOutput,
            min_pc: Trust::Untrusted,
            exclusion: false,
            reconcile: false,
            remote_mutation: false,
        }
    }

    fn observer(mut self, fields: &'static [&'static str]) -> Self {
        self.observation = true;
        self.verified_fields = fields;
        self.completion = Trust::VerifiedOp;
        self
    }

    fn monitor_watch(mut self) -> Self {
        self.monitor_watch = true;
        self
    }

    fn mutation(mut self, exclusion: bool, reconcile: bool) -> Self {
        self.min_pc = Trust::VerifiedOp;
        self.exclusion = exclusion;
        self.reconcile = reconcile;
        self.remote_mutation = true;
        self.completion = Trust::VerifiedOp;
        self
    }
}

pub(crate) fn operation(package: &str, name: &str, version: &str) -> Option<Operation> {
    use Operation as Op;
    Some(match (package, name, version) {
        (GIT, "fetch_pr", "1") => Op::new(
            &[("repo", REPO), ("pr_number", "Int"), ("head_sha", SHA)],
            &[
                ("title", "Text"),
                ("changed_files_summary", "Text"),
                ("diff_ref", "ArtifactRef"),
                ("base_branch", BRANCH),
                ("base_sha", SHA),
                ("diff_digest", "Digest"),
                ("contributors", "[]Principal"),
                ("touches_protected_paths", "Bool"),
            ],
        )
        .observer(&[
            "diff_ref",
            "base_branch",
            "base_sha",
            "diff_digest",
            "contributors",
            "touches_protected_paths",
        ])
        .monitor_watch(),
        (GITHUB, "fetch_issue", "2") => Op::new(
            &[("repo", REPO), ("issue_number", "Int")],
            &[
                ("author", "Principal"),
                ("editors", "[]Principal"),
                ("title", "Text"),
                ("requirements_ref", "ArtifactRef"),
            ],
        )
        .observer(&["author", "editors"])
        .monitor_watch(),
        (GIT, "checkout_worktree", "1") => Op::new(
            &[("repo", REPO), ("branch", BRANCH), ("issue_number", "Int")],
            &[
                ("worktree_ref", "ArtifactRef"),
                ("tree_ref", "ArtifactRef"),
                ("base_sha", SHA),
                ("empty_diff_ref", "ArtifactRef"),
                ("empty_diff_digest", "Digest"),
            ],
        )
        .observer(&[
            "worktree_ref",
            "tree_ref",
            "base_sha",
            "empty_diff_ref",
            "empty_diff_digest",
        ]),
        (GIT, "merge", "1") => {
            let mut op = Op::new(
                &[
                    ("repo", REPO),
                    ("pr_number", "Int"),
                    ("base_branch", BRANCH),
                    ("base_sha", SHA),
                    ("head_sha", SHA),
                    ("diff_digest", "Digest"),
                    ("review_summary", "Text"),
                ],
                &[("commit_sha", SHA)],
            )
            .mutation(true, true);
            op.optional = &["review_summary"];
            op
        }
        (GIT, "tag", "1") => {
            Op::new(&[("repo", REPO), ("sha", SHA)], &[("commit_sha", SHA)]).mutation(false, false)
        }
        (GIT, "open_pr", "1") => Op::new(
            &[
                ("repo", REPO),
                ("base_branch", BRANCH),
                ("base_sha", SHA),
                ("head_sha", SHA),
                ("tree_ref", "ArtifactRef"),
                ("diff_ref", "ArtifactRef"),
                ("diff_digest", "Digest"),
                ("changed_paths", "[]Text"),
                ("evidence_digest", "Digest"),
                ("issue_number", "Int"),
                ("summary", "Text"),
            ],
            &[("pr_url", "Uri")],
        )
        .mutation(true, true),
        (GIT, "seal_snapshot", "1") => Op::new(
            &[
                ("base_tree_ref", "ArtifactRef"),
                ("patch_ref", "ArtifactRef"),
                ("base_sha", SHA),
            ],
            &[
                ("commit_sha", SHA),
                ("diff_ref", "ArtifactRef"),
                ("diff_digest", "Digest"),
                ("tree_ref", "ArtifactRef"),
                ("changed_paths", "[]Text"),
            ],
        ),
        (GIT, "release_worktree", "1") => Op::new(&[("worktree_ref", "ArtifactRef")], &[]),
        (EXEC, "run", "1") => Op::new(
            &[("tree_ref", "ArtifactRef"), ("profile", "Text")],
            &[
                ("passed", "Bool"),
                ("summary", "Text"),
                ("checks_digest", "Digest"),
            ],
        ),
        (REVIEW, "summarize_reviews", "1") => Op::new(
            &[
                ("findings", "[]@std/agent@1/ReviewReport"),
                ("optional_findings", "?@std/agent@1/ReviewReport"),
                ("diff_digest", "Digest"),
            ],
            &[("blocker_count", "Int")],
        ),
        (REVIEW, "evaluate_gate", "1") => Op::new(
            &[
                ("checks_passed", "Bool"),
                ("checks_summary", "Text"),
                ("bugs_report", REPORT),
                ("correctness_report", REPORT),
                ("diff_digest", "Digest"),
            ],
            &[("passed", "Bool"), ("feedback", "Text")],
        ),
        (REVIEW, "verify_goal", "1") => Op::new(
            &[
                ("evaluation", EVAL),
                ("commit_sha", SHA),
                ("diff_digest", "Digest"),
                ("checks_digest", "Digest"),
                ("changed_paths", "[]Text"),
                ("rounds_used", "Int"),
            ],
            &[
                ("accepted", "Bool"),
                ("reason", "Text"),
                ("pr_body", "Text"),
                ("evidence_digest", "Digest"),
                ("touches_protected_paths", "Bool"),
            ],
        ),
        (NOTIFY, "send", "1") => Op::new(&[("recipient", "Principal"), ("message", "Text")], &[]),
        _ => return None,
    })
}
