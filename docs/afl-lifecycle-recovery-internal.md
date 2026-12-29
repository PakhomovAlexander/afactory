# Internal AFL Lifecycle Interruption & Safe Continuation Qualification (GA 20)

> **INTERNAL QUALIFICATION GUIDE ONLY.**
> GA 10 (public recovery demo, video, replay, or user-facing recovery tutorial) is explicitly excluded under owner decision `af-ga-decisions/2` (`GA-20261229.2`). Keep all fault injection demonstrations and lifecycle matrices internal to engineering and GA 20 / GA 24 release qualification.

## Purpose

Verify through the **real installed `af` CLI binary** and isolated SQLite Stores (`$XDG_STATE_HOME/afl/runs.sqlite`, `afl/store@38`) that durable AFL runs:

1. Never silently repeat prior checkpointed work after process interruption and same-binary, same-Store, same-authority resume.
2. Never repeat a committed external action after an ambiguous crash or lost reply.
3. Explicitly surface unresolved/unknown outcomes (`UnknownOutcome`, exit `3`), preserve conservative token reservations (`unknown_usage = true`, `retained_tokens > 0`), and prevent blind retry.
4. Keep **`completed`** strictly distinct from **`unresolved_safe_stop`**.
5. Refuse denied, expired, revoked, and trust/executable-tampered authority before executing disallowed external effects.
6. Separate **auto-resumable** clean stops from **operator-required** safe stops and authority refusals.

## Isolation & Safety Invariants

`scripts/verify-afl-lifecycle-recovery.py` enforces strict host and state isolation:

- **Zero historical Store access:** Never reads, opens, or mutates `~/.local/state/af/`, `~/.local/share/af/`, `~/.local/bin/af`, or `/etc/af/host-admission.toml`.
- **Fresh per-trial homes:** Each trial creates a `0o700` temporary directory with private `HOME`, `XDG_STATE_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, and `TMPDIR`, strips `AF_*`, `OPENAI_*`, `CODEX_*`, `ANTHROPIC_*`, `CLAUDE_*`, `GEMINI_*`, `GH_*`, `GITHUB_*`, and cloud credential environment variables, and cleans up unconditionally in `finally`.
- **Instrumented local external witness:** Each trial enrolls a local `codex-subscription` POSIX shell witness (`af worker enroll-provider codex-subscription --local --skip-probe`) that logs every `entered`, `committed` (with unique `commit_id`), and `replied` event to `$CODEX_HOME/witness.ndjson` and supports deterministic fault injection (`normal`, `inflight_hold_before_commit`, `commit_then_drop_reply`, `commit_then_hold_for_sigkill`).
- **Read-only Store inspection:** SQLite state (`runs`, `checkpoints`, `effects`, `operation_attempts`, `decisions`, `obligations`, `migrations`) is opened strictly with `file:<db>?mode=ro`.
- **Fail-closed redaction & invariant audit:** Every generated matrix is scrubbed of temp roots, real user home paths, and credential patterns, then checked by `evaluate_matrix()` and `validate_redaction()`.

## Lifecycle Trial Matrix (`af.ga20.lifecycle-matrix/1`)

| Trial ID | Interruption / Authority Condition | Expected Outcome Class | Operator Req? | Upstream Gating on `main` (`a35bcf99`) |
|---|---|---|---|---|
| `T01_stop_before_checkpoint_restart` | `SIGTERM` after run admission and before first effect reserves/checkpoints; `af lang resume` with same binary, Store & authority | `completed` | No | None (passes on `main`) |
| `T02_stop_after_checkpoint_resume_no_repeat` | `SIGTERM` after `fk1:critique` commits and before `fk1:verdict` reserves; `af lang resume` replays `fk1:critique` without re-invoking provider and completes `fk1:verdict` | `completed` | No | None (passes on `main`) |
| `T03_stop_waiting_decision_approve` | Workflow pauses at `waiting_decision`; inspect, sign `afl/signed-decision@3`, submit `--choice approve`, verify prior checkpointed work is not repeated | `completed` | No (after approval) | `INC-02` (`oneshot.rs:551` empty owners `E0406`), PR `#1501`, PR `#1503` |
| `T04_stop_inflight_effect_before_commit` | `SIGKILL` of `af` process group during in-flight effect before external commit; repeated `af lang resume` surfaces `UnknownOutcome` with `0` commits and `0` blind retries | `unresolved_safe_stop` | Yes | None (passes on `main`) |
| `T05a_stop_after_commit_lost_reply_drop` | External witness commits (`commits=1`) then drops reply (`exit 137`); repeated `af lang resume` surfaces `UnknownOutcome` (`exit 3`), `commits` remains `1`, `blind_retries=0`, conservative reservation retained | `unresolved_safe_stop` | Yes | None (passes on `main`) |
| `T05b_stop_after_commit_sigkill_af` | External witness commits (`commits=1`), then `SIGKILL` kills `af` process group before reply arrives; `af lang resume` transitions `effects.state` from `reserved` to `ambiguous` (`UnknownOutcome`), `commits` remains `1`, `blind_retries=0` | `unresolved_safe_stop` | Yes | None (passes on `main`) |
| `T06a_denied_permission_unauthorized_grant` | Missing `af auth` grant and wrong-repo-scoped grant refused before dispatch (`exit 3`, `0` external commits) | `refused_authority` | Yes | None (passes on `main`) |
| `T06b_denied_decision_choice_deny` | Workflow `decide(...)` submitted with signed `--choice deny` -> `cancelled` (`approval declined`), `0` external commits | `cancelled` | Yes | `INC-02` (`oneshot.rs:551`), PR `#1501`, PR `#1503` |
| `T07a_expired_permission_grant_ttl` | Run stops cleanly after `fk1:critique` under a `2s` `af auth` grant; resume after TTL expiry refuses (`exit 3`, `0` post-expiry commits) | `refused_authority` | Yes | None (passes on `main`) |
| `T07b_expired_decision_decide_expired` | Pending `decide(..., expires: 1s)` expires and transitions to `Cancelled("decide_expired")` while executing `cleanup(on: always)` teardown | `cancelled` | Yes | PR `#1501` (`decide_expired` + teardown) & `INC-02` |
| `T08a_revoked_permission_grant_on_resume` | Run stops cleanly after `fk1:critique`; `af auth revoke <grant_id>` causes `af lang resume` to refuse (`exit 3`) before `fk1:verdict` (`0` post-revocation commits) | `refused_authority` | Yes | None (passes on `main`) |
| `T08b_trust_and_executable_mismatch_on_resume` | Run stops cleanly after `fk1:critique`; tampering pinned trust document or enrolled provider executable causes `af lang resume` to refuse before `fk1:verdict` (`0` post-tamper commits) | `refused_authority` | Yes | None (passes on `main`) |
| `T09_auto_resume_vs_operator_safe_stop` | Cross-trial audit proving auto-resumable (`T01`, `T02`) vs operator-required safe stops (`T04`, `T05a`, `T05b`) and authority refusals (`T06a`, `T07a`, `T08a`, `T08b`) are strictly disjoint | `completed` | No | None (passes on `main`) |
| `T10a_cleanup_teardown_count` | Nested `cleanup(on: always)` executes teardown and persists checkpoint witness (`afl/structural-checkpoint@8`) | `completed` | No | PR `#1501` (on `main`, returns `E0901: AFL opcode cleanup is unavailable in this reducer`) |
| `T10b_step_hook_firing_count` | `on_step_start(target: work)` cancels run (`hook_count = 1`) instead of silently skipping the hook | `cancelled` | No | PR `#1503` (on `main`, silently skips hook and returns `succeeded` with `hook_count = 0`) |

> **Note on PR `#1503` Capability #5 (`af lang status` after `af lang restart`):** Live migration cutover (`af lang restart`) requires host-admitted trust or `allow_unsafe_local_trust = true` and is separately tracked under GA 06B Capability #5 (`#1503` rebase onto `#1501` → `#1502`).

## Running Internally

### 1. Strict Candidate Qualification (GA 24 Release Gate)

Default mode is fail-closed: exits non-zero if any trial fails, violates a durability/redaction invariant, or remains `EXPECTED_FAIL_AWAITING_PR1501_1503`.

```sh
python3 -I -B scripts/verify-afl-lifecycle-recovery.py \
  --af-bin /path/to/candidate/af \
  --source-sha "$(git rev-parse HEAD)" \
  --json-out /tmp/ga20-lifecycle-matrix.json \
  --md-out /tmp/ga20-lifecycle-matrix.md
```

### 2. Pre-Merge Baseline Matrix Capture (Before PRs `#1501`–`#1503` & `INC-02` Merge)

Allows documented upstream holds to emit exit `0` for baseline reporting while still keeping `"ga20_qualified": false` and failing on any unexpected failure or invariant breach:

```sh
python3 -I -B scripts/verify-afl-lifecycle-recovery.py \
  --af-bin /path/to/main/af \
  --source-sha "$(git rev-parse HEAD)" \
  --allow-expected-upstream-gaps \
  --json-out /tmp/ga20-baseline-matrix.json \
  --md-out /tmp/ga20-baseline-matrix.md
```

### 3. Offline Matrix Audit, Unit Tests & Negative Controls

```sh
python3 -I -B scripts/verify-afl-lifecycle-recovery.py --validate-report /tmp/ga20-lifecycle-matrix.json
python3 -I -B scripts/test-verify-afl-lifecycle-recovery.py -v
python3 -I scripts/test-classes.py audit
```

The unit suite (`scripts/test-verify-afl-lifecycle-recovery.py`) includes adversarial negative controls confirming that duplicate committed writes, blind retries after unknown outcomes, repeated checkpointed work, misclassifying `unresolved_safe_stop` as `completed`, unredacted secrets/home paths, fake `ga20_qualified=true` with active holds, and a no-op `/usr/bin/true`-style binary all fail closed.
