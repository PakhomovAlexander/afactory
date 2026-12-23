# AFLIP-2026-12-23-explicit-filesystem-dataflow — Explicit filesystem and Git repository dataflow in AFL

Kind: language
Requires: none
Supersedes: none

## Problem

On `af 0.16.0-rc.10` (`0ef157660`), `afl 1` has no first-class way to give a `read_only: true` agent live, isolated access to a pinned Git repository or directory tree inside workflow data flow.

During the 2026-12-23 `ci_implementation_plan.afl` incident (`ci-impl-plan-afl/INCIDENT-POSTMORTEM-AFL-CODE-DATAFLOW.md`, Neon `agy-cli` planner + Astra `codex-cli` evaluator on `task-604`), attempting to work around this gap with an out-of-band `readonly_workspace` path in `/etc/af/host-admission.toml` caused three cascading failures and burned `1,015,137` tokens with `0/3` evaluator verifications:

1. **Invisible authority & broken provenance:** `ci_implementation_plan.afl` declared no repository input and no code mount; codebase access existed only in host-admission config and prompt prose. Neither `af lang check`, `af lang pin`, `runs.sqlite`, nor `afl-sim` could prove *which* repository or commit Neon drafted against or whether Astra inspected the exact same snapshot.
2. **Existing `tree_ref` mounts do not materialize trees:** `@af/git@1.checkout_worktree@1` and `seal_snapshot@1` already produce immutable `OverlayTree` snapshots (`application/vnd.afl.local-tree+json`), and `af-dev-issue.afl` mounts `candidate_tree: dev_loop.best_tree_ref` in `context.mounts`. However, `crates/af/src/lang/lifecycle/provider/context.rs` injects the raw JSON descriptor bytes as inline prompt text instead of providing an isolated browsable tree.
3. **Ambient workspace & vendor-CLI drift:** Even adding a boolean/enum like `workspace_access: readonly` on `agent` without a typed filesystem value leaves *which* repository and *which* commit hidden in environment/CLI flags (`--workspace`, `readonly_workspace`, or `std::env::current_dir()` fallback in `readonly_connectors.rs`). Meanwhile, `antigravity.rs` carried 9 stale grant rules silently ignored by `agy`, `codex_subscription.rs` kept `features.code_mode=false` and `features.code_mode_host=false`, `/usr/local/bin/codex-code-mode-host` was missing on `task-604`, and `af lang start` collapsed tool rejections into opaque `InvalidResult`.

Author expectation: code and directory access must be **explicitly specified in `.afl` via typed data flow** — never hidden in `afl.env.toml`, `/etc/af/host-admission.toml`, or ambient `cwd` — while presenting a **native, isolated filesystem and real sanitized Git repository** to the agent (no custom MCP code-reading tools that confuse weaker agents expecting standard `read_file`, `ls`, `rg`, `find`, `git log`, `git diff`, `git grep`).

## Proposed behavior

**Normative rule:** An AFL agent receives filesystem or Git repository access **if and only if** the workflow explicitly passes typed filesystem-mountable values into `context.filesystem` and the agent explicitly declares a matching `filesystem_access` capability. Environment and host-admission files may map a repository slug to a host mirror for capture operations, but must **never** implicitly grant an agent access to an ambient directory.

### 1. Typed filesystem & repository values (Layer 1 & Layer 2)

- **`@af/git@1.RepoTree`** (Layer 2 domain type refining `ArtifactRef` for media type `application/vnd.afl.local-tree+json`): immutable, content-addressed Git repository snapshot pinning `{ base_tree_ref (pack sha256), base_sha, commit_sha, git_tree_sha, diff_ref, changed_paths, history_mode }`. Compatible with `tree_ref` emitted by `git.checkout_worktree@1`, `git.seal_snapshot@1`, and `bench.run_suite@1`, and bindable in `decide.bind`, `Pin`, and `afl-sim`.
- **`@af/git@1.snapshot_repo@1`** (attested `observation` op, cleanup-free):
  - Inputs: `repo: git.RepoSlug` (must be `VerifiedOp` or `within policy.allowed_repos`), plus exactly one of `branch: git.Branch` or `commit_sha: git.Sha`, and optional `history: Text` (`"none"` | `"shallow:N"` with `1 <= N <= 1024` | `"full"`, default `"shallow:64"`, bounded by `MAX_PACK`).
  - Outputs (`VerifiedOp` when observation-attested): `{ tree_ref: git.RepoTree, commit_sha: git.Sha, git_tree_sha: git.Sha }`.
  - Unlike `checkout_worktree@1`, requires no `issue_number` and no `cleanup { git.release_worktree@1 }`.
- **`@std/fs@1.DirRef`** (Layer 1 domain type refining `ArtifactRef` for media type `application/vnd.afl.fs-dir+json`): immutable, content-addressed non-Git directory snapshot.
- **Direct workflow inputs:** Workflows may declare `inputs { codebase: git.RepoTree }` or `inputs { docs: fs.DirRef }` (for `spawn_subrun` or pre-staged content-addressed runs) alongside the `repo + branch -> git.snapshot_repo@1` path.
- **Existing `ArtifactRef`:** Any content-addressed file artifact is mountable as a read-only regular file inside `context.filesystem.entries`.

### 2. Explicit `context.filesystem` and `agent.filesystem_access` (Layer 0)

Zero new hard keywords and zero new Layer-0 IR opcodes:

- Add contextual key `filesystem` on `context` (lowered into an optional `filesystem` field on the existing `context` IR opcode):
  ```afl
  context plan_ctx {
    include: [in.planning_brief]
    filesystem: {
      cwd: "repo"
      entries: {
        "repo": { source: codebase.tree_ref, access: read_only }
        "docs/ci_research_report.md": { source: in.research_report_ref, access: read_only }
      }
    }
    max_tokens: 48000
    on_overflow: truncate_tail
  }
  ```
  Each entry accepts `{ source: <Expr>, access: read_only | read_write, paths?: List<Text> }`. Multiple named trees (e.g., `"base"` and `"candidate"`) may be mounted simultaneously.
- Add `filesystem_access: none | read_only | read_write` (default `none`) on `agent` and `agent template` (replacing any ambient `workspace_access` property). Lowered onto the existing `@std/agent@1.run@1` `call` IR opcode.

### 3. Static verifier rules (`crates/afl-ir`)

1. **Mountable types (`E0201`):** Every `context.filesystem.entries.<path>.source` must typecheck as `@af/git@1.RepoTree`, `@std/fs@1.DirRef`, or `ArtifactRef`. Plain `Text`, `Int`, or authority handles (`DecisionReceipt`, `Grant`, `EntryHandle`) are rejected.
2. **Literal relative POSIX path hygiene (`E0201`):** Every entry key and `cwd` must be a compile-time string literal relative POSIX path with no leading `/`, no trailing `/`, no `.` or `..` segments, no NUL/control characters, and no overlapping/nested mount prefixes (`"repo"` and `"repo/sub"` are mutually exclusive). `cwd`, if specified, must equal or lie within a mounted directory entry (`git.RepoTree` or `fs.DirRef`).
3. **Bidirectional agent/context contract (`E0407`):**
   - Invoking `agent.run` with a `context` carrying `filesystem` on an agent whose `filesystem_access` is `none` (or omitted) fails with `E0407`.
   - Invoking `agent.run` on an agent with `filesystem_access != none` using a `context` without `filesystem` fails with `E0407`.
4. **Access-mode soundness (`E0201`):** `read_only: true` or `filesystem_access: read_only` conflicts with any entry declaring `access: read_write`. (Phase 1 delivers `read_only` runtime execution; `read_write` materialization/diff-capture is statically checked and gated behind a follow-up availability entry unless implemented.)
5. **Trust & provenance (`E0401`):** `context.trust` meets `Trust(entry.source)` for every mounted entry. An agent inspecting an unendorsed `TaskOutput` candidate tree cannot produce `VerifiedOp` output. `EffectRequest` for `agent.run` commits to the resolved `filesystem` map (`mount_path -> { artifact_ref, commit_sha?, git_tree_sha?, access, paths? }`) and `cwd`.

### 4. Native, isolated ephemeral materialization & provider contract (Zero MCP)

- **Zero ambient host paths:** Remove `readonly_workspace` from provider configs and host-admission, and remove the `std::env::current_dir()` fallback from `readonly_connectors.rs`. `[local_repositories."owner/repo"]` in `/etc/af/host-admission.toml` is used strictly by `LocalGit` capture ops (`snapshot_repo@1`, `checkout_worktree@1`).
- **Per-attempt ephemeral materialization (`Overlay` + `LocalGit`):**
  - Materialize `<run_state>/fs/<attempt_id>/` strictly from the resolved `context.filesystem.entries` and destroy/unmount it upon attempt exit.
  - For `git.RepoTree`: unpack the verified run-owned Git pack, assert `git_tree_sha` equals `tree_ref`, check out tracked files (rejecting symlinks whose resolved target escapes the mount root and honoring `paths` if set), delete all `.git/hooks/*`, write a sanitized `.git/config` (`core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.pager=cat`, zero remotes/URLs/credentials), so `git status`, `git log`, `git diff`, `git show`, and `git grep` work natively and safely.
  - Enforce read-only confinement at the OS layer (`0555`/`0444` non-writable trees + Linux read-only bind mount `MS_BIND | MS_RDONLY | MS_NOSUID | MS_NODEV` where available, macOS `sandbox-exec` write-deny, Windows `AppContainer` read-only ACLs) while providing a separate private writable `$TMPDIR` inside the attempt scratch directory.
- **Auto-generated truthful workspace header:** When `context.filesystem` is present, AFL prepends a deterministic `[AF WORKSPACE]` manifest naming `cwd`, every mounted path, its resolved `commit_sha`/`media_type`, and `read_only` mode so even weak agents immediately understand their native workspace without hand-maintained prose.
- **Native CLI adapter wiring & preflight:**
  - When `context.filesystem` is absent: keep strict zero-tool mode (`agy` denies all tools; `codex` sets `features.shell_tool=false`, `features.code_mode=false`, `features.code_mode_host=false`).
  - When `context.filesystem` is present (`read_only`):
    - `antigravity.rs` (`agy-cli`): set `current_dir` to `<attempt_root>/<cwd>`; `--sandbox --settings` allows `["read_file(*)", "command(*)"]` and denies `["write_file(*)", "mcp(*)", "read_url(*)", "execute_url(*)"]` (removing all 9 obsolete `list_dir(*)`/`grep_search(*)` rules); `Transcript::parse` permits `read_file`, `run_command`, `finish` and rejects mutating/network/MCP/subagent tools with `E_DISALLOWED_TOOL`.
    - `codex_subscription.rs` (`codex-cli`): set `current_dir` to `<attempt_root>/<cwd>`; keep `--sandbox read-only --skip-git-repo-check`, `web_search="disabled"`, `mcp_servers={}`, `features.multi_agent=false`, and enable `features.shell_tool=true`, `features.code_mode=true`, `features.code_mode_host=true`. `Transcript::parse` permits read-only inspection items and rejects `file_change`, `patch`, `mcp_tool_call`, `web_search` with `E_DISALLOWED_TOOL`.
    - Pure-API providers without native filesystem execution declare `supports_filesystem = false` and fail at `af lang pin` with `E_PROVIDER_CAPABILITY_MISSING`.
  - **Preflight & enrollment checks (zero tokens spent on broken hosts):**
    - `codex_subscription::Configuration::verify_installation()` checks that sibling `<codex_dir>/codex-code-mode-host` exists, is canonical, executable, and host-controlled whenever `filesystem_access: read_only` is admitted (`E_HELPER_BINARY_MISSING` if absent).
    - Enrollment smoke probe verifies `agy` emits zero `ignoring invalid deny entry` warnings and both `agy` and `codex` succeed on a 1-file ephemeral read-only Git repo.
  - **Structured diagnostics:** Persist and surface `E_DISALLOWED_TOOL`, `E_CLI_PERMISSION_DENIED`, `E_HELPER_BINARY_MISSING`, `E_PROVIDER_CAPABILITY_MISSING`, `E_FILESYSTEM_MOUNT_ERROR`, `E_SCHEMA_MISMATCH`, and `E_TOKEN_CEILING_EXCEEDED` in `runs.sqlite` (`operation_attempts`) and `af lang status --json` / `start --json`.

### 5. Before and after (`ci_implementation_plan.afl`)

Before (`af 0.16.0-rc.10`, broken): code access was absent from `.afl`, smuggled in `/etc/af/host-admission.toml` as `readonly_workspace`, and failed on Astra with `"code-mode host is disabled"`.

After (proposed):
```afl
afl 1
import "@af/git@1" as git

workflow ci_implementation_plan {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    branch: git.Branch = "main"
    research_report_ref: ArtifactRef
    planning_brief: Text
  }
  limits { max_wall: 60m, max_active_wall: 50m, max_cost_usd: 1 }

  step codebase = call git.snapshot_repo@1(
    repo: in.repo
    branch: in.branch
    history: "shallow:64"
    timeout: 2m
  )

  agent neon_planner {
    provider: env.agy_neon
    timeout: 8m
    read_only: true
    filesystem_access: read_only
    result_schema: "@std/agent@1/ReviewReport"
  }

  agent astra_evaluator {
    provider: env.codex_astra
    timeout: 8m
    read_only: true
    filesystem_access: read_only
    result_schema: "@std/agent@1/EvalVerdict"
  }

  context plan_ctx {
    include: [in.planning_brief]
    filesystem: {
      cwd: "repo"
      entries: {
        "repo": { source: codebase.tree_ref, access: read_only }
        "docs/ci_research_report.md": { source: in.research_report_ref, access: read_only }
      }
    }
    max_tokens: 48000
    on_overflow: truncate_tail
  }

  step draft = agent.run(agent: neon_planner, context: plan_ctx)
  step verdict = agent.run(agent: astra_evaluator, context: plan_ctx, input: { plan: draft })

  outputs {
    commit_sha: codebase.commit_sha
    accepted: verdict.accepted
  }
}
```

## Examples and conformance

| Case | Expected result |
| --- | --- |
| Valid `snapshot_repo@1` + `context.filesystem` + `filesystem_access: read_only` checked, compiled, and simulated with `expect_filesystem` | `af lang check` exits `0`; IR `context` opcode binds `filesystem.entries.repo.source` to `codebase.tree_ref`; `afl-sim` asserts both agents receive identical `tree_ref` digest. |
| Agent omits `filesystem_access` (or sets `none`) while `agent.run` passes a `context` with `filesystem` | `af lang check` exits `1` with `E0407` pointing to `agent.run` and suggesting setting `filesystem_access: read_only` on the agent or removing `context.filesystem`. |
| Agent sets `filesystem_access: read_only` while `context` has no `filesystem` | `af lang check` exits `1` with `E0407` (no silent fallback to empty scratch or ambient `cwd`). |
| `context.filesystem.entries` mounts `Text`, `DecisionReceipt`, `../escape`, or overlapping `repo` + `repo/sub` | `af lang check` exits `1` with `E0201`. |
| Unendorsed `TaskOutput` `snap.tree_ref` mounted into a `read_only` reviewer | Reviewer output trust is bounded by `TaskOutput` (cannot feed a `VerifiedOp`-only sink without `decide`, `E0401`). |
| Materialized `git.RepoTree` contains symlink escaping mount root or a `.git/hooks/pre-commit` script | Materializer rejects symlink escape with `E_FILESYSTEM_MOUNT_ERROR` and strips all hooks + remotes in `.git/config`. |
| Agent attempts to write/delete a file inside mounted `read_only` `repo/` via `run_command` / `shell` | OS returns `EROFS`/`EACCES`; mounted tree digest is unchanged; mutating tool calls fail with `E_DISALLOWED_TOOL`. |
| `codex-subscription` host missing `/usr/local/bin/codex-code-mode-host` attempts admission for `filesystem_access: read_only` | Preflight fails closed with `E_HELPER_BINARY_MISSING` before dispatching any turn (`0` tokens spent). |
| Live Neon (`agy-cli`) + Astra (`codex-cli`) execution of `ci_implementation_plan.afl` on Linux worker with zero `readonly_workspace` in host-admission | Both agents natively inspect the exact same materialized `codebase.tree_ref` (`git log`, `rg`, `read_file`), zero `ignoring invalid deny entry` warnings, zero `"code-mode host is disabled"` errors, and `runs.sqlite` records exact `commit_sha` + `git_tree_sha`. |

## Compatibility and delivery

- **Language header:** remains `afl 1`. Existing workflows without `context.filesystem` retain identical zero-tool semantics, source digests, and IR digests.
- **Persisted shapes & ADR-0145:** Existing captured `Pin`s and historical SQLite Stores (`afl/store@20`) remain untouched and readable. Any newly persisted IR or checkpoint shape change (e.g., `context.filesystem` / `EffectRequest` filesystem binding) must follow ADR-0145 (either strictly backwards-compatible absent-when-unused representation verified against existing fixtures or an explicit schema version bump — to be confirmed during formal design review).
- **Affected surfaces:** `docs/design/afl-v1/LANGUAGE-SPEC.md` (§2.2, §3.1, §4.1, §5.2, §7.4, Appendix A), `docs/aflip/`, `crates/afl-lang`, `crates/afl-ir`, `crates/afl-sim`, `crates/af-connector`, `crates/af` (`local_git.rs`, `provider/antigravity.rs`, `provider/codex_subscription.rs`, `provider/context.rs`, `readonly_connectors.rs`), and scenario workflows (`ci_implementation_plan.afl`, `af-dev-issue.afl`, `readonly-codebase-plan.afl`).
- **Delivery order:** Phase 0 formal AFLIP design review (`Terra` + `Kimi` challenges + `Astra` evaluation) -> Phase 1 language/IR/`afl-sim` -> Phase 2 `Overlay`/`LocalGit` ephemeral materialization -> Phase 3 provider adapters & preflight -> Phase 4 workflow migration & live Linux verification (security-sensitive host/trust changes and final merge into `main` gated on explicit owner approval).

## Alternatives, objections and open decisions

1. **Ambient `readonly_workspace` in host-admission / bare `workspace_access: readonly` on `agent`:** Rejected. Hides repository identity, commit SHA, and multi-tree equality outside `.afl`, breaking static provenance, `Pin` reproducibility, and `afl-sim` verification.
2. **Host-mediated MCP read-only code tools (`af_list_tree`, `af_read_file`, `af_search`) instead of a native filesystem:** Rejected per owner architectural direction. Forces coding agents off their native training distribution; weaker agents instinctively invoke `git` / `ls` / `rg`, receive errors or empty results, and stall. Native ephemeral read-only materialization with a real sanitized `.git` directory delivers both strong OS isolation and frictionless native tooling.
3. **Strongest objection — materialization overhead & large repos:** Unpacking a `MAX_PACK` (64 MiB) Git snapshot per attempt adds disk I/O and wall latency compared to reusing a persistent host checkout. Mitigation: content-addressed read-only tree cache keyed by `(run_id, git_tree_sha, history_mode, paths_digest)` within the run's private read-only staging area (verified immutable before each bind/mount), or shallow history (`history: "shallow:64"` default, `"none"` when commit history isn't needed). Design review should verify whether a per-run immutable materialized cache keyed by `git_tree_sha` preserves isolation without weakening attempt boundaries.
4. **Open question for design review (ADR-0145 & schema versioning):** Confirm whether adding optional `filesystem` fields to the `context` opcode and `filesystem_access` to `@std/agent@1.run@1` requires bumping `afl/ir@4` -> `afl/ir@5` and `afl/sim-suite@1` -> `afl/sim-suite@2` (or keeping additive optional fields under ADR-0145) before Phase 1 coding starts.
5. **Open question for design review (`read_write` scope):** Confirm that Phase 1 statically accepts `filesystem_access: read_write` only behind an explicit deferral diagnostic (`E0901`) until copy-on-write diff-sealing is designed, preventing half-implemented writable mounts.
