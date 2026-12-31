//! Closed signatures for the bundled packages used by the RC1 compiler.
use crate::model::{Trust, Type};

pub(crate) const AGENT: &str = "@std/agent@1";
pub(crate) const CONTROL: &str = "@std/control@1";
pub(crate) const BENCH: &str = "@af/bench@1";
pub(crate) const GIT: &str = "@af/git@1";
pub(crate) const GITHUB: &str = "@af/github@2";
pub(crate) const REPORT_PACKAGE: &str = "@af/report@1";
pub(crate) const REVIEW: &str = "@af/review@1";
pub(crate) const CALENDAR: &str = "@af/calendar@1";
pub(crate) const MEDIA: &str = "@af/media@1";
pub(crate) const LEDGER: &str = "@af/ledger@1";
pub(crate) const PODCAST: &str = "@af/podcast@1";
pub(crate) const RELEASE: &str = "@af/release@1";
pub(crate) const ISSUE_SYNC_REF: &str = "@ext/issue_sync_ref@1";
pub(crate) const ANOMALY_OBSERVER: &str = "@ext/af_anomaly_obs@1";
pub(crate) const EXEC: &str = "@std/exec@1";
pub(crate) const WORKSPACE: &str = "@af/workspace@1";
pub(crate) const FS: &str = "@std/fs@1";
pub(crate) const NOTIFY: &str = "@std/notify@1";
pub(crate) const TYPES: &str = "@std/types@1";

pub(crate) const REPO: &str = "@af/git@1.RepoSlug";
pub(crate) const SHA: &str = "@af/git@1.Sha";
pub(crate) const BRANCH: &str = "@af/git@1.Branch";
pub(crate) const REPO_TREE: &str = "@af/git@1.RepoTree";
pub(crate) const DIR_REF: &str = "@std/fs@1.DirRef";
pub(crate) const EMAIL: &str = "@std/types@1.Email";
pub(crate) const SLUG: &str = "@std/types@1.Slug";

pub(crate) const PACKAGES: &[&str] = &[
    AGENT,
    BENCH,
    GIT,
    GITHUB,
    REVIEW,
    REPORT_PACKAGE,
    CALENDAR,
    MEDIA,
    LEDGER,
    PODCAST,
    RELEASE,
    ISSUE_SYNC_REF,
    EXEC,
    WORKSPACE,
    FS,
    NOTIFY,
    TYPES,
];

pub(crate) fn known_package(package: &str) -> bool {
    PACKAGES.contains(&package) || matches!(package, CONTROL | ANOMALY_OBSERVER)
}

pub(crate) fn deferred(name: &str) -> bool {
    name.starts_with("@std/bytestore@")
        || name.starts_with("@std/memory@")
        || name.starts_with("@std/calendar@")
}

pub(crate) fn domain(package: &str, name: &str) -> Option<Type> {
    match (package, name) {
        (GIT, "RepoSlug" | "Sha" | "Branch" | "RepoTree")
        | (FS, "DirRef")
        | (TYPES, "Url" | "Slug" | "DateIso" | "Email") => {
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
pub(crate) const PATCH_PROPOSAL: &str = "@af/bench@1/PatchProposal";
pub(crate) const EXPERIMENT_METRIC: &str = "@af/bench@1/ExperimentMetric";
pub(crate) const HYPOTHESIS_NOTE: &str = "@af/bench@1/HypothesisNote";
pub(crate) const ARTWORK_OUTPUT: &str = "@af/media@1/ArtworkOutput";
pub(crate) const EPISODE_OUTLINE: &str = "@af/podcast@1/EpisodeOutline";
pub(crate) const QC_SUMMARY: &str = "@af/podcast@1/QcSummary";
pub(crate) const RELEASE_PLAN: &str = "@af/release@1/ReleasePlan";
pub(crate) const SYNC_RECORD: &str = "@ext/issue_sync_ref@1/SyncRecord";

pub(crate) fn schema(id: &str) -> Option<Type> {
    let fields = match id {
        "@af/report@1/Draft" => &[("body", "Text"), ("citations", "[]Text")][..],
        REPORT => &[("blockers", "Int"), ("summary", "Text")][..],
        EVAL => &[("accepted", "Bool"), ("reason", "Text")],
        PATCH => &[("patch_ref", "ArtifactRef")],
        PATCH_PROPOSAL => &[("hypothesis", "Text"), ("patch_ref", "ArtifactRef")],
        EXPERIMENT_METRIC => &[
            ("iter", "Int"),
            ("score", "Int"),
            ("report_digest", "Digest"),
            ("worker_fingerprint", "Text"),
        ],
        HYPOTHESIS_NOTE => &[
            ("iter", "Int"),
            ("metric_seq", "Int"),
            ("hypothesis", "Text"),
        ],
        ARTWORK_OUTPUT => &[("image_ref", "ArtifactRef"), ("image_digest", "Digest")],
        EPISODE_OUTLINE => &[
            ("title", "Text"),
            ("show_notes_markdown", "Text"),
            ("running_gag", "Text"),
            ("cue_sheet", "ArtifactRef"),
        ],
        QC_SUMMARY => &[("headline", "Text")],
        RELEASE_PLAN => &[
            ("version", "Text"),
            ("tag", "Text"),
            ("notes_markdown", "Text"),
        ],
        SYNC_RECORD => &[
            ("external_id", "Text"),
            ("synced", "Bool"),
            ("revision", "Int"),
        ],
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

/// Non-prose identity and configuration types eligible for JCS-verified promotion
/// in `@std/agent@1.triage_untrusted@1`. Free-form `Text` remains `TaskOutput`.
pub(crate) fn is_promotable_triage_type(ty: &Type) -> bool {
    match ty {
        Type::Scalar(name) => name != "Text" && name != "Provider",
        Type::List(inner) | Type::Optional(inner) => is_promotable_triage_type(inner),
        Type::Tuple(items) => !items.is_empty() && items.iter().all(is_promotable_triage_type),
        Type::Record(fields) | Type::Schema(_, fields) => {
            !fields.is_empty() && fields.values().all(is_promotable_triage_type)
        }
        _ => false,
    }
}

pub(crate) struct Operation {
    pub args: &'static [(&'static str, &'static str)],
    pub optional: &'static [&'static str],
    pub fields: &'static [(&'static str, &'static str)],
    pub verified_fields: &'static [&'static str],
    pub attested_independent_of: &'static [&'static str],
    pub observation: bool,
    pub monitor_watch: bool,
    pub completion: Trust,
    pub min_pc: Trust,
    pub exclusion: bool,
    pub reconcile: bool,
    pub remote_mutation: bool,
    pub suspend_wait: bool,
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
            attested_independent_of: &[],
            observation: false,
            monitor_watch: false,
            completion: Trust::TaskOutput,
            min_pc: Trust::Untrusted,
            exclusion: false,
            reconcile: false,
            remote_mutation: false,
            suspend_wait: false,
        }
    }

    fn observer(mut self, fields: &'static [&'static str]) -> Self {
        self.observation = true;
        self.verified_fields = fields;
        self.completion = Trust::VerifiedOp;
        self
    }

    fn independent(
        mut self,
        args: &'static [&'static str],
        fields: &'static [&'static str],
    ) -> Self {
        self.attested_independent_of = args;
        self.verified_fields = fields;
        self.completion = Trust::TaskOutput;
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

    fn suspend(mut self) -> Self {
        self.suspend_wait = true;
        self
    }
}

pub(crate) fn attestation_kind(operation: &str) -> &'static str {
    if operation == "@af/bench@1.run_patch@1" {
        "measurement"
    } else {
        "independent"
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
        (GIT, "inspect_candidate", "1") => Op::new(
            &[
                ("repo", REPO),
                ("base_sha", SHA),
                ("head_sha", SHA),
                ("diff_ref", "ArtifactRef"),
                ("diff_digest", "Digest"),
            ],
            &[
                ("repo", REPO),
                ("base_sha", SHA),
                ("head_sha", SHA),
                ("diff_ref", "ArtifactRef"),
                ("diff_digest", "Digest"),
                ("contributors", "[]Principal"),
            ],
        )
        .observer(&["contributors"]),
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
        (GITHUB, "list_issues", "1") => {
            let mut op = Op::new(
                &[("repo", "Text"), ("state", "Text"), ("limit", "Int")],
                &[("count", "Int"), ("issues_markdown", "Text")],
            )
            .observer(&["count"]);
            op.optional = &["state", "limit"];
            op
        }
        (GITHUB, "list_workflow_runs", "1") => {
            let mut op = Op::new(
                &[("repo", "Text"), ("workflow", "Text"), ("limit", "Int")],
                &[("count", "Int"), ("runs_markdown", "Text")],
            )
            .observer(&["count"]);
            op.optional = &["workflow", "limit"];
            op
        }
        (GIT, "read_files", "1") => {
            let mut op = Op::new(
                &[("root", "Text"), ("paths", "[]Text")],
                &[("count", "Int"), ("content_markdown", "Text")],
            )
            .observer(&["count"]);
            op.optional = &["root"];
            op
        }
        (GIT, "snapshot_repo", "1") => {
            let mut op = Op::new(
                &[
                    ("repo", REPO),
                    ("branch", BRANCH),
                    ("commit_sha", SHA),
                    ("history", "Text"),
                ],
                &[
                    ("tree_ref", REPO_TREE),
                    ("commit_sha", SHA),
                    ("git_tree_sha", SHA),
                ],
            )
            .observer(&["tree_ref", "commit_sha", "git_tree_sha"]);
            op.optional = &["branch", "commit_sha", "history"];
            op
        }
        (GIT, "checkout_worktree", "1") => Op::new(
            &[("repo", REPO), ("branch", BRANCH), ("issue_number", "Int")],
            &[
                ("worktree_ref", "ArtifactRef"),
                ("tree_ref", REPO_TREE),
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
        (GIT, "open_pr", "1") => {
            let mut op = Op::new(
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
            .mutation(true, true);
            op.optional = &["tree_ref", "evidence_digest", "issue_number"];
            op
        }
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
                ("tree_ref", REPO_TREE),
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
        (REPORT_PACKAGE, "seal", "1") => Op::new(
            &[
                ("source_tree", REPO_TREE),
                ("sources", "ArtifactRef"),
                ("draft", "@af/report@1/Draft"),
            ],
            &[("report", "ArtifactRef")],
        )
        .observer(&["report"]),
        (REPORT_PACKAGE, "check", "1") => Op::new(
            &[
                ("source_tree", REPO_TREE),
                ("sources", "ArtifactRef"),
                ("report", "ArtifactRef"),
            ],
            &[("receipt", "ArtifactRef"), ("passed", "Bool")],
        )
        .observer(&["receipt", "passed"]),
        (REPORT_PACKAGE, "validate", "1") => Op::new(
            &[
                ("source_tree", REPO_TREE),
                ("sources", "ArtifactRef"),
                ("report", "ArtifactRef"),
                ("receipt", "ArtifactRef"),
            ],
            &[
                ("report", "ArtifactRef"),
                ("receipt", "ArtifactRef"),
                ("passed", "Bool"),
            ],
        )
        .observer(&["report", "receipt", "passed"]),
        (REPORT_PACKAGE, "accept", "1") => Op::new(
            &[
                ("source_tree", REPO_TREE),
                ("sources", "ArtifactRef"),
                ("report", "ArtifactRef"),
                ("receipt", "ArtifactRef"),
                ("evaluation", EVAL),
            ],
            &[
                ("report", "ArtifactRef"),
                ("verification", "ArtifactRef"),
                ("accepted", "Bool"),
            ],
        )
        .observer(&["report", "verification", "accepted"]),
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
        (BENCH, "run_suite", "1") => Op::new(
            &[
                ("repo_ref", REPO),
                ("branch", BRANCH),
                ("metric", "Identifier"),
            ],
            &[
                ("verified_repo", REPO),
                ("verified_metric", "Identifier"),
                ("resolved_commit", SHA),
                ("tree_ref", "ArtifactRef"),
                ("empty_diff_ref", "ArtifactRef"),
                ("empty_diff_digest", "Digest"),
                ("score", "Int"),
                ("report_digest", "Digest"),
                ("worker_fingerprint", "Text"),
                ("harness_integrity_digest", "Digest"),
                ("profile_ref", "ArtifactRef"),
            ],
        )
        .observer(&[
            "verified_repo",
            "verified_metric",
            "resolved_commit",
            "tree_ref",
            "empty_diff_ref",
            "empty_diff_digest",
            "score",
            "report_digest",
            "worker_fingerprint",
            "harness_integrity_digest",
            "profile_ref",
        ]),
        (BENCH, "run_patch", "1") => Op::new(
            &[
                ("repo_ref", REPO),
                ("origin_base_sha", SHA),
                ("base_ref", SHA),
                ("patch_ref", "ArtifactRef"),
                ("metric", "Identifier"),
                ("expected_worker_fingerprint", "Text"),
            ],
            &[
                ("patch_sha", SHA),
                ("tree_ref", "ArtifactRef"),
                ("diff_ref", "ArtifactRef"),
                ("diff_digest", "Digest"),
                ("changed_paths", "[]Text"),
                ("report_digest", "Digest"),
                ("worker_fingerprint", "Text"),
                ("harness_integrity_digest", "Digest"),
                ("score", "Int"),
                ("touches_protected_paths", "Bool"),
            ],
        )
        .independent(
            &["base_ref", "patch_ref"],
            &[
                "score",
                "report_digest",
                "touches_protected_paths",
                "harness_integrity_digest",
                "worker_fingerprint",
            ],
        ),
        (BENCH, "evaluate_delta", "1") => {
            let mut op = Op::new(
                &[
                    ("baseline_report", "Digest"),
                    ("candidate_report", "Digest"),
                    ("expected_worker_fingerprint", "Text"),
                    ("actual_worker_fingerprint", "Text"),
                    ("harness_integrity_digest", "Digest"),
                    ("candidate_score", "Int"),
                    ("best_score", "Int"),
                ],
                &[
                    ("is_improvement", "Bool"),
                    ("measured_score", "Int"),
                    ("report_digest", "Digest"),
                ],
            );
            op.completion = Trust::VerifiedOp;
            op
        }
        (AGENT, "triage_untrusted", "1") => {
            let mut op = Op::new(
                &[
                    ("episode_slug", SLUG),
                    ("host_owner", "Principal"),
                    ("guest_email", EMAIL),
                    ("topic", "Text"),
                    ("guest_name", "Text"),
                    ("sponsor_fee_cents", "Int"),
                    ("target_release_at", "Timestamp"),
                ],
                &[
                    ("verified_host", "Principal"),
                    ("guest_email", EMAIL),
                    ("topic", "Text"),
                    ("guest_name", "Text"),
                    ("sponsor_fee_cents", "Int"),
                    ("target_release_at", "Timestamp"),
                    ("episode_slug", SLUG),
                ],
            );
            op.min_pc = Trust::VerifiedOp;
            op.completion = Trust::VerifiedOp;
            op
        }
        (CALENDAR, "propose_slots", "1") => Op::new(
            &[
                ("host", "Principal"),
                ("guest_email", EMAIL),
                ("duration", "Duration"),
                ("window_days", "Int"),
            ],
            &[("event_id", "Text"), ("confirmed", "Bool")],
        )
        .mutation(false, true),
        (CALENDAR, "event_status", "1") => Op::new(&[("event_id", "Text")], &[("state", "Text")])
            .observer(&["state"])
            .monitor_watch(),
        (CALENDAR, "remind_guest", "1") => {
            Op::new(&[("event_id", "Text")], &[("sent", "Bool")]).mutation(false, true)
        }
        (MEDIA, "record", "1") => Op::new(
            &[
                ("event_id", "Text"),
                ("episode_slug", SLUG),
                ("max_duration", "Duration"),
            ],
            &[("raw_capture", "ArtifactRef"), ("summary", "Text")],
        )
        .mutation(false, true)
        .suspend(),
        (MEDIA, "mix_and_master", "1") => Op::new(
            &[
                ("raw_capture", "ArtifactRef"),
                ("notes", "ArtifactRef"),
                ("target_lufs", "Int"),
            ],
            &[
                ("audio_ref", "ArtifactRef"),
                ("audio_digest", "Digest"),
                ("qc_report", "Text"),
            ],
        ),
        (MEDIA, "generate_art", "1") => Op::new(
            &[("title", "Text"), ("episode_slug", SLUG)],
            &[("image_ref", "ArtifactRef"), ("image_digest", "Digest")],
        ),
        (LEDGER, "disburse", "1") => Op::new(
            &[
                ("recipient", EMAIL),
                ("amount_cents", "Int"),
                ("memo", "Text"),
            ],
            &[("tx_id", "Text")],
        )
        .mutation(false, true),
        (LEDGER, "lookup_tx", "1") => Op::new(
            &[("tx_id", "Text")],
            &[("state", "Text"), ("amount_cents", "Int")],
        )
        .observer(&["state", "amount_cents"]),
        (PODCAST, "publish", "1") => Op::new(
            &[
                ("episode_slug", SLUG),
                ("title", "Text"),
                ("show_notes", "Text"),
                ("audio_ref", "ArtifactRef"),
                ("cover_ref", "ArtifactRef"),
                ("release_at", "Timestamp"),
            ],
            &[("episode_url", "Uri")],
        )
        .mutation(false, true),
        (PODCAST, "script_outline", "1") => Op::new(
            &[("topic", "Text"), ("guest_name", "Text")],
            &[
                ("title", "Text"),
                ("show_notes_markdown", "Text"),
                ("running_gag", "Text"),
                ("cue_sheet", "ArtifactRef"),
            ],
        ),
        (RELEASE, "prepare", "1") => Op::new(
            &[("repo", REPO), ("version", "Text"), ("base_sha", SHA)],
            &[
                ("release_id", "Text"),
                ("tag", "Text"),
                ("manifest_digest", "Digest"),
            ],
        )
        .observer(&["release_id", "tag", "manifest_digest"]),
        (RELEASE, "verify_artifacts", "1") => Op::new(
            &[("release_id", "Text"), ("manifest_digest", "Digest")],
            &[("verified", "Bool"), ("checks_digest", "Digest")],
        )
        .observer(&["verified", "checks_digest"]),
        (RELEASE, "publish", "1") => Op::new(
            &[
                ("repo", REPO),
                ("release_id", "Text"),
                ("tag", "Text"),
                ("manifest_digest", "Digest"),
            ],
            &[("release_url", "Uri"), ("published_at", "Timestamp")],
        )
        .mutation(false, true),
        (RELEASE, "rollback", "1") => Op::new(
            &[("repo", REPO), ("release_id", "Text"), ("reason", "Text")],
            &[("rolled_back", "Bool")],
        )
        .mutation(false, true),
        (ANOMALY_OBSERVER, "scan", "1") => Op::new(
            &[],
            &[
                ("fingerprint", "Text"),
                ("detector", "Text"),
                ("evidence", "ArtifactRef"),
                ("state", "Text"),
                ("cooldown_slot", "Int"),
            ],
        )
        .monitor_watch(),
        (ISSUE_SYNC_REF, "sync_issue", "1") => Op::new(
            &[("issue_key", "Text"), ("title", "Text"), ("state", "Text")],
            &[
                ("external_id", "Text"),
                ("synced", "Bool"),
                ("revision", "Int"),
            ],
        )
        .mutation(false, true),
        (ISSUE_SYNC_REF, "fetch_status", "1") => Op::new(
            &[("external_id", "Text")],
            &[("state", "Text"), ("revision", "Int")],
        )
        .observer(&["state", "revision"]),
        _ => return None,
    })
}
