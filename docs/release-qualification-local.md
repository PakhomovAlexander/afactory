# Local Release Qualification Harness (GA 25)

`scripts/qualify-release-local.py` automates per-release local qualification across two isolated starting states — the **Clean-install lane** and the **Upgrade lane** — from one immutable release manifest JSON (`af.release-manifest/1`, produced by GA 24). It emits a strict fail-closed machine-readable scorecard (`af-release-qualification-scorecard/1`) and a sanitized human Markdown summary for GA 13, GA 27, GA 29, and final replay at GA 32.

## Design guarantees

- **No operator workstation leakage:** Every lane verifies the actual execution environment strictly read-only (`HOME`, `XDG_*`, `PATH`, `/usr/local/bin`, `/opt/homebrew/bin`, and `os.environ`) for any pre-existing `af` binary, AF dotfiles (`~/.config/af`, `~/.local/state/af`, `~/.local/share/af`, `~/.af`), or provider credential files/variables (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `~/.codex`, `~/.claude`, etc.). On macOS, `LocalShellDriver` also probes `sysctl -n kern.hv_vmm_present` read-only so macOS VMs cannot pass as bare-metal Apple Silicon hardware. Any leak fails closed before installation.
- **No silent mock fallback:** Running with live qualification required (the default) immediately fails closed (`silent_mock_fallback_refused`) if a mock/fixture driver is supplied or if a live driver attempts to fall back to mocks in any workflow, lifecycle, or rollback step. Fixture mode requires explicit `--driver fixture --allow-fixture-only` and marks every output `release_qualifying: false` and `evidence_class: "fixture_verification_only"`.
- **Fail-closed `BLOCKED` accounting:** Missing live provider access, missing or expired provider grants, missing real Apple Silicon Mac hardware for `aarch64-apple-darwin` claims, architecture mismatches, unsigned/provisional manifests, timeouts, or skipped checks ALWAYS record **`BLOCKED`** — never **`PASS`**.
- **Zero GA 19 standalone read-only provider campaigns:** Manifests or routes referencing GA 19 standalone read-only provider campaigns are refused fail-closed (`ga19_excluded_campaign_refused`).
- **Resumable and single-settlement safe:** Optional `--resume-state-dir` journals bind exact `(manifest_sha256, source_sha, version, os_arch, image_sha256, lane, provider_route, reservation_id)` AND execution mode `(driver_mode, require_live, signature_status, release_qualifying)`. Manifest drift (`resume_manifest_drift`) and cross-mode reuse (`resume_mode_mismatch`) fail closed; a fixture or provisional `PASS` can never satisfy a live qualification request. Duplicate same-mode events after `PASS` return the original receipt without re-running. Ambiguous timeouts on paid/external steps (`bounded_multi_agent_workflow`, `approval_rejection_and_interrupt_resume`, `fresh_shell_edit_and_rerun`, `fresh_state_run_on_new_version`, `rollback_and_prior_work_resume`) stay `BLOCKED` until reconciled out-of-band and confirmed via `--reconciled-timeout`.
- **Strict redaction:** Both JSON scorecards and Markdown summaries redact `/Users/<user>`, `/home/<user>`, macOS `/var/folders/.../T` temp prefixes, local usernames, GitHub/API/Bearer tokens, prefixed secret env assignments (e.g. `OPENAI_API_KEY=<value>`), and personal emails, then run an explicit self-check (`find_redaction_leaks`) before writing output.

## Manifest input contract (`af.release-manifest/1`)

The runner consumes a GA 24 manifest JSON binding:

- `schema`: `"af.release-manifest/1"`
- `repository`: `"PakhomovAlexander/afactory"`
- `version`: stable or RC semver (`X.Y.Z` or `X.Y.Z-rc.N`; nightlies are refused)
- `source_sha`: 40- or 64-character lowercase hex commit SHA
- `manifest_sha256`: optional self-declared canonical digest (`sha256:<64-hex>`) verified against canonical manifest bytes
- `lock_digest`: pinned `.af/af.lock` digest (`sha256:<64-hex>`)
- `install_snippet`: GA 11 HTTPS `install.sh` snippet pinning exact `AF_INSTALL_VERSION=<version>` (must never include `AF_INSTALL_ALLOW_UNSIGNED=1`)
- `targets`: per-target entries for supported triples (`aarch64-apple-darwin`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) carrying `os_arch`, `asset`, `archive_sha256`, `binary_sha256`, and `signature_status`
- `prior_stable`: required for the upgrade lane (`version` strictly older than candidate, `signature_status: "signed"`, and target `archive_sha256` / `binary_sha256`)
- `limits`: `spend_cap_usd`, `max_tokens`, `max_wall_seconds`, `allowed_permissions` (forbidden actions such as `github_push`, `release_sign`, `prod_deploy` fail closed), and `allowed_providers`

## Qualification lanes

### Clean-install lane (`clean_install`)

1. `manifest_integrity` — Schema, digest, source SHA, snippet, caps, and GA 19 exclusion check.
2. `host_and_platform_eligibility` — Native architecture match, real Mac hardware gate for macOS, zero signing keys or production Stores on host, no silent mock fallback.
3. `clean_environment_isolation` — Fails if any AF binary, dotfile, or provider credential leaks in.
4. `missing_prerequisite_refusal` — Verifies installer refuses missing `minisign` with actionable fix and zero installed files.
5. `tampered_signature_and_archive_refusal` — Verifies tampered archive digest and tampered `SHA256SUMS.minisig` are both refused cleanly.
6. `signed_install_and_idempotence` — Installs exact `AF_INSTALL_VERSION` with Minisign verification, verifies archive/binary SHA-256, then repeats install for idempotence.
7. `post_install_cli_and_doctor` — Verifies `PATH` resolution, `af --version --json`, `af self status --json` (`af/self-status@2`), `af doctor --json` (`af/doctor@3`), help, and approved links.
8. `unconfigured_refusal_and_setup_action` — Verifies unconfigured startup refuses with zero attempts, zero spend, and a clear setup action.
9. `provider_consent_and_connection` — Enforces live grant & route authorization, verifies absent and expired auth refusal (zero silent login, paid probe, or mock fallback), checks pre-execution permission/spend disclosure, and connects one approved provider.
10. `bounded_multi_agent_workflow` — Runs bounded local multi-agent bug fix in a disposable repo, verifying expected diff, failing-then-passing regression test, independent second-role verdict, and cost/permission bounds.
11. `approval_rejection_and_interrupt_resume` — Verifies signed approval, clean rejection with zero unauthorized side effects, and interrupted-resume single settlement (`settlement_count == 1`, `effect_count == 1`).
12. `fresh_shell_edit_and_rerun` — Inspects prior output, edits the disposable fixture, and reruns cleanly from a fresh shell within cumulative caps.
13. `fixture_cleanup_and_leak_check` — Always runs (even after prior failure/blocker) and verifies clean teardown of owned fixtures only.

### Upgrade lane (`upgrade`)

1. `manifest_integrity`
2. `host_and_platform_eligibility`
3. `clean_environment_isolation`
4. `prior_stable_install_and_fixture_work` — Installs signed prior stable release and creates purpose-built disposable unfinished fixture work, recording its Store digest and run identity.
5. `upgrade_check_and_install` — Runs `af self update --check` (exit 10), installs signed candidate binary, and verifies default version selection with both versions retained.
6. `unfinished_work_warning_and_no_implicit_migration` — Verifies unfinished-work warning/refusal and unchanged prior Store digest with zero implicit migration, orphaned operations, or duplicate effects (ADR-0145).
7. `fresh_state_run_on_new_version` — Runs bounded workflow in a fresh isolated Store on the new version within caps without touching the prior Store.
8. `rollback_and_prior_work_resume` — Runs `af self rollback` to prior stable, confirms binary/version restoration, and resumes prior unfinished work strictly under its original runtime and Store with single settlement and zero migration.
9. `fixture_cleanup_and_leak_check` — Preserves redacted evidence and cleans up owned disposable fixtures.

## Scorecard output (`af-release-qualification-scorecard/1`)

Each entry is keyed by `(os_arch, image_sha256, lane, provider_route)`. Process exit codes reflect strict fail-closed status:

| Overall status | Exit code | Meaning |
| --- | ---: | --- |
| `PASS` | `0` | All required checks executed and passed (check `release_qualifying` to distinguish live release qualification from fixture verification). |
| `BLOCKED` | `2` | One or more required checks were blocked or skipped (missing live grant, provider, real Mac hardware, assets, or timeout reconciliation); zero `FAIL`. |
| `FAIL` | `1` | Manifest invalid, drift detected, dirty environment, security/tamper/settlement invariant failed, or silent mock fallback attempted. |

## Usage examples

Validate a manifest without running any lane:

```sh
python3 -I -B scripts/qualify-release-local.py \
  --manifest path/to/release-manifest.json \
  --lane both \
  --os-arch x86_64-unknown-linux-musl \
  --image-sha256 sha256:... \
  --provider-route codex-personal \
  --validate-manifest-only
```

Run offline fixture-driver verification (explicitly non-release-qualifying):

```sh
python3 -I -B scripts/qualify-release-local.py \
  --manifest path/to/release-manifest.json \
  --lane both \
  --os-arch x86_64-unknown-linux-musl \
  --image-sha256 sha256:... \
  --provider-route codex-personal \
  --driver fixture \
  --allow-fixture-only \
  --output-json /tmp/scorecard.json \
  --output-md /tmp/summary.md
```

Run unit tests and DevRec catalog audit:

```sh
python3 -I -B scripts/test-qualify-release-local.py -v
python3 -I scripts/test-class-python.py test-qualify-release-local.py /tmp/qualify-release-local-junit.xml
python3 -I scripts/test-classes.py audit
```
