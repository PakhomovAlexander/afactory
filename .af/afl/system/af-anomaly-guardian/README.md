# Afactory anomaly guardian

The guardian polls a read-only receipt mirror. Its Tier-1 observer classifies ten
deterministic signals before the guardian considers starting a handoff subrun.
The remediation prepares a checked local candidate for a signed human decision.
It has no publication or merge step.

The Guardian workflows select `afl.tools/1`. Remediation agents receive zero
callable tools. The workflow seals the repair's returned patch and runs the
configured `task` check in separate steps.

## Prepare the host

1. Build `af` and `af-anomaly-observer` from this revision with
   `cargo build --locked --bin af --bin af-anomaly-observer`. Review the
   workflow locks. Install the built observer as a root-controlled connector
   executable and pin its bytes in the [host configuration](../../../../docs/afl-approval.md).
2. On Linux, register only `@ext/af_anomaly_obs@1.scan@1` as a read-only connector
   using the schemas in [the package](packages/af_anomaly_obs/1/). Authorize it for the
   one repository served by the mirror. The host requires root-controlled mirror
   directories and a regular file. It mounts just that file read-only in the
   existing no-network sandbox. The package requests no credentials, egress or
   writable paths.
3. Pin the read-only handoff workflow under the guardian's host authority and
   capture its signed Pin digest. In the deployment copy of the guardian, replace the
   simulation digest on `spawn_subrun` with that exact Pin digest and run
   `af lang pkg lock` on the deployment copy before signing and pinning it. The
   checked-in guardian has a simulation-only child selector and cannot dispatch
   a live child until the host binds it to a signed handoff Pin.
4. The local executor admits only effect-free or zero-ceiling read-only child
   operations and refuses child decisions. Read the handoff's exact output
   packet and admit the remediation as a separate signed root run. Configure
   separate diagnosis, challenge, repair and verification providers
   and a pinned `task` check profile. Give the guardian the source tree and
   matching base SHA for the epoch. Use the signed `unprotected_paths` policy
   as an exact allowlist. A change outside that list requires the protected
   owner group in addition to the maintainers. Keep the list empty to require
   both groups for every repair.

## Mirror receipts

The exporter is outside the observer. Give it read access to current evidence
and have it atomically replace `/run/af-anomaly-obs/telemetry.json` with one
bounded UTF-8 `af-anomaly-observation/1` projection at a time. Keep the mirror
directory and file root-owned and non-writable by the service user. Keep the
referenced redacted JSON evidence in the artifact Store admitted to the
remediation run. Use the digest and exact byte length of that artifact. Use a
stable subject for the affected pipeline, gate or Finding across source updates.

Each observation has `schema`, `subject`, `evidence_digest`, `evidence_bytes`,
`merged_fix`, `cooldown_slot` and `detection`. The `detection` object has `code`
and `facts`. The observer validates the projection fields and types. For example,
the A1 facts for evaluator evidence blocked by its own gate are
`{"evidence_required":true,"producer_blocked_by_gate":true,"evidence_present":false}`.
The source receipts that establish these facts belong in the evidence artifact.

The other detectors cover blocked Findings behind a passing gate (A2), reader
and writer disagreement for the same contract version (A3), two deterministic
retries on the same inputs (B1), a check truncated by the wall cap (B2),
same-profile preflight environment regression (B3), a worker resource limit
receipt (C1), a reservation held past the known-usage settlement grace (C2),
three consecutive queue polls above the configured threshold (C3), and a
reopened Finding after its fix merged (D1). Missing data must never be projected
as a passing or failing receipt. Set `merged_fix` only on a conclusive post-merge
sample for the same subject.

Use a monotonic cooldown slot for a subject, such as the UTC hour number when
an active condition is sampled. Keep quiet observations stable. The first
`on_diff` poll sets the baseline silently. A condition already present at
startup becomes eligible on a later observed change such as the next cooldown
slot. Keep each active projection visible for a poll. A malformed or
unavailable projection fails the watch.

## Roll epochs with systemd

Use a dedicated one-shot service on the operator's Linux host and a timer to
admit the next epoch after the previous run finishes. Each epoch takes a
baseline, polls every 20 minutes, handles at most four changes and is capped at
24 hours. A terminal `monitor_exhausted` cancellation marks normal rollover.
For a regular epoch, use `max_polls = 71`. A service restart resumes
the existing run. Check the run's durable status and wait for or resume a live
run before starting a new epoch. Ensure the timer and service share one
single-flight admission boundary.

Reuse the same private guardian Store, tenant and signed `org_ns` across epochs.
Entity memory records the last admitted cooldown slot and post-merge state per
fingerprint. Resolution updates memory without a subrun. A later regression can
produce another handoff. Use a distinct signed namespace for each monitored
repository. Keep the historical Stores outside the observer's mounts.
