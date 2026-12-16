# AFLIP-2026-12-16-autonomous-pr-publication — Autonomous non-issue PR publication authority in @af/git@1

Kind: package
Requires: none
Supersedes: none

## Problem

On `afactory` `main` (`e15ee7988`), `@af/git@1.open_pr@1` and its native verification and publication pipeline assume every pull request originates from a pre-existing GitHub issue with resolved affected principals:

1. **Issue-only `E0503` exclusion and native verification coupling:** `crates/afl-ir/src/catalog.rs:301-317` marks `@af/git@1.open_pr@1` with `exclusion = true` and mandatory `issue_number: Int`. `crates/afl-ir/src/authority.rs:331-370` statically rejects `open_pr@1` unless the workflow previously called `@af/github@2.fetch_issue@2` for the same `(repo, issue_number)` and placed `issue.author` and `issue.editors` in `decide.exclude` (`E0503`). At native execution time, `crates/afl-engine/src/reducer/review.rs:484-501` requires positive `in.issue_number`, `crates/afl-engine/src/reducer/effects.rs:684-705` resolves verification frames exclusively for `OPEN` + `@af/review@1.verify_goal@1`, and `crates/afl-engine/src/publication/report.rs:43-65,188,227-239,402-403` and `publication/github.rs:386` hardcode positive `issue: i64` in `afl/run-report@1` and PR titles.
2. **Missing `pr_number` return field:** `@af/git@1.open_pr@1` returns only `{ pr_url: Uri }` (`catalog.rs:315`), preventing autonomous workflows (such as `af_anomaly_guardian` in `system-workflows/af-anomaly-guardian-spec.md`, SHA-256 `39b8fafd6a0ab49ffe7ec97dc400ae6097c01c7932063ae4c121a5bc19f586de`, or a post-rollout performance regression watcher) from consuming a typed `pr_number: Int` without fragile URL parsing.
3. **Strict-output mock compatibility:** Adding a required `pr_number` output field in place on `@af/git@1.open_pr@1` would break every existing strict simulation (`mocks_mode: "strict"`, `E0803`), whereas adding a distinct operation keeps issue-workflow source semantics and strict `open_pr@1` mocks intact.

Three independent baseline excerpts on `e15ee7988` (assuming surrounding workflow declarations, sealed candidate values, and exact `approve_pr` bindings):

```afl
// Excerpt 1 — omitting `issue_number` on `git.open_pr@1` fails E0201 immediately (steps.rs:400-408, before receipt check):
require approve_pr is "open_pr" else cancel("Declined")
step opened = call git.open_pr@1(
  repo: in.repo, base_branch: in.base_branch, base_sha: worktree.base_sha,
  head_sha: sealed.commit_sha, tree_ref: sealed.tree_ref,
  diff_ref: sealed.diff_ref, diff_digest: sealed.diff_digest,
  changed_paths: sealed.changed_paths, evidence_digest: eval_gate.evidence_digest,
  summary: eval_gate.pr_body, endorse_with: approve_pr
)
```

```afl
// Excerpt 2 — valid `issue_number`, proven authorized choice, and exact `bind`, but no prior `gh.fetch_issue@2`
// matching `(repo, issue_number)` and no `issue.author`/`issue.editors` in `exclude` (reaches authority.rs:331-370; fails E0503):
require approve_pr is "open_pr" else cancel("Declined")
step opened = call git.open_pr@1(
  repo: in.repo, issue_number: 1, base_branch: in.base_branch, base_sha: worktree.base_sha,
  head_sha: sealed.commit_sha, tree_ref: sealed.tree_ref,
  diff_ref: sealed.diff_ref, diff_digest: sealed.diff_digest,
  changed_paths: sealed.changed_paths, evidence_digest: eval_gate.evidence_digest,
  summary: eval_gate.pr_body, endorse_with: approve_pr
)
```

```afl
// Excerpt 3 — valid issue-bound `git.open_pr@1` call projecting `pr_number` fails E0201 (catalog.rs:315 returns `{ pr_url }` only):
let pr_num = opened.pr_number
```

## Proposed behavior

Preserve `@af/git@1.open_pr@1`, `@af/git@1.checkout_worktree@1`, and `@af/review@1.verify_goal@1` unchanged for issue-bound workflows, and add three dedicated package operations — **`@af/git@1.open_autonomous_pr@1`**, **`@af/review@1.verify_autonomous_goal@1`**, and **`@af/git@1.checkout_worktree@2`** (all proposed names) — with no new Layer-0 language construct and no change to `afl-trust/1`, `afl/signed-decision@3`, `afl/git-dispatch@1`, or `Receipt::Open { number }`. Initial live availability is scoped strictly to **directly admitted root workflows** (`publication/mod.rs:496,641`); parent/child Guardian integration (`spawn_subrun@1` child publication authority and typed child-result retrieval beyond `steps.rs:1058-1085`) is recorded as a separate follow-up dependency.

### 1. Operation signature, canonical optional arguments, and crash-safe Gate 6 accounting

- **Operation ID:** `@af/git@1.open_autonomous_pr@1` (`effect_class = reconcilable_mutation`).
- **Authorized decision choice literal:** Extends the existing exact-choice enforcement (`"open_pr"` and `"merge"` at `crates/afl-engine/src/publication/mod.rs:508-515,645-650`) with the single exact choice literal `"open_autonomous_pr"`.
- **Required business arguments:**
  - `repo: @af/git@1.RepoSlug` (`VerifiedOp` or `within policy.allowed_repos` and signed `WorkflowPolicy.repositories`)
  - `base_branch: @af/git@1.Branch`, `base_sha: @af/git@1.Sha`, `head_sha: @af/git@1.Sha`
  - `tree_ref: ArtifactRef`, `diff_ref: ArtifactRef`, `diff_digest: Digest`, `changed_paths: List<Text>`
  - `evidence_digest: Digest` (matching the unique completed `@af/review@1.verify_autonomous_goal@1` frame)
  - `origin_evidence_digest: Digest` (subject to verified observation production and provenance in §3)
  - `summary: Text`
- **Optional business arguments and golden `afl/signed-decision@3` consumer encoding:**
  - `tracking_ref: Text` — when supplied, must be non-empty UTF-8 text of length `1..=128` bytes containing no ASCII control characters or newlines.
  - `prior_pr_number: Int` — when supplied, must be strictly positive (`> 0`).
  - **Preserving `afl/signed-decision@3` encoder (`crates/afl-engine/src/approval/encoding.rs:42-46,87-88,105-113`):** The operation-specific consumer binding record for `open_autonomous_pr@1` always includes both keys using the existing generic `Bindable` encoder (`Bindable::Optional(None)` → `null`; `Bindable::Optional(Some(Text(s)))` → JSON string `s`; `Bindable::Optional(Some(Int(n)))` → `{"$i64": "<decimal>"}`). Absence is strictly distinct from every supplied value:
    - Golden consumer binding fragment when both optional arguments are omitted:
      `{"prior_pr_number":null,"tracking_ref":null}`
    - Golden consumer binding fragment when `tracking_ref: "anom-42"` and `prior_pr_number: 17` are supplied:
      `{"prior_pr_number":{"$i64":"17"},"tracking_ref":"anom-42"}`
  - Exact presence and value of every supplied optional argument must appear in `decide.bind` (`E0506`), `afl/publication-gate@2`, and `afl/run-report@2`; any post-approval addition, removal, or substitution fails exact consumer binding (`Error::Binding`) with zero remote mutations.
- **Return fields:** `{ pr_url: Uri, pr_number: Int }` (both `VerifiedOp`, bounded by package ceiling). Keep persisted `Receipt::Open { number: i64 }` (`crates/afl-engine/src/publication/mod.rs:542-547`) unchanged and derive `pr_url` deterministically from `(authenticated repo, Receipt::Open.number)` identically to `crates/af/src/lang/lifecycle/publication.rs:387-390` (ensuring `pr_url` and `pr_number` can never disagree and preserving receipt wire bytes per ADR-0145).
- **Effect contract, Gate 6 branch preparation accounting, and crash-safe cumulative active allowance (`afl/store@33`):**
  - Preserves atomic leased-ref creation (`expected-old-oid = ZERO_OID`), remote `base_branch == base_sha` precheck, `E_idem` reconciliation without blind resending, and cumulative `changed_paths` / `diff_digest` recomputation.
  - **Static Gate 6 preparation accounting across ALL branches:** Because native decision preparation (`reducer/effects.rs:185-228`) runs **before** the user selects approve or reject, Gate 6 statically charges preparation active time (`timeout` bound of the endorsed publication step) **prior to branching** on every reachable outcome of `decide` (so a `10s` publication timeout + `1s` reconcile timeout alongside a `15s` rejection branch charges `10s + max(1s, 15s) = 25s`, never `max(11s, 15s) = 15s`), retaining checked `u64` arithmetic, retry/backoff, cancellation grace, enclosing-loop multipliers, and wait-wall accounting for decision expiry (`authority.rs:215-220`). Insufficient active budget fails statically with `E0701`; missing finite timeout fails with `E0702`.
  - **Crash-safe durable phase and budget ledger (`afl/store@33`):** Replace fresh `Instant` resets (`effects.rs:190-191,347-349,1038-1050`) and repeated preparation (`reducer/effects.rs:185-230`, `reducer/decision.rs:144-175`, `publication/mod.rs:460-485`), while building on existing reservation-backed recovery (`publication/mod.rs:668-687`), with one durable per-frame ledger `(run_id, frame_key)` tracking `(phase ∈ {Preparing, WaitingDecision, Dispatching, Reconciling, Settled}, attempt_started_at_ms, remaining_prep_dispatch_ms, remaining_reconcile_ms, prepared_decision_ref, signed_approval_ref)`:
    1. **Single durable preparation:** Persist `phase = Preparing` and `attempt_started_at_ms` **before** preparation begins; on completion, atomically deduct elapsed active time (`>= 1 ms` ceiling) from `remaining_prep_dispatch_ms`, persist `prepared_decision_ref`, and transition to `WaitingDecision`. Both decision hooks and final decision wait reuse `prepared_decision_ref` (eliminating double preparation).
    2. **Durable `Dispatching` + persisted verified signed approval before ANY post-approval preflight work:** Immediately upon receiving and verifying a signed approval response — **atomically with entering `phase = Dispatching` and BEFORE checkpointing the approved decision frame** (`reducer/effects.rs:244-262`, `storage/mod.rs:520-526,664-675,805-812`) and **before** any post-approval publication work (publication repository reconstruction, cumulative diff recomputation, remote base precheck, live authority checks, and `afl/run-report@2` signing per `lifecycle/publication.rs:177-209`, `publication/mod.rs:690-795`) — durably persist `signed_approval_ref` (exact verified `SignedDecision` response bytes bound to `prepared_decision_ref` and `(run_id, consumer_frame)`), `phase = Dispatching`, and `attempt_started_at_ms`, enforcing `remaining_prep_dispatch_ms` as a running deadline across preflight, `EffectKey` reservation, and remote send. Single-use approval consumption remains atomic with `EffectKey` reservation (`approval/mod.rs:1041-1115`). Before each reconciliation lookup, persist `phase = Reconciling` and `attempt_started_at_ms`, atomically deducting elapsed time from `remaining_reconcile_ms`.
    3. **Conservative charging of interrupted intervals across crash/resume (both before and after `EffectKey` reservation):** On recovery from an active phase (`Preparing` without `prepared_decision_ref`, `Dispatching`, or `Reconciling`), deduct the verified elapsed monotonic interval if a bounded host-clock receipt proves it; **if the interrupted interval cannot be bounded across a crash or reboot, exhaust that phase's remaining allowance immediately and fail closed**:
       - Exhausted `Preparing` before `EffectKey` reservation fails closed with **0 sends**.
       - Crash during `Dispatching` **before** an `EffectKey` reservation exists uses the conservatively reduced `remaining_prep_dispatch_ms` balance (never resetting to the original timeout): if exhausted, fail closed with **0 sends**; if provably positive, resume in a fresh process (`lifecycle.rs:1139-1145`, `reducer/effects.rs:370-375`) without operator resubmission by loading persisted `signed_approval_ref`, revalidating it against current trust authority, expiry, and exact consumer binding under the reduced running deadline, and completing atomic `EffectKey` reservation + approval consumption + dispatch.
       - Crash during `Dispatching` **after** an `EffectKey` reservation exists never issues a second send and transitions strictly to `Reconciling` bounded by cumulative `remaining_reconcile_ms`.
       - Crash or exhaustion during `Reconciling` preserves the `EffectKey` reservation and fails closed with **0 duplicate sends**.

### 2. Issue-independent native verification gate (`@af/review@1.verify_autonomous_goal@1` + `afl/publication-gate@2`)

- Add `@af/review@1.verify_autonomous_goal@1` (`effect_class = read_only`) inheriting the exact six arguments of `@af/review@1.verify_goal@1` (`evaluation`, `commit_sha`, `diff_digest`, `checks_digest`, `changed_paths`, `rounds_used` per `crates/afl-ir/src/catalog.rs:359-367`, resolving native review receipts internally per `reducer/review.rs:328-402`) plus `origin_evidence_digest: Digest` and optional `tracking_ref: Text` / `prior_pr_number: Int` (without resolving `in.issue_number`, closing `reducer/review.rs:484-501`).
- **Versioned gate evidence (`afl/publication-gate@2`, per ADR-0145):** Version `afl/publication-gate@1` (`crates/afl-engine/src/publication/mod.rs:91-98,120-140`, `reducer/review.rs:407-426`) to `schema = "afl/publication-gate@2"` (failing closed on `@1` in the new release, upgrading all writers, readers, schemas, and fixtures together), adding a closed tagged `subject_origin` field:
  - `{"kind": "issue", "issue": <positive i64>}` for `verify_goal@1` / `open_pr@1`, or
  - `{"kind": "autonomous", "origin_evidence_digest": <Digest>, "origin_producer_op": <op_id>, "origin_frame": <FrameKey@1>, "origin_output_field": <field_name>, "origin_repo": <RepoSlug>, "tracking_ref": <null | Text>, "prior_pr_number": <null | positive i64>}` for `verify_autonomous_goal@1` / `open_autonomous_pr@1`.
- Computes `touches_protected_paths` against `@af/git@1.open_autonomous_pr@1`, builds the canonical autonomous PR body (§5), and persists authenticated `afl/publication-gate@2` in the Store.
- Extend `publication_gate` (`crates/afl-engine/src/reducer/effects.rs:684-705`) so `OPEN_AUTONOMOUS` requires **exactly one** matching, completed `@af/review@1.verify_autonomous_goal@1` frame with `accepted == true`, `evidence_digest == call.arguments["evidence_digest"]`, **and** exact equality across candidate, complete `subject_origin` (producer op, frame, output field, repo scope, `origin_evidence_digest`), and both optional arguments across verifier, decision preparation, dispatch, replay, and detached report verification.

### 3. Observation production trust and provenance for `origin_evidence_digest`

Because mandatory independent agent reviews and evaluation drop continuation `pc_trust` to `TaskOutput` or lower — and including ordinary `Untrusted` inputs such as `in.tracking_ref` in an agent context lowers continuation `pc_trust` to `Untrusted` (`crates/afl-ir/src/compiler.rs:435-443`, `steps.rs:1239,1367-1380,1434-1438`, `model.rs:21-34,377-379`, `reducer/review.rs:371-402`) — while `endorse_with` substitutes `HumanSigned` at the endorsed call (`steps.rs:545-585`), `open_autonomous_pr@1` enforces **both** rules without rejecting agent-reviewed workflows:

1. **Verified observation production and unswitched data flow (not pre-endorsement call-site `pc_trust`):**
   - `origin_evidence_digest` must carry original pre-endorsement **value trust `>= VerifiedOp`**, produced by an admitted origin-producer frame executed under entry control trust `>= VerifiedOp`.
   - Its data-flow path from the producer frame to `verify_autonomous_goal@1` and `open_autonomous_pr@1` must not pass through any conditional branch or reassignment whose selector trust is `< VerifiedOp` (explicitly prohibiting untrusted control flow from switching between two independently verified observations).
   - Exact human endorsement (`endorse_with: approve_pr`) authorizes the lowered (`TaskOutput` or `Untrusted`) publication continuation and candidate artifacts (`diff_digest`, `summary`, etc.) exactly as in `open_pr@1`, while **never** substituting for the original value trust, production control trust, or verified provenance of `origin_evidence_digest` (`E0401` on violation).
2. **Initial eligible origin-producer operation and authenticated repository scope:**
   - Initially, the sole admitted origin producer on `e15ee7988` is **`@af/bench@1.run_suite@1`** (`SandboxExec` per `trust.rs:95-100`, signature and observer contract at `crates/afl-ir/src/catalog.rs:377-409` and `crates/afl-engine/src/reducer/bench.rs:83-119`, authenticated output field `report_digest`, repository scope established directly by its authenticated `verified_repo`, under signed `[packages."@af/bench@1"]` admitting `allowed_attestations = ["observation"]`).
   - Git/worktree operations (such as `git.checkout_worktree@1.empty_diff_digest`) are **not** admitted origin producers. Delta producers (`@af/bench@1.evaluate_delta@1`, which follows `TaskOutput`-completing `run_patch@1` at `catalog.rs:189-197,432-441` and `steps.rs:674-698`) and generic `@ext/*` observers (`AFLIP-2026-12-16-ext-manifest-catalog-and-open-policy`) are deferred until their dedicated producer-entry and observation admission contracts are specified.
   - Require exact unambiguous single-frame provenance: if two distinct producer frames yield the same `origin_evidence_digest` value (or no unique matching producer frame exists), fail closed (`Error::AmbiguousOriginEvidence`), and verify `origin_repo == call.arguments["repo"]` (rejecting repo A's benchmark report when publishing to repo B with `E0401` / `Error::Trust`).

Positive root-workflow excerpt adapted from `docs/design/afl-v1/scenarios/af-dev-issue.afl:35-232` (declared agents, typed providers, `"task"` check receipt, mounted review/evaluation contexts, independent evaluator `EvalVerdict`, and matching typed `in.base_branch`; note that including `Untrusted` `in.tracking_ref` in `impl_ctx` lowers this fixture's continuation `pc_trust` to `Untrusted`, authorized by exact endorsement while `baseline.report_digest` retains `VerifiedOp` production provenance):

```afl
// Inside an admitted root workflow (signed [packages."@af/bench@1"] includes allowed_attestations = ["observation"]):
// Inputs: repo: git.RepoSlug within policy.allowed_repos, metric: Identifier within policy.allowed_metrics,
//         base_branch: git.Branch = "main", tracking_ref: Text
// Agents declared from `agent template af_worker { timeout: 25m }` (matching af-dev-issue.afl:29-87):
//   implementer          (provider: env.codex_sol,   result_schema: "@af/git@1/PatchCandidate", tools: [exec.run, git.apply_patch])
//   bugs_reviewer        (provider: env.pi_kimi,     read_only: true, result_schema: "@std/agent@1/ReviewReport")
//   correctness_reviewer (provider: env.codex_astra, read_only: true, result_schema: "@std/agent@1/ReviewReport")
//   evaluator            (provider: env.codex_terra, read_only: true, result_schema: "@std/agent@1/EvalVerdict")

step baseline = call bench.run_suite@1(
  repo_ref: in.repo, branch: "main", metric: in.metric, timeout: 5m
)
step worktree = call git.checkout_worktree@2(repo: in.repo, branch: in.base_branch, timeout: 1m)
cleanup(on: always) {
  step rm_wt = call git.release_worktree@1(worktree_ref: worktree.worktree_ref, timeout: 2m)
}

context impl_ctx {
  include: [in.tracking_ref, baseline.report_digest]
  mounts: { source_tree: worktree.tree_ref, prior_diff: worktree.empty_diff_ref }
  max_tokens: 64000
  on_overflow: fail
}
step candidate = agent.run(
  agent: implementer, context: impl_ctx,
  input: { round: 0, base_sha: worktree.base_sha, base_tree_ref: worktree.tree_ref, prior_sha: worktree.base_sha },
  timeout: 25m
)
step snap = call git.seal_snapshot@1(
  base_tree_ref: worktree.tree_ref, patch_ref: candidate.patch_ref, base_sha: worktree.base_sha, timeout: 1m
)
step checks = call exec.run@1(tree_ref: snap.tree_ref, profile: "task", timeout: 20m)

context rev_ctx {
  include: [in.tracking_ref, checks.summary]
  mounts: { diff_patch: snap.diff_ref }
  max_tokens: 48000
  on_overflow: fail
}
step reviews = parallel(max_concurrency: 2, fail_fast: false) {
  bugs: agent.run(agent: bugs_reviewer, context: rev_ctx, input: { focus: "bugs" })
  correctness: agent.run(agent: correctness_reviewer, context: rev_ctx, input: { focus: "correctness" })
}
step gate = call rev.evaluate_gate@1(
  checks_passed: checks.passed, checks_summary: checks.summary,
  bugs_report: reviews.bugs, correctness_report: reviews.correctness,
  diff_digest: snap.diff_digest, timeout: 5m
)
require gate.passed else cancel("Gate failed: " + gate.feedback)

context eval_ctx {
  include: [in.tracking_ref, gate.feedback, snap.commit_sha]
  mounts: { candidate_tree: snap.tree_ref, candidate_diff: snap.diff_ref }
  max_tokens: 48000
  on_overflow: fail
}
step evaluation = agent.run(
  agent: evaluator, context: eval_ctx,
  input: { commit_sha: snap.commit_sha, diff_digest: snap.diff_digest },
  timeout: 20m
)
step eval_gate = call rev.verify_autonomous_goal@1(
  evaluation: evaluation, commit_sha: snap.commit_sha, diff_digest: snap.diff_digest,
  checks_digest: checks.checks_digest, changed_paths: snap.changed_paths, rounds_used: 1,
  origin_evidence_digest: baseline.report_digest, tracking_ref: in.tracking_ref, timeout: 5m
)
require eval_gate.accepted else cancel("Independent evaluator rejected candidate: " + eval_gate.reason)

step approve_pr = decide(
  choice: ["open_autonomous_pr", "discard"]
  authorized_choices: ["open_autonomous_pr"]
  quorum: 1 of policy.maintainers
  exclude: [run.requested_by, run.started_by]
  expires: 24h
  payload_digest: snap.diff_digest
  bind: [in.repo, in.base_branch, worktree.base_sha, snap.commit_sha,
         snap.tree_ref, snap.diff_ref, snap.diff_digest, snap.changed_paths,
         eval_gate.evidence_digest, baseline.report_digest, eval_gate.pr_body, in.tracking_ref]
)
require approve_pr is "open_autonomous_pr" else cancel("Declined")
step opened = call git.open_autonomous_pr@1(
  repo: in.repo, base_branch: in.base_branch, base_sha: worktree.base_sha,
  head_sha: snap.commit_sha, tree_ref: snap.tree_ref, diff_ref: snap.diff_ref,
  diff_digest: snap.diff_digest, changed_paths: snap.changed_paths,
  evidence_digest: eval_gate.evidence_digest, origin_evidence_digest: baseline.report_digest,
  summary: eval_gate.pr_body, tracking_ref: in.tracking_ref,
  endorse_with: approve_pr, timeout: 30s, reconcile_timeout: 15s
)
```

### 4. Signed authority, exclusions, protected paths, and cross-run sponsor continuity

- **Exact package opt-in (no namespace wildcard fallback):** In both `crates/afl-ir/src/trust.rs:604-627` and `crates/afl-engine/src/approval/trust.rs:329-363`, admitting `@af/git@1.open_autonomous_pr@1` will require an **exact package entry** `[packages."@af/git@1"]` listing `"open_autonomous_pr"` in `allowed_ops` (`trust.rs:109`) and `"reconcilable_mutation"` in `allowed_effect_classes`, plus `"@af/git@1.open_autonomous_pr@1"` in `[workflows.<id>].allowed_ops` (`trust.rs:49`). A namespace wildcard `[packages."@af/*"]` alone cannot grant `open_autonomous_pr`.
- **Catalog exclusion capability enum:** Replace the internal `exclusion: bool` flag (`catalog.rs`, `steps.rs:553`) with an explicit catalog enum `ExclusionRequirement` (`None | IssueActors | PrContributors | RunPrincipals`) independent of mandatory endorsement (`requires_endorsement: bool`). `open_pr@1` uses `IssueActors`, `merge@1` uses `PrContributors`, and `open_autonomous_pr@1` uses `RunPrincipals` while reusing generic affine receipt consumption and exact JCS binding (`E0506`).
- **Operator exclusion semantics (`E0503`):** Because `crates/afl-ir/src/authority.rs:400-404` implicitly inserts `run.started_by` into the effective normalized exclusion set, `E0503` verifies that the effective normalized `decide.exclude` set contains both `run.started_by` and `run.requested_by` (`VerifiedOp`). Omitting `run.requested_by` fails `E0503`; excluding `run.requested_by` alone passes via implicit `run.started_by` inclusion (explicit listing of both is recommended in workflows).
- **Protected-group validation and `require` vs `all_of` semantics:** Protected-operation selection (`crates/afl-ir/src/trust.rs:372`) will include `"@af/git@1.open_autonomous_pr@1"` alongside `open_pr@1` and `merge@1`. Preserve baseline signed-trust validation (`crates/afl-ir/src/trust.rs:782-800`, `crates/afl-engine/src/approval/trust.rs:186-202`): whenever workflow `protected_paths` is non-empty, an explicit `WorkflowPolicy.protected_group` is mandatory (`"ci_owners"` applies strictly as the package-only fallback at `trust.rs:377` when workflow `protected_paths` is empty and a package contributes protected paths). Check cumulative workflow + package `protected_paths` with distinct-principal matching (incompatible with single-key `sole_operator` per `trust.rs:664-672`, protected-group rejection at `trust.rs:712-721`). Align `crates/afl-engine/src/approval/mod.rs:530-540` with `trust.rs:696-724` so compiler, simulator, and native sink accept the configured protected group via either `require_groups` (at least one distinct group member) or `all_of_groups` (preserving full-group unanimity per `approval/mod.rs:634-645`).
- **Autonomous sponsor membership, mandatory separation of duties, and cross-Pin key continuity:**
  - Compiled decisions reject `allow_self_approval = true` (`crates/afl-engine/src/reducer/effects.rs:86-96`); both autonomous opening and compiled downstream `git.merge@1` remain strictly under mandatory separation of duties, retaining authenticated publication account (`publisher_login`) exclusion and publisher-key independence.
  - **Explicit autonomous sponsor membership (closing `publication/report.rs:219-235,414-440`):** For `open_autonomous_pr@1`, define the durable autonomous `sponsors` set explicitly as the union of opening `run.requested_by`, opening `run.started_by`, and all verified opening decision signers (preserving existing issue-actor + opening-signer construction for `open_pr@1`). Define `sponsor_pubkeys` as the exact set of normalized Ed25519 verifying public keys (matching `crates/afl-engine/src/approval/trust.rs:301-307,472-491`) authenticating every principal in `sponsors` under the opening Pin's verified trust document. Detached report verification reconstructs both `sponsors` and `sponsor_pubkeys` from the authenticated opening `RunContext`, signed `approval`, and opening trust document.
  - **Downstream merge enforcement across trust documents (preflight quorum satisfiability + signer checks):** Downstream `git.merge@1` must:
    1. Verify root `TrustAnchor` continuity between the opening Pin's trust document and the merge Pin's trust document (failing closed on unresolved root mismatch);
    2. **Preflight effective exclusion expansion (before quorum checks, hooks, and pending-decision exposure per `approval/mod.rs:563-645,747-755,837-840` and `LANGUAGE-SPEC.md:283`):** Populate the merge decision's effective current-document exclusion set with every principal present in the merge trust document whose name belongs to `opening_sponsors` **OR whose normalized Ed25519 verifying key belongs to `opening_sponsor_pubkeys`**. Thus if merge trust `T3` removes `P` and reassigns `P`'s key `K` to `Q` and `Q` is the sole member of the merge quorum group, preflight satisfiability immediately rejects with `decide_unsatisfiable_escalated` without firing hooks or exposing an impossible pending decision;
    3. Retain direct historical sponsor verification against every presented merge signer's `(signer_name, normalized_signer_pubkey)` — rejecting with `Error::Excluded` whenever `signer_name ∈ opening_sponsors` **or** `normalized_signer_pubkey ∈ opening_sponsor_pubkeys` — while skipping current-directory lookup for historical names removed from `T3` so unrelated eligible maintainer `R` can merge rather than hitting `approval/mod.rs:578-582`'s unknown-principal error.

### 5. Versioned signed publication report (`afl/run-report@2`), unchanged dispatch wrapper, and normative `EffectKey` lookup

- **Publication Pin selection (`crates/af/src/lang/lifecycle.rs:591-612`):** Workflows containing `OPEN_AUTONOMOUS` (even with zero `OPEN` calls) will select the production publication Pin, storing its locator and independently verifiable publication IR expected by `lifecycle/publication.rs:348-352` and `publication/report.rs:151-168`.
- **Versioned report (`afl/run-report@2`, per ADR-0145):** Because `afl/run-report@1` requires positive `issue: i64` (`publication/report.rs:43-65,188,227-239,402-403`), version the signed report to `schema = "afl/run-report@2"` (`<!-- afl-run-report@2 ... -->`, failing closed on `@1` in the new release; `afl/signed-decision@3` and `afl/git-dispatch@1` wire shapes remain unchanged). Replace `issue: i64` with a closed tagged `origin` union plus `sponsor_pubkeys: BTreeSet<String>`:
  - `{"kind": "issue", "issue": <positive i64>}` for `open_pr@1` (preserving issue-derived title and body), or
  - `{"kind": "autonomous", "origin_evidence_digest": <Digest>, "origin_producer_op": <op_id>, "origin_frame": <FrameKey@1>, "origin_output_field": <field_name>, "origin_repo": <RepoSlug>, "tracking_ref": <null | Text>, "prior_pr_number": <null | positive i64>}` for `open_autonomous_pr@1`.
  - **Canonical title and body:** `origin_evidence_digest` uses lowercase `sha256:<64-hex>`. Canonical PR title is `"[AFL] " + tracking_ref` when `tracking_ref` is present, else `"[AFL] autonomous " + origin_evidence_digest[7..19]` (exact first 12 lowercase hex chars after `"sha256:"`). Canonical PR body is the exact deterministic template (where `<checks_map_digest>` is `sha256(canonical(gate.checks))`, matching `publication/mod.rs:143-149` and `report.checks_digest`, distinct from the individual check-receipt input argument at `reducer/review.rs:360-365,403-416`):
    ``"Autonomous change.\n\nOrigin: `<origin_evidence_digest>`\n\nProducer: `<origin_producer_op>` (`<origin_output_field>`)\n\n"`` + (if `tracking_ref`: ``"Tracking: `<tracking_ref>`\n\n"``) + (if `prior_pr_number`: ``"Prior PR: `#<prior_pr_number>`\n\n"``) + ``"Commit: `<commit_sha>`\n\nDiff: `<diff_digest>`\n\nChecks: `<checks_map_digest>`\n\nEvidence: `<evidence_digest>`\n"``.
  - Carries exact `consumer` reconstruction for `OPEN_AUTONOMOUS` and independent detached Ed25519 publisher signature verification.
- **Unchanged `afl/git-dispatch@1` wrapper and normative report-derived `EffectKey` lookup:** Keep the closed `afl/git-dispatch@1` checkpoint shape (`crates/afl-engine/src/publication/mod.rs:209-217,574-586,659-664,745-750`) unchanged per ADR-0145, carrying all autonomous origin, `sponsors`, and `sponsor_pubkeys` data exclusively inside its signed `afl/run-report@2` `body` field. Sponsor semantics are specified in `LANGUAGE-SPEC.md:297` (whose prose carries a stale `afl/store@20` label; the baseline on-disk Store is `afl/store@32` at `crates/afl-engine/src/storage/mod.rs:46`, advancing to `afl/store@33` for §1's durable phase/allowance ledger). Reuse the two-phase effect protocol:
  1. **Reserve (`EffectKey`):** Atomically reserve the effect, consume the signed approval, and persist the immutable `afl/git-dispatch@1` checkpoint (whose signed `body` embeds `afl/run-report@2`) under `EffectKey`.
  2. **Dispatch & reconcile:** Push the leased ref and create the PR. On lost response or crash, reconcile against the exact authenticated remote PR matching `repo`, leased branch, `head_sha`, `idempotency_key`, and signed `afl/run-report@2` marker; never resend an ambiguous mutation.
  3. **Settle:** Atomically commit unchanged `Receipt::Open { number }` on the effect record and derive `{ pr_url, pr_number }` from `(repo, number)`.
  4. **Normative downstream lookup (`git.fetch_pr@1`, following `publication/report.rs:280-325`):** For AFL-created PRs, derive the exact `EffectKey` from the PR's authenticated `afl/run-report@2` marker and verify exact agreement across remote subject, leased ref, publisher, body, settled `Receipt::Open { number }`, `idempotency_key`, and `afl/git-dispatch@1` checkpoint. Extract and reconstruct both `sponsors` and `sponsor_pubkeys` for downstream exclusion checks (`VerifiedOp`). Missing, ambiguous, corrupt, or unsettled linkage fails closed (`Error::UnsettledSponsorLinkage`).

### 6. Companion worktree operation (`@af/git@1.checkout_worktree@2`)

- Keep `@af/git@1.checkout_worktree@1` unchanged for issue-bound workflows.
- Add `@af/git@1.checkout_worktree@2(repo: @af/git@1.RepoSlug, branch: @af/git@1.Branch)` returning the same worktree record without requiring `issue_number` or a business `worktree_key`. Derive worktree allocation identity deterministically from `(run_id, frame_key)` so concurrent or repeated autonomous runs sharing an anomaly fingerprint never collide, preserving cleanup via `git.release_worktree@1`.

## Examples and conformance

Conformance is verified across **three independently evidenced layers**:

### Layer 1 — Compiler and signed admission (`af lang check|validate|pin --policy ... --trust ... --env ... --json`)

| Fixture | Required observation & first agent repair |
| --- | --- |
| Complete positive root workflow above (`bench.run_suite@1` under `[packages."@af/bench@1"]` with `allowed_attestations = ["observation"]`, independent agent reviews + evaluation, `verify_autonomous_goal@1`, `open_autonomous_pr@1`, `release_worktree@1`) with exact `[packages."@af/git@1"]` (`allowed_ops = ["checkout_worktree", "apply_patch", "seal_snapshot", "release_worktree", "open_autonomous_pr"]`, `allowed_effect_classes = ["read_only", "cas_mutation", "reconcilable_mutation"]`) and workflow `allowed_ops` | `check`, `validate`, and `pin --env` succeed despite lowered call-site continuation `pc_trust` (`Untrusted` in this fixture, and at most `TaskOutput` after mandatory agent execution). |
| Wildcard-only `[packages."@af/*"]` listing `open_autonomous_pr`, exact entry omitting `open_autonomous_pr`, or exact entry omitting `"reconcilable_mutation"` | Admission refuses (**0 PRs opened**). |
| Agent-produced (`TaskOutput`) `origin_evidence_digest`, `worktree.empty_diff_digest` as `origin_evidence_digest`, untrusted branch switching between two verified observations A and B, or repo A's `run_suite@1` digest used to publish against repo B | Refused with `E0401` / `Error::Trust`. |
| `decide.exclude` omits `run.requested_by` vs excludes only `run.requested_by` | Omitting `run.requested_by` fails `E0503`; excluding `run.requested_by` alone passes via implicit `run.started_by` inclusion (`authority.rs:400-404`). |
| Static literal `prior_pr_number: 0` or multiline `tracking_ref`, or omitting a supplied optional arg from `decide.bind` | Invalid literal fails validation; missing bind fails `E0506`. |
| Non-empty workflow `protected_paths` omitting `protected_group` (fails trust validation); explicit `protected_group = "release_owners"` with `require_groups` (1 distinct maintainer + 1 distinct release owner passes; single overlapping principal or `sole_operator` fails) vs `all_of_groups` (2-member `release_owners` requires both members plus distinct maintainer) | Matches `trust.rs:664-672,696-724,782-800` and `approval/mod.rs:530-540,634-645`. |
| Decision with `10s` publication timeout + `1s` reconcile timeout and `15s` rejection branch under `20s` active wall limit (`< 25s`), or missing finite timeout | Fails `E0701` (preparation charged before branching) or `E0702` (missing timeout). |

### Layer 2 — Strict simulation (`af lang test <suite.afl.sim.json> --trust ... --faults --seed <S>..<S> --json`)

| Fixture | Required observation |
| --- | --- |
| Autonomous remediation strict simulation with signed trust and triggering fault-injection seed range `--faults --seed <S>..<S>` (`crates/af/src/lang/simulation.rs:29-47`, `afl-sim/src/engine/connector.rs:64-73,160-161,349-361`) | Returns typed `{ pr_url, pr_number }`, verifies cumulative-diff proofs, exercises injected completion loss and observable reconciliation with zero duplicate PR creation, and records excluded merge signers in `audited_dropped_signers`. |
| Existing `af-dev-issue.afl` and `af-dev-issue.afl.sim.json` (`git.open_pr@1`) | Source semantics and strict mock shapes unchanged; all existing `E0503` and strict-simulation tests pass under refreshed release locks. |

### Layer 3 — Native publication, Store recovery, and cross-run sponsor enforcement (`af lang start|resume` + Store crash tests)

| Fixture | Required observation |
| --- | --- |
| Autonomous-only root workflow (zero `open_pr@1` calls) pinned with `af lang pin --env` and reopened for native publication | Selects production publication Pin (`lifecycle.rs:591-612`), persists `EffectKey` reservation + unchanged `afl/git-dispatch@1` wrapper + `afl/publication-gate@2` + `afl/run-report@2` (including `sponsors` = requester ∪ starter ∪ signers and normalized `sponsor_pubkeys`), settles unchanged `Receipt::Open { number }`, derives `{ pr_url, pr_number }`, and passes detached Ed25519 verification. Superseded `afl/run-report@1`, `afl/publication-gate@1`, and `afl/store@32` fail closed per ADR-0145. |
| Verification accepted on observation A / tracking X, publication attempts observation B / tracking Y (or post-approval addition/removal/mutation of `tracking_ref` / `prior_pr_number`, dynamic `prior_pr_number <= 0`, missing/duplicate `verify_autonomous_goal@1` frame, or ambiguous same-digest producer frames) | Fails closed (`Error::Binding` / `Error::AmbiguousOriginEvidence` / `Error::Invalid`, **0 mutations**). |
| Crash-safe Gate 6 recovery boundaries: (a) crash during `Preparing` after 9 s before `prepared_decision_ref` commits; (b) crash between decision-hook preflight and final decision wait; (c) crash during post-approval `Dispatching` preflight (reconstruction/signing) before `EffectKey` reservation — tested both with (c1) provably positive remaining allowance in a fresh process and (c2) exhausted/unbounded remaining allowance; (d) crash after `EffectKey` reservation / remote PR creation before response receipt; (e) crash during `Reconciling` after 900 ms of a 1 s reconciliation allowance | (a) Conservatively charges/exhausts remaining prep allowance without unbounded repeat (**0 sends**); (b) single persisted `prepared_decision_ref` prevents double preparation; (c1) fresh-process recovery loads persisted `signed_approval_ref` without resubmission, revalidates authority/expiry/binding under the reduced deadline, and completes atomic reservation + dispatch; (c2) fails closed with **0 sends**; (d) reconciles via `afl/run-report@2` marker and settles `Receipt::Open { number }` (**0 duplicate PRs**); (e) enforces cumulative `remaining_reconcile_ms` or exhausts and fails closed with reservation preserved (**0 duplicate sends**). |
| Unsettled opening effect when downstream review runs | Normative `afl/run-report@2`-derived `EffectKey` lookup fails closed (`Error::UnsettledSponsorLinkage`). |
| Opening run has requester A, starter B, and opening approver P (`P -> K` in T1); downstream native `git.merge@1` tests: (a) merge trust T2 retains `P -> K2`, assigns `K` to `Q`, and includes eligible maintainer `R`; (b) merge trust T3 removes `P` completely, assigns `K` to `Q`, and includes eligible maintainer `R`; (c) merge trust T3 with `Q` as the **sole** member of the merge quorum group (no `R`); (d) A or B attempts to approve merge in a separate run; (e) compiled `allow_self_approval = true` | In (a), (b), and (d), quorum stays satisfiable via `R` (`reducer/effects.rs:152-159`), so signature verification rejects P, Q (key K match in both T2 and T3), A, and B with native `Error::Excluded` (`approval/mod.rs:463-468`, **0 merges**) while R remains eligible; in (c), preflight key-exclusion expansion immediately fails with `decide_unsatisfiable_escalated` (zero hooks fired, **0 merges**); in (e), compiled `allow_self_approval = true` fails per `reducer/effects.rs:86-96`. |

## Compatibility and delivery

- **Baseline & versioning (ADR-0145):** Preserves `@af/git@1.open_pr@1`, `@af/git@1.checkout_worktree@1`, `@af/review@1.verify_goal@1`, `afl-trust/1`, `afl/policy@9`, `afl/signed-decision@3`, `afl/git-dispatch@1`, and `Receipt::Open { number }` wire shapes, as well as existing issue-workflow source semantics and strict `open_pr@1` mocks. Adding catalog operations changes bundled closure digests (`crates/afl-ir/src/package.rs:364-368,442-455`), so workflows upgrading to the new release generate fresh locks and Pins while historical Pins continue executing on their original pinned release. Persisted signed reports bump to `afl/run-report@2`, gate evidence bumps to `afl/publication-gate@2`, and Store bumps to `afl/store@33` (for the durable publication phase and active/reconciliation allowance ledger), failing closed on superseded `@1` / `@32` shapes and updating all writers, readers, schemas, and parity fixtures together.
- **Affected surfaces:** `crates/afl-ir` (`catalog.rs`, `steps.rs`, `authority.rs`, `trust.rs`, `control.rs`), `crates/afl-engine` (`approval/mod.rs`, `approval/trust.rs`, `reducer/decision.rs`, `reducer/review.rs`, `reducer/effects.rs`, `publication/mod.rs`, `publication/report.rs`, `publication/github.rs`, `storage/`), `crates/af/src/lang` (`lifecycle.rs`, `lifecycle/publication.rs`, `run_report.rs`), `crates/afl-sim`, `LANGUAGE-SPEC.md` (§3.1, §4.2, §5.1, §7.3), and `afl/help@1`.
- **Parent/child Guardian dependency:** Root-workflow execution is self-contained under this proposal. Running autonomous remediation inside a `spawn_subrun@1` child and returning `pr_number` to a parent monitor additionally depends on future support for child publication authority (`publication/mod.rs:496,641`), authenticated observation transfer across subruns, and typed child-result retrieval (`steps.rs:1058-1085`).
- **Availability criteria:** Record availability separately for (1) Layer 1/2 (`afl-ir` + strict `afl-sim` with `--faults`) and (2) Layer 3 (native root-workflow GitHub publication, autonomous-only publication Pin, crash-safe Store budget/reconciliation recovery, and cross-run name + key `Error::Excluded` enforcement) once all three layers pass.

## Alternatives, objections and open decisions

- **Always open a GitHub issue first, then call `gh.fetch_issue@2` -> `git.open_pr@1`:** Works as an external host workaround on `v0.16.0`, but inside a native workflow creates noisy issues before adversarial challenge or adds a second remote mutation whose `author` is only the workflow's service account (`run.started_by`).
- **Mode-bearing `open_pr@2` vs distinct `open_autonomous_pr@1`:** A distinct `open_autonomous_pr@1` uses existing signed `allowed_ops` (with exact `[packages."@af/git@1"]` matching) as a clean capability gate without versioning `afl-trust/1`.
- **Strongest objection — telemetry poisoning weakening `E0503` separation of duties:** Could poisoned telemetry trigger an autonomous PR with weaker review rigor? Mitigation: `origin_evidence_digest` requires verified origin-producer creation under `VerifiedOp` control, unswitched data flow, repository-scoped lineage, and exact equality across `afl/publication-gate@2` and `afl/run-report@2`; mandatory agent reviews and evaluation run before `verify_autonomous_goal@1`; human-signed `decide` with exact JCS diff + optional-arg binding remains mandatory; configured `protected_group` enforces distinct principals (and unanimity under `all_of_groups`); and two-phase sponsor linkage enforces both principal-name and normalized Ed25519 key `Error::Excluded` at merge time with no self-approval shortcut.
- **Open decision (Future delta and `@ext/*` origin producers):** Once `AFLIP-2026-12-16-ext-manifest-catalog-and-open-policy` lands signed `@ext/*` observation contracts, confirm the admission contract for admitting read-only external telemetry observers and benchmark delta evaluations (`@af/bench@1.evaluate_delta@1`) alongside `@af/bench@1.run_suite@1.report_digest`.
