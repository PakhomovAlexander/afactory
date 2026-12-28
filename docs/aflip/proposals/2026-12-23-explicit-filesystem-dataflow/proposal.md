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

Author expectation: code and directory access must be **explicitly specified in `.afl` via typed data flow** — never hidden in `afl.env.toml`, `/etc/af/host-admission.toml`, or ambient `cwd` — while presenting a **native, isolated, kernel-confined filesystem and real sanitized Git repository** to the agent (no custom MCP code-reading tools that confuse weaker agents expecting standard `read_file`, `ls`, `rg`, `find`, `git log`, `git diff`, `git grep`).

## Proposed behavior

**Normative rule:** An AFL agent receives filesystem or Git repository access **if and only if** the workflow explicitly passes typed filesystem-mountable values into `context.filesystem` and the agent explicitly declares a matching `filesystem_access` capability. Environment and host-admission files may map a repository slug to a host mirror strictly for capture operations (`snapshot_repo@1`, `checkout_worktree@1`), and must **never** implicitly grant an agent access to an ambient directory.

### 1. Typed filesystem & repository values (Layer 1 & Layer 2)

- **`@af/git@1.RepoTree`** (Layer 2 domain type refining `ArtifactRef` for media type `application/vnd.afl.local-tree+json`, persisted descriptor schema **`afl/repo-tree@2`**): immutable, content-addressed Git repository snapshot descriptor whose canonical JSON payload commits to `{ schema: "afl/repo-tree@2", repo, base_sha, commit_sha, git_tree_sha, pack_sha256, diff_ref?, changed_paths, history_mode }`.
  - **ADR-0145 Clause 2 descriptor versioning:** Legacy, missing, or unknown descriptor schema versions are rejected fail-closed (`E_FILESYSTEM_MOUNT_ERROR`); retaining the media type and producer operation versions does not version the payload. All producers, consumers, Store validation, JSON Schema, and parity fixtures update together to `afl/repo-tree@2`.
  - **Disjoint media-type dispatch & type preservation:** `application/vnd.afl.local-tree+json` (`@af/git@1.RepoTree`) and `application/vnd.afl.fs-dir+json` (`@std/fs@1.DirRef`, schema `afl/fs-dir@1`) are disjoint from generic file `ArtifactRef` mounts. A generic `ArtifactRef` entry carrying a structured tree/dir media type is rejected at runtime validation (`E_FILESYSTEM_MOUNT_ERROR`), preventing unvalidated descriptor bypass; structured types must be preserved or recovered via authenticated descriptor typing rather than widened to generic `ArtifactRef`.
  - **Producer upgrade & compatibility:** Existing `tree_ref` producers (`git.checkout_worktree@1`, `git.seal_snapshot@1`, `bench.run_suite@1`) are upgraded in the same release to emit and validate `afl/repo-tree@2` descriptors before claiming `RepoTree` compatibility.
  - **History enforcement & integrity verification on materialization:**
    - `history: "none"` includes only the selected commit and its tree with ancestry traversal stopped; `"shallow:N"` (`1 <= N <= 1024`) includes at most `N` commit generations including `HEAD` across all parents with trusted shallow boundaries; `"full"` includes complete reachable ancestry. The runtime verifies the exact permitted object closure and rejects extra, malformed, or missing objects; any auxiliary objects needed for `diff_ref` verification remain outside the exposed repository unless independently permitted.
    - Before mounting any `RepoTree`, the runtime verifies (a) descriptor schema is `afl/repo-tree@2` and artifact digest matches `tree_ref`, (b) referenced pack blob matches `pack_sha256`, (c) `commit_sha` resolves in the unpacked repository to the exact declared `git_tree_sha` (never comparing `git_tree_sha` to `tree_ref`), and (d) when `diff_ref` is present, `base_sha` is the pre-diff commit, `diff_ref` digest matches, applies cleanly onto `base_sha`, and produces the declared `git_tree_sha` and `changed_paths`.
- **`@af/git@1.snapshot_repo@1`** (attested `observation` op, cleanup-free):
  - Inputs: `repo: git.RepoSlug` (must be `VerifiedOp` or `within policy.allowed_repos`), plus exactly one of `branch: git.Branch` or `commit_sha: git.Sha`, and optional `history: Text` (`"none"` | `"shallow:N"` with `1 <= N <= 1024` | `"full"`, default `"shallow:64"`, bounded by `MAX_PACK`). Invalid `history` syntax/bounds fail static or input validation (`E0201` for literal, `E_INVALID_INPUT` at runtime); packs exceeding `MAX_PACK` fail closed with `E_PACK_LIMIT_EXCEEDED`.
  - **Single-capture immutability & replay:** `branch` is resolved once at capture time against the host-admitted `[local_repositories."owner/repo"]` mirror into immutable attested `{ tree_ref: git.RepoTree, commit_sha: git.Sha, git_tree_sha: git.Sha }` (`VerifiedOp` when observation-attested). Replay and resumed runs materialize strictly from the verified captured artifact in the run store and fail closed (`E_FILESYSTEM_MOUNT_ERROR`) if captured content is missing or corrupted — never re-reading the live host mirror.
  - Unlike `checkout_worktree@1`, requires no `issue_number` and no `cleanup { git.release_worktree@1 }`.
- **`@std/fs@1.DirRef`** (Layer 1 domain type refining `ArtifactRef` for media type `application/vnd.afl.fs-dir+json`, persisted descriptor schema **`afl/fs-dir@1`**): immutable, content-addressed non-Git directory snapshot descriptor whose canonical JSON payload commits to `{ schema: "afl/fs-dir@1", root_digest, entries: [{ path, kind: "file" | "symlink", mode, sha256?, size?, target? }] }` with strictly Unicode 15.1 NFC-normalized, lexicographically sorted unique relative POSIX paths (no empty segments, no `.`/`..`, no special files, no case-folded filesystem aliases), exact blob digest + mode (`0644`/`0755` for files) verification, and pre-extraction validation that every multi-hop relative symlink chain stays confined within the mount root (and within the selected `paths` subset when `paths` filtering is applied).
- **Direct workflow inputs & authenticated repository origin:** Workflows may declare `inputs { codebase: git.RepoTree }` or `inputs { docs: fs.DirRef }` (for `spawn_subrun` or pre-staged content-addressed runs). Repository origin for `policy.allowed_repos` MUST be established by authenticated capture or parent attestation cryptographically binding the allowed `repo` slug to the descriptor digest (a self-declared `repo` field inside an unauthenticated descriptor cannot establish origin). Content trust is tracked separately from repository identity and follows §3.6.
- **Generic `ArtifactRef`:** Any content-addressed non-tree regular file artifact (media type neither `application/vnd.afl.local-tree+json` nor `application/vnd.afl.fs-dir+json`) is mountable as a read-only regular file inside `context.filesystem.entries`.

### 2. Explicit `context.filesystem` and `agent.filesystem_access` (Layer 0)

Zero new hard keywords and zero new Layer-0 IR opcodes:

- Add contextual key `filesystem` on `context` (lowered into `filesystem` on the `context` opcode in `afl/ir@5`):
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
  Each entry accepts `{ source: <Expr>, access: read_only | read_write, paths?: List<Text> }`. Multiple named trees (e.g., `"base"` and `"candidate"`) may be mounted simultaneously. Logical workspace paths are always mount-relative: the logical workspace root and omitted `cwd` are represented canonically as `"."` in `EffectRequest`, simulator assertions, and pinned workspace headers, and mapped to physical `<attempt_root>` paths only at execution.
- Add `filesystem_access: none | read_only | read_write` (default `none`) on `agent` and `agent template` (replacing any ambient `workspace_access` property). Lowered onto `@std/agent@1.run@1` in `afl/ir@5`.

### 3. Static verifier rules (`crates/afl-ir`)

1. **Mountable types & non-empty map (`E0201`):** `context.filesystem.entries` must be non-empty (`entries: {}` is rejected with `E0201`). Every `entries.<path>.source` must typecheck as `@af/git@1.RepoTree`, `@std/fs@1.DirRef`, or `ArtifactRef`. Plain `Text`, `Int`, or authority handles (`DecisionReceipt`, `Grant`, `EntryHandle`) are rejected.
2. **Literal relative POSIX path hygiene & Unicode case-folded prefix collision rejection (`E0201`):** Every entry key and explicit `cwd` must be a compile-time string literal Unicode 15.1 NFC-normalized relative POSIX path with no leading `/`, no trailing `/`, no empty segments (`//`), no explicit `.` or `..` segments (omitted `cwd` canonicalizes to logical `"."`, whereas explicit `"."` segments in source literals are prohibited), and no NUL/control characters. For both equality and ancestor/descendant prefix overlap checks, every path component is Unicode 15.1 NFC-normalized and simple case-folded before comparison — rejecting exact collisions (`"Repo"` and `"repo"`), filesystem aliases, AND case-folded nested prefixes (`"Repo"` and `"repo/sub"` in either declaration order, including Unicode case-folding variants). Explicit `cwd` containment against mounted directory entries (`git.RepoTree` or `fs.DirRef`) requires **exact logical component spelling** matching the declared mounted entry prefix before physical resolution (while retaining folded collision detection across entries), tested on both case-sensitive and case-insensitive hosts, and requires `cwd` at execution time to resolve to an existing directory confined to its mounted entry without escaping symlinks.
3. **Phase 1 `paths` filter soundness (`E0201`):** `paths` is **rejected on `@af/git@1.RepoTree` with `E0201` in Phase 1**; mounting a `RepoTree` explicitly grants access to the entire captured repository and its captured history (checkout-only filtering is forbidden because retained `.git` objects expose excluded files via `git show`). For `fs.DirRef`, `paths` filters must be non-empty NFC relative POSIX literals (exact relative files or recursive directory prefixes, no empty segments/`..`/control chars); empty `paths: []`, invalid filters, filters on regular-file `ArtifactRef` entries (`E0201`), unmatched filters at materialization (`E_FILESYSTEM_MOUNT_ERROR`), or filtered `DirRef` symlinks whose resolved chains leave the selected `paths` subset (`E_FILESYSTEM_MOUNT_ERROR`) are rejected.
4. **Bidirectional agent/context contract (`E0407`):**
   - Invoking `agent.run` with a `context` carrying `filesystem` on an agent whose `filesystem_access` is `none` (or omitted) fails with `E0407`.
   - Invoking `agent.run` on an agent with `filesystem_access != none` using a `context` without `filesystem` fails with `E0407`.
5. **Access-mode soundness (`E0201`) & Phase 1 `read_write` deferral (`E0901`):**
   - `read_only: true` or `filesystem_access: read_only` conflicts with any entry declaring `access: read_write` (`E0201`).
   - Diagnostic precedence: Phase 1 parses and typechecks `filesystem_access: read_write` and `access: read_write`. Across invocations with multiple independent errors, diagnostics follow deterministic precedence — structural/type/path/contradictory-permission `E0201` first, capability-mismatch `E0407` second, trust/provenance `E0401` third, and deferred-feature `E0901` last — rejecting every writable declaration (including unused agents and agent templates) with `E0901` at check time before `af lang pin` or execution until copy-on-write diff-sealing, authenticated provenance, `TaskOutput`-capped trust, and explicit `decide` endorsement before `VerifiedOp` sinks are specified. Writable mounts are not advertised as executable in Phase 1.
6. **Trust lattice meet, Phase 1 direct-input bounds, authenticated origin, agent output cap & immutable replay bindings (`E0401`):**
   - **Phase 1 direct-input bound:** In Phase 1, every direct workflow input (`inputs { ... }`) is statically assigned **`UserInput`** trust. Elevated static direct-input bounds (e.g., attested parent-subrun delegation) are deferred until a future revision specifies full contract syntax, authorized issuers, digest/type binding, delegation rules, and fail-closed authentication.
   - **Authenticated repository-origin contract & verification point:** Every `RepoTree` mount carries an authenticated origin attestation record `{ attestation_ref, issuer, repo_slug, descriptor_digest }` (produced by host-attested `snapshot_repo@1` / `checkout_worktree@1` / `seal_snapshot@1` or an authorized parent attestation). Before mount admission, the runtime verifies the issuer against trust policy, verifies `descriptor_digest` matches the mounted `tree_ref`, and verifies `repo_slug` satisfies `policy.allowed_repos`; self-declared descriptor `repo` fields alone never satisfy origin checks, and origin authentication never independently elevates content trust.
   - **Recursive composite trust & meet identity:** Absent `input` arguments and empty `context.include` lists evaluate to the **lattice-top meet identity** (so `Meet` is well-defined for invocations like `agent.run(agent: neon_planner, context: plan_ctx)`). For composite expressions (records, lists, nested projections), `Trust(expr)` is computed recursively as the lattice meet of all contributing leaf/field values while preserving per-field trust bounds.
   - **Effective input trust & mandatory `TaskOutput` cap on agent outputs:**
     - `EffectiveTrust = Meet(Meet(Trust(c) for c in context.include), Meet(Trust(e.source) for e in context.filesystem.entries), Trust(input))`
     - **`OutputTrust = Meet(EffectiveTrust, TaskOutput)`** for every output value and nested field produced by `agent.run`. Even when every input and mounted entry is `VerifiedOp` (or lattice-top), an agent's generated output NEVER retains `VerifiedOp` trust; implicit promotion is prohibited, and flowing any agent output into a `VerifiedOp` (or higher-trust) sink without an authorized `decide` endorsement fails statically with `E0401`.
   - Trust bounds and the `TaskOutput` cap propagate deterministically through nested values, `spawn_subrun` boundaries, and `agent template` instantiation.
   - **Canonical `EffectRequest@2` & immutable replay verification:** `EffectRequest` (`afl/effect-request@2`) for `agent.run` commits canonically (sorted keys) to the resolved logical `filesystem` map (`mount_path -> { kind, schema, artifact_ref, media_type, commit_sha?, git_tree_sha?, pack_sha256?, history_mode?, access, paths?, origin_attestation_digest?, source_trust, trust_evidence_ref }`), logical `cwd` (`"."` when omitted, canonical relative path when explicit), `effective_trust`, and `output_trust` — referencing immutable Store (`afl/store@21`) producer, input, and endorsement evidence records that cryptographically bind each source digest to its `source_trust` assignment, and containing **zero physical host/attempt paths** so requests are byte-identical across retries and replay under different physical roots. Replay retrieves and verifies these immutable Store bindings, recomputes `source_trust`, `effective_trust`, and `output_trust`, and fails closed if any binding is absent, forged, or diverges (verified by mixed-nested and forged-metadata parity cases in verifier, simulator, and runtime).

### 4. Native, isolated, kernel-confined ephemeral materialization & provider contract (Zero MCP)

- **Zero ambient host paths (breaking removal):** Remove `readonly_workspace` from provider configs and `/etc/af/host-admission.toml` (refused at config load per ADR-0145 Clause 1), and remove the `std::env::current_dir()` fallback from `readonly_connectors.rs`. `[local_repositories."owner/repo"]` in `/etc/af/host-admission.toml` is used strictly by `LocalGit` capture ops (`snapshot_repo@1`, `checkout_worktree@1`). Never silently restore ambient authority.
- **Fail-closed kernel-enforced OS confinement (mandatory before execution):**
  - Every `filesystem_access: read_only` execution MUST run inside a fail-closed, kernel-enforced OS sandbox with **sandbox root = `<attempt_root>`** and **working directory = `<attempt_root>/<cwd>`** (default `<attempt_root>` when `cwd` is omitted), binding **only** declared mounted entries (read-only), required runtime/system paths, a separate private ephemeral writable `$TMPDIR` outside all mounted sources, and (for native subscription CLIs) the minimum admitted provider CLI profile paths — **never** host `/etc/af`, `runs.sqlite`, sibling attempts, or unrelated host paths:
    - **Linux:** `bwrap` with mandatory process/IPC isolation (`--unshare-pid --proc /proc --unshare-ipc --die-with-parent`) and kernel read-only bind mounts (`--ro-bind` / `MS_BIND | MS_RDONLY | MS_NOSUID | MS_NODEV`) for mounted entries, private ephemeral writable `$TMPDIR`, required runtime/system paths, and the minimum admitted provider CLI profile paths. Retain `--unshare-net` for local non-network capture/overlay operations and future brokered API backends.
    - **macOS:** Seatbelt (`sandbox-exec`) profile denying all writes outside private `$TMPDIR` and per-attempt ephemeral CLI state, isolating host/sibling process inspection, and denying reads outside `<attempt_root>`, required system/runtime paths, and the minimum admitted provider CLI profile (never host `/etc/af`, `runs.sqlite`, sibling attempts, or unrelated host paths).
    - **Windows:** `AppContainer` with read-only ACLs on `<attempt_root>`, process/job isolation, writable private `$TMPDIR`, and access restricted to required runtime paths and the minimum admitted provider CLI profile.
  - All descendant processes spawned by the agent MUST inherit the exact same read-only, filesystem-scoped, process-isolated, and destination-enforced confinement.
  - **Minimum CLI profile boundary & ephemeral session state:** Specify the minimum required profile paths per CLI (`codex`: `CODEX_HOME` auth/config; `agy`: `antigravity_home` auth/config). Persistent authentication and configuration files are mounted read-only wherever supported, while mutable CLI session/cache/transcript state is redirected to private per-attempt ephemeral storage and discarded after attempt exit so spawned commands cannot mutate persistent auth or leak state across attempts (verified by negative persistent-state mutation probes).
  - **Native subscription CLI execution & fail-closed outbound destination enforcement (no custom JSON action loop):** Native `codex-cli` and `agy-cli` subscription binaries MUST run directly inside the OS-confined read-only workspace using their native read-only tools — do NOT replace native CLI tools with a custom JSON action loop or mediated tool protocol. Native subscription CLIs retain access to their admitted CLI profile and outbound model-API HTTPS needed for native execution (credential-free `--unshare-net` is NOT required for subscription CLIs; `--unshare-net` is retained for local non-network capture/overlay ops and future brokered API backends). To prevent `command(*)` or native shell descendants from exfiltrating mounted data or profile contents to arbitrary hosts, outbound network access for the CLI and all descendants MUST be restricted fail-closed to the admitted provider model-API endpoints (including fail-closed DNS resolution, TCP/TLS connection enforcement, and redirect handling); if destination enforcement is unavailable on the host, admission fails closed with `E_FILESYSTEM_MOUNT_ERROR`. Keep CLI-level web, MCP, and write tools strictly disabled at CLI invocation, retain `Transcript::parse` allowlists as defense in depth, and document residual risks (readable CLI profile credentials and permitted model-endpoint transfers) explicitly in security documentation.
  - **Output token budget (`budget_enforcement = "soft_per_attempt"`):** Native subscription CLIs adopt `budget_enforcement = "soft_per_attempt"` (matching `afl.env.toml` and existing zero-tool `codex-subscription` and `antigravity` adapters): reserve the full Attempt ceiling pre-dispatch, check observed total turn usage post-turn against the ceiling (`E_TOKEN_CEILING_EXCEEDED`), and settle observed usage — do NOT require a non-existent per-turn `--max-output-tokens` CLI flag.
  - **No fail-open fallback:** POSIX `0555`/`0444` permission bits are **never** accepted as a substitute for kernel-enforced isolation. If required OS confinement or destination enforcement is unavailable on the host, admission/dispatch fails closed with non-retryable `E_FILESYSTEM_MOUNT_ERROR`.
- **Pre-extraction tree inspection & fresh `.git/config` synthesis:**
  - Before extracting any `RepoTree` or `DirRef`, inspect every tree object/entry in memory and reject escaping symlinks (including complete multi-hop relative symlink chains resolved against each mount boundary), special files (FIFOs, sockets, char/block devices), unsafe gitlinks/submodules, and source `.git` metadata collisions (`E_FILESYSTEM_MOUNT_ERROR`).
  - During capture (`snapshot_repo@1`), materialization, and agent execution: clear inherited `GIT_*` environment variables, enforce `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and `GIT_ATTR_NOSYSTEM=1`, delete all `.git/hooks/*`, and **synthesize runtime Git metadata and a minimal `.git/config` exclusively from trusted constants** (never copying host-mirror config), excluding `core.sshCommand`, `diff.external`, `filter.*`, `merge.*.driver`, `alias.*`, `include.path`/`includeIf.*`, remotes/URLs/credentials, and setting `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.pager=cat`, `protocol.file.allow=never`, `submodule.recurse=false`. For user-namespace ownership compatibility, use namespace-compatible UID mapping or trusted per-attempt protected Git configuration (`GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_*`/`GIT_CONFIG_VALUE_*` for exact non-wildcard `safe.directory` `<attempt_root>/<mount_path>`) — never embedding attempt-specific physical paths inside shared per-run cached `.git/config` metadata.
  - **Per-run immutable cache (bounded Linux optimization):** Optional per-run materialized tree caching is permitted **only on Linux** (macOS and Windows always materialize independently per attempt) when keyed strictly by `(run_id, artifact_ref_digest, paths_digest)` (canonical filter digest, covering `commit_sha`, `pack_sha256`, `diff_ref`, `git_tree_sha`, `history_mode`), stored in a host-private `0700` cache root outside `<attempt_root>` and `$TMPDIR`, cleaned up deterministically on run completion or abort, never shared across runs, verified immutable, exposed strictly via kernel-enforced read-only bind mounts, and **revalidating authorization and provenance on every cache hit**. Otherwise materialize independently per attempt under mandatory confinement.
  - Verify mounted tree integrity after attempt exit; any digest mismatch fails closed with non-retryable `E_FILESYSTEM_INTEGRITY_VIOLATION`.
- **Auto-generated pinned workspace header:** When `context.filesystem` is present, AFL prepends a deterministic `[AF WORKSPACE]` manifest using **logical mount-relative identities only** (`workspace_root: "."`, logical `cwd`, sorted mounted paths, resolved `commit_sha`/`artifact_ref`/`media_type`, `read_only` mode — zero physical host/attempt paths so prompts are byte-identical across retries/replay). This header is **pinned exempt from `on_overflow` truncation**; if the pinned header alone exceeds `max_tokens`, execution fails closed with `E_TOKEN_CEILING_EXCEEDED`.
- **Native CLI adapter wiring, default-deny allowlists & preflight:**
  - When `context.filesystem` is absent: keep strict zero-tool mode (`agy` denies all tools; `codex` sets `features.shell_tool=false`, `features.code_mode=false`, `features.code_mode_host=false`).
  - When `context.filesystem` is present (`read_only`):
    - **Pre-execution default-deny tool allowlists** are enforced at CLI invocation for both adapters (with `Transcript::parse` retained as defense-in-depth):
      - `antigravity.rs` (`agy-cli`): sandbox root `<attempt_root>`, `current_dir` `<attempt_root>/<cwd>`; `--sandbox --settings` configures explicit allowlist `["read_file(*)", "command(*)"]` and explicit denylist `["write_file(*)", "mcp(*)", "read_url(*)", "execute_url(*)"]`, removing all 9 obsolete `list_dir(*)`/`grep_search(*)` rules; `Transcript::parse` permits only `read_file`, `run_command`, `finish` and rejects any mutating/network/MCP/subagent tool with `E_DISALLOWED_TOOL`.
      - `codex_subscription.rs` (`codex-cli`): sandbox root `<attempt_root>`, `current_dir` `<attempt_root>/<cwd>`; `--sandbox read-only --skip-git-repo-check`, `web_search="disabled"`, `mcp_servers={}`, `plugins={}`, `features.multi_agent=false`, `features.shell_tool=true`, `features.code_mode=true`, `features.code_mode_host=true`; `Transcript::parse` enforces an **explicit default-deny allowlist** of read-only item/tool kinds (rejecting unrecognized/future item kinds, code-mode write primitives, `file_change`, `patch`, `mcp_tool_call`, and `web_search` with `E_DISALLOWED_TOOL`).
    - Pure-API providers without native filesystem execution declare `supports_filesystem = false` and fail at **both** `af lang pin` and runtime dispatch/admission with `E_PROVIDER_CAPABILITY_MISSING`.
  - **Helper binary & enrollment preflight (zero tokens spent on broken hosts):**
    - `codex_subscription::Configuration::verify_installation()` verifies sibling `<codex_dir>/codex-code-mode-host` exists, is canonical, sits in a host-protected path, is root/admin-owned, is non-writable by group/other, matches its admitted digest, and executes inside the exact same OS-confined read-only workspace whenever `filesystem_access: read_only` is admitted (non-retryable `E_HELPER_BINARY_MISSING` when absent, `E_HELPER_BINARY_INVALID` with specific reason when ownership/mode/digest/path check fails).
    - Enrollment smoke probes verify: (a) positive — `agy` emits zero `ignoring invalid deny entry` warnings, admitted model-API HTTPS connectivity succeeds, and both `agy` and `codex` (including native `codex --sandbox read-only` and `codex-code-mode-host` exercised inside the actual outer OS sandbox) succeed natively on a 1-file ephemeral read-only Git repo; (b) negative — writes inside mounted repo return `EROFS`/`EACCES`, persistent CLI auth/config mutation fails, host/sibling process inspection is blocked, reads of `/etc/af`, `runs.sqlite`, sibling attempts, and unrelated host paths outside `<attempt_root>` fail both via shell commands AND independently via `agy`'s native `read_file` tool (including escaping symlinks), arbitrary non-model-API HTTPS requests and synthetic-profile-exfiltration attempts from shell commands fail closed, and disallowed web/MCP/write tool calls fail closed with `E_DISALLOWED_TOOL`.
  - **Structured error taxonomy:** Persist and surface in `runs.sqlite` (`operation_attempts`) and `af lang status --json` / `start --json`:
    - Non-retryable policy/validation/capability codes: `E_INVALID_INPUT` (runtime input validation failure such as invalid `snapshot_repo@1` history bounds), `E_DISALLOWED_TOOL` (tool-level policy violation in adapter/transcript — distinct from OS `EROFS`/`EACCES` returned to an allowed read-only shell command and from CLI authorization refusal), `E_CLI_PERMISSION_DENIED` (native CLI authorization/sandbox refusal), `E_TOKEN_CEILING_EXCEEDED`, `E_PACK_LIMIT_EXCEEDED`, `E_PROVIDER_CAPABILITY_MISSING`,
    - Bounded-retry model-output diagnostic: `E_SCHEMA_MISMATCH` (bounded retries strictly under the configured attempt budget for invalid model JSON output),
    - Non-retryable infrastructure/integrity codes: `E_HELPER_BINARY_MISSING`, `E_HELPER_BINARY_INVALID`, `E_FILESYSTEM_MOUNT_ERROR`, `E_FILESYSTEM_INTEGRITY_VIOLATION`.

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
| Valid `snapshot_repo@1` + `context.filesystem` + `filesystem_access: read_only` checked, compiled, and simulated (`afl/sim-suite@2`) with typed `RepoTree` fixture, provenance evidence, trust bounds & `expect_filesystem` | `af lang check` exits `0`; `afl/ir@5` `context` opcode binds `filesystem.entries.repo.source` to `codebase.tree_ref`; `afl-sim` enforces identical meet, `TaskOutput` cap, and endorsement rules, rejects missing/mismatched provenance, and asserts complete resolved filesystem map + `cwd` equality across both agents. |
| Omitted `cwd` on `context.filesystem` and replay across different physical `<attempt_root>` paths | Logical `cwd` is `"."` (explicit `"."` literals in source rejected with `E0201`); `EffectRequest` and pinned `[AF WORKSPACE]` header are byte-identical across retries and replay under distinct physical roots. |
| Agent omits `filesystem_access` (or sets `none`) while `agent.run` passes `context.filesystem`, or vice versa | `af lang check` exits `1` with `E0407` (no silent fallback to empty scratch or ambient `cwd`). |
| `entries: {}`, `Text`/`DecisionReceipt` source, `../escape`, explicit `.`, empty segments, overlapping `repo` + `repo/sub`, Unicode case-folded `Repo` + `repo` or `Repo` + `repo/sub` (either order), or `paths` on `RepoTree` | `af lang check` and `afl-sim` exit `1` with `E0201` (identical deterministic diagnostic ordering across verifier and simulator). |
| `filesystem_access: read_write` or `access: read_write` | Parsed and typechecked (`E0201` -> `E0407` -> `E0401` -> `E0901` deterministic precedence), rejecting writable declarations with `E0901` before `af lang pin` or execution. |
| Exclusively `VerifiedOp` inputs & mounts, mixed-trust mounts, absent `input`/empty `include` meet identity, nested values, subruns/templates, or invalid origin attestation (missing evidence, unauthorized issuer, substituted descriptor, mismatched slug/digest) | `OutputTrust = Meet(EffectiveTrust, TaskOutput)` — even exclusively `VerifiedOp` inputs/mounts produce `TaskOutput` requiring authorized `decide` endorsement before `VerifiedOp` sinks (positive endorsed + negative unendorsed `E0401` cases in verifier and `afl-sim`); direct inputs default to `UserInput` in Phase 1; unauthenticated/mismatched origin or absent/divergent replay bindings fail closed. |
| Generic `ArtifactRef` entry carrying `application/vnd.afl.local-tree+json`, or legacy/unknown `RepoTree` descriptor schema | Rejected fail-closed (`E_FILESYSTEM_MOUNT_ERROR`); negative simulator fixtures cover provenance, descriptor versions, replay divergence, and any missing/extra/unequal resolved-map field. |
| Pre-extraction `RepoTree`/`DirRef` contains escaping multi-hop symlink chain, FIFO/device, unsafe gitlink, or source `.git` collision | Pre-extraction validator rejects symlink chains, special files, gitlinks, and source `.git` collisions with `E_FILESYSTEM_MOUNT_ERROR`; runtime Git metadata and `.git/config` are synthesized exclusively from trusted constants with `GIT_ATTR_NOSYSTEM=1` and exact non-wildcard `safe.directory`. |
| Host lacks kernel RO/namespace confinement, or `codex-code-mode-host` is absent vs. group-writable/wrong-owner/bad-digest | Fails closed before dispatching any turn with non-retryable `E_FILESYSTEM_MOUNT_ERROR`, `E_HELPER_BINARY_MISSING` (absent), or `E_HELPER_BINARY_INVALID` (invalid ownership/mode/digest/path) (`0` tokens spent). |
| Agent shell command attempts to write in mounted `repo/` or read `/etc/af/host-admission.toml`, `runs.sqlite`, or sibling attempts | Kernel sandbox returns `EROFS`/`EACCES`/`ENOENT` (distinct from tool-level `E_DISALLOWED_TOOL`); mounted tree digest unchanged; mutating/web/MCP/disallowed tool calls fail with `E_DISALLOWED_TOOL`; observed total turn usage exceeding the reserved Attempt ceiling fails with `E_TOKEN_CEILING_EXCEEDED` under `budget_enforcement = "soft_per_attempt"`. |
| Legacy `readonly_workspace` in host-admission or old `afl/ir@4` / `afl/sim-suite@1` record loaded by new release | Fails closed per ADR-0145 Clauses 1–2 with clear unknown-key / unsupported-version error; historical Stores/Pins continue running on their pinned release via `af self` dispatch. |
| Live Neon (`agy-cli`) + Astra (`codex-cli`) execution of `ci_implementation_plan.afl` on Linux worker with zero `readonly_workspace` | Both agents natively inspect the exact same materialized `codebase.tree_ref` (`git log`, `rg`, `read_file`), zero `ignoring invalid deny entry` warnings, zero `"code-mode host is disabled"` errors, and `runs.sqlite` records exact `commit_sha` + `git_tree_sha`. |

## Compatibility, ADR-0145 versioning, and delivery

- **Language header:** remains `afl 1`. Genuinely zero-tool workflows (those not using `readonly_workspace` or ambient `cwd`) keep identical source syntax and zero-tool execution semantics.
- **ADR-0145 compliance (Clauses 1–4 — read only what this release writes, version every changed shape):**
  - Every persisted shape whose wire/storage schema changes takes a new version together with its writers, readers, Store validation, JSON Schema, and parity fixtures:
    - `afl/repo-tree@2` (upgraded `application/vnd.afl.local-tree+json` descriptor schema; legacy/missing/unknown descriptor versions rejected fail-closed) and `afl/fs-dir@1` (`application/vnd.afl.fs-dir+json`),
    - `afl/ir@4` -> **`afl/ir@5`** (adds `filesystem` on `context` opcode and `filesystem_access` on `@std/agent@1.run@1` call),
    - `afl/sim-suite@1` -> **`afl/sim-suite@2`** (adds typed `RepoTree`/`DirRef` fixtures and `expect_filesystem` complete-map assertions),
    - `afl/effect-request@1` -> **`afl/effect-request@2`** (commits canonical resolved logical `filesystem` map and logical `cwd`),
    - `afl/store@20` -> **`afl/store@21`** (adds structured diagnostic code columns on `operation_attempts` and canonical filesystem provenance binding).
  - **Release gate:** Audit every other persisted shape, producer, and consumer touched during implementation (including `git.checkout_worktree@1`, `git.seal_snapshot@1`, `bench.run_suite@1`, and all stored-artifact consumers), bump every changed version together with writers, readers, Store validation, JSON Schema, and parity fixtures per ADR-0145 Clause 2, require fresh compatible captures for new-release execution, preserve historical artifacts unchanged, and verify historical-pin dispatch tests execute through their originally pinned release.
  - Per ADR-0145 Clauses 1–2, **no legacy compatibility readers or aliases are added**: old persisted shapes (`afl/ir@4`, `afl/sim-suite@1`, `afl/store@20`, pre-`afl/repo-tree@2` descriptors) and removed config keys (`readonly_workspace`) fail closed cleanly with an unknown-version / unknown-key error.
  - Per ADR-0145 Clause 4, existing historical Stores and captured Pins remain untouched and continue executing on their originally pinned `af` release via `af self` dispatch.
- **Breaking removal inventory & migration:**
  - Removed: `readonly_workspace` in host-admission/provider configs, and `std::env::current_dir()` fallback in `crates/af/src/lang/lifecycle/readonly_connectors.rs`.
  - Migration: workflows that relied on ambient workspace paths (`ci_implementation_plan.afl`, `af-dev-issue.afl`, `readonly-codebase-plan.afl`) migrate explicitly to `git.snapshot_repo@1` (or typed `RepoTree`/`DirRef` inputs) + `context.filesystem` + `filesystem_access: read_only`.
- **Affected surfaces:** `docs/design/afl-v1/LANGUAGE-SPEC.md` (§2.2, §3.1, §4.1, §5.2, §7.4, Appendix A), `docs/aflip/`, `crates/afl-lang`, `crates/afl-ir`, `crates/afl-sim`, `crates/af-connector`, `crates/af` (`local_git.rs`, `provider/antigravity.rs`, `provider/codex_subscription.rs`, `provider/context.rs`, `readonly_connectors.rs`, store/effect schemas), and scenario workflows (`ci_implementation_plan.afl`, `af-dev-issue.afl`, `readonly-codebase-plan.afl`).
- **Delivery order:** Phase 0 formal AFLIP design review (**Antigravity** + **Terra** independent challenges + **Astra** final evaluation, zero `pi-personal` per `owner-directive-20261224-explicit-filesystem-antigravity-no-pi` and re-verified on the amended Option B native-CLI proposal per `owner-directive-20261226-explicit-filesystem-option-b-native-clis`) -> Phase 1 language/IR/`afl/ir@5`/`afl/sim-suite@2` -> Phase 2 kernel-confined `Overlay`/`LocalGit` ephemeral materialization & `RepoTree` verification -> Phase 3 native `codex-cli` and `agy-cli` OS-confined read-only execution, default-deny allowlists, `soft_per_attempt` token budgeting & preflight -> Phase 4 workflow migration & live Linux verification (security-sensitive host/trust changes `HOST-01..HOST-03`/`GOV-01` gated on explicit owner approval; protected merge of Phases 0–4 pre-approved once verified).

## Alternatives and resolved decisions

1. **Ambient `readonly_workspace` in host-admission / bare `workspace_access: readonly` on `agent`:** Rejected. Hides repository identity, commit SHA, and multi-tree equality outside `.afl`, breaking static provenance, `Pin` reproducibility, and `afl-sim` verification.
2. **Host-mediated MCP read-only code tools (`af_list_tree`, `af_read_file`, `af_search`) instead of a native filesystem:** Rejected per owner architectural direction. Forces coding agents off their native training distribution; weaker agents instinctively invoke `git` / `ls` / `rg`, receive errors or empty results, and stall. Native ephemeral kernel-confined read-only materialization with a real sanitized `.git` directory delivers both strong OS isolation and frictionless native tooling.
3. **Materialization cache (Resolved):** Per-run caching is permitted *only* when keyed strictly by `(run_id, artifact_ref_digest, paths_digest)` (covering commit, pack, diff, tree, and history), never shared across runs, verified immutable, and mounted via kernel-enforced read-only bind mounts; otherwise materialize independently per attempt under mandatory confinement.
4. **ADR-0145 schema versioning (Resolved):** Bump `afl/ir@5`, `afl/sim-suite@2`, `afl/effect-request@2`, and `afl/store@21` together with writers/readers/schemas/fixtures, and fail closed on old versions without legacy compatibility readers (ADR-0145 Clauses 1–4).
5. **`read_write` scope (Resolved):** Parse and typecheck `read_write` for accurate diagnostics, then reject every writable capability or entry with `E0901` before pin or execution in Phase 1 until copy-on-write diff-sealing, provenance, and trust-downgrade semantics are specified.
