# Stage 5B grant-expiry recovery evidence

The 5B19 verdict on `41c34a840f18` remains `changes_requested`. Its pre-deadline
repair and signed fixture are the baseline for the grant-expiry follow-up.
[Issue #1389, comment 7705274841][5b19].

## 5B19 supplemental recovery regression on `41c34a840f18`

The controller ran the same signed `grant_suspend` fixture on task-605 in a private build.
For the first command, only `crates/afl-engine/src/storage/grant.rs` came from `ea824a8adfb2`.
The second command used the exact 5B19 source. The original sealed tree stayed unchanged.
These are independent historical results. [Issue #1389, comment 7707360709][paired].

1. First command

   ```sh
   cargo test --locked --offline --jobs 2 -p afl-engine --test grant_suspend -- --exact --test-threads=1 spent_initiation_probe_refuses_unlaunched_suspend_wait
   ```

   Selected 1. Passed 0, failed 1, ignored 0, skipped 0, filtered 21. Test time 0.54 s,
   command time 32.8458 s, exit 101. Recovery returned a suspended wait and the observed
   counts were `[3, 3, 4, 1]` against expected `[2, 2, 2, 1]`.

2. Second command

   ```sh
   cargo test --locked --offline --jobs 2 -p afl-engine --test grant_suspend -- --exact --test-threads=1 spent_initiation_probe_refuses_unlaunched_suspend_wait suspend_probe_errors_and_interruptions_share_allowance_across_phases uncertain_initiation_with_zero_retries_preserves_timeout_probe timeout_reconciliation_can_retry_with_unused_initiation_capacity
   ```

   Selected 4. Passed 4, failed 0, ignored 0, skipped 0, filtered 18. Test time 1.90 s,
   command time 10.5004 s, exit 0.

The paired results cover the endorsement-backed pre-deadline case and three retained
allowance cases. The grant-backed fixture below exercises expiry.

## Signed grant-backed recovery

The follow-up signs a decision bound to grant issuance, then uses that grant for a
tag wait in a disposable SQLite Store with a fixture adapter. Expiry occurs before the
wait deadline. The compiler permits a grant-backed tag but gives it zero reconciliation
allowance. The test seeds the contradictory probe accounting in the persisted wait
after the real runtime reserves the call. The historical endorsement-backed fixture
records its probe through the runtime.

- `grant_backed_wait_refuses_spent_probe_without_launch_across_expiry` reopens recovery
  three times on each side of expiry. It checks the wait row, effect, launch flag, attempt
  counters and grant charge along with adapter dispatch, preparation, polling, probe
  and hook counts.
- `grant_backed_wait_refuses_mismatched_identity_at_expiry` tampers with the gateway token
  while leaving the underlying reservation and probe accounting intact.
- `grant_backed_wait_times_out_and_replays_valid_expiry` interrupts before launch, then
  verifies that expiry records a timeout and the hook runs once across repeated recovery.

```sh
cargo nextest run --workspace --locked --offline --profile ci --build-jobs 2 --test-threads 1 --test grant_suspend -E 'binary_id(afl-engine::grant_suspend) & test(/^grant_backed_wait_/)'
```

The initial build exited 101 after 123.050 s before any tests ran. The next invocation
selected 3, passed 0, failed 3, ignored 0 and skipped 22. The run took 0.018 s and the
command took 5.935 s, exit 100. The compiler refused the initial grant-backed merge
fixture because merge requires an exact decision endorsement. The tag fixture above
uses the existing grant authority rules.

The direct tag run selected 3, passed 0, failed 3, ignored 0 and skipped 22. The run
took 0.063 s and the command took 87.357 s, including a build-lock wait, exit 100.
Store admission returned `NotPrivate` before grant issuance because the Worker
sandbox's synthetic root was owned by UID 65534. The following run used a nested user
and mount namespace with an owned root and disposable scratch inside the same Worker
sandbox. A launch that also requested a new network namespace exited 1 in 0.001 s
before any tests ran because the outer sandbox denied its loopback setup. The successful
command reused the outer sandbox's network restrictions and ran Cargo offline.

```sh
export PATH=/home/lab/.cargo/bin:/home/lab/.local/bin:$PATH
export RUSTUP_HOME=/home/lab/.rustup CARGO_HOME=/home/lab/.cargo TMPDIR=/scratch
bwrap --unshare-user --uid 0 --gid 0 \
  --ro-bind /usr /usr --ro-bind /etc /etc --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
  --dev /dev --proc /proc --tmpfs /tmp --tmpfs /scratch \
  --ro-bind /home/lab /home/lab --bind "$PWD" "$PWD" --chdir "$PWD" \
  /home/lab/.cargo/bin/cargo nextest run --workspace --locked --offline --profile ci \
  --build-jobs 2 --test-threads 1 --test grant_suspend \
  -E 'binary_id(afl-engine::grant_suspend) & test(/^grant_backed_wait_/)'
```

Selected 3. Passed 3, failed 0, ignored 0, skipped 22. Nextest reported 0.299 s for the
run. Command time was 0.589 s, exit 0.

| Test | Elapsed |
| --- | ---: |
| `grant_backed_wait_refuses_mismatched_identity_at_expiry` | 0.083 s |
| `grant_backed_wait_refuses_spent_probe_without_launch_across_expiry` | 0.124 s |
| `grant_backed_wait_times_out_and_replays_valid_expiry` | 0.092 s |

## 5B22 follow-up on `e4b54428cba1`

The reported 5B22 verdict remains `changes_requested` despite both reviewers, the
kernel check and Markdown passing. [Issue #1389, comment 7711754972][5b22].

The Task identifies its input as Snapshot
`sha256:13570d3ca2cfc48fd248375652bd99f5f5f88ab37116d322cf885723ce9539c3`.
The sandbox lacks Git metadata. The input SHA-256 for `storage/grant.rs` was
`18b6705c0dd982d5db02d8e26a246dc26c4eec9e2b050ac82a6822fcc3592599`.
For `reducer/grant.rs` it was
`df8c80fb3614d4a705787edf93054dfde23e4bb98fb93eb7ec2b9b3f41d0735e`.

The signed fixture still interrupts before launch. The new refusal tests independently
seed a zero-probe `Suspended` row and delete the charge from an `Initiating` row. Each
reopens the Store twice at exact grant expiry and once at one millisecond before expiry
on a fresh signed Store. Recovery must preserve every row in the checkpoint, effect,
attempt, wait and grant ledger tables. The run clock still records observations according
to its normal admission rules. The adapter must stay at one dispatch, one preparation,
one poll and zero probes, with no timeout notification.

The pre-reservation control interrupts before the charge insert. It checks that two
expiry recoveries charge zero sends, create no tag effect or wait, and deliver one
timeout notification. The earlier charged timeout and claimed-effect recovery controls
exercise their existing paths.

Formatting ran before the baseline test. The baseline binary used the new tests and
unchanged production code. The bounded command ran in the same owned-root namespace described
above, with the checkout's own Cargo target and disposable scratch.

```sh
cargo nextest run --workspace --locked --offline --profile ci \
  --build-jobs 2 --test-threads 1 --test grant_suspend \
  -E 'binary_id(afl-engine::grant_suspend) & (test(/^grant_backed_wait_/) | test(/^grant_expiry_refuses_charge_only_and_reserved_replay_but_reconciles_a_claim$/))'
```

The baseline run `c7c52f85-3b97-4355-8a26-a952758279fd` built in 3m 36s.
Nextest ran seven tests in 1.418 s. Five passed, two failed and 21 were skipped.
The command exited 100. The counts below are cumulative dispatches, preparations,
polls and reconciliation probes.

| Baseline recovery | Result | Adapter counts | Timeout notifications | Journal changed |
| --- | --- | --- | --- | --- |
| Either corruption, both expiry attempts | `Escalated("grant_expired")` | `[2, 1, 1, 0]` | 1 | Yes |
| Zero-probe unlaunched wait, before expiry | `Suspended` | `[1, 1, 2, 0]` | 0 | No |
| Missing charge, before expiry | `Suspended` | `[2, 2, 3, 0]` | 0 | Yes |

The repair checks the recorded launch independently of the probe counts. For an
existing wait, the writer transaction checks the exact charge and wait identities
before it can record expiry. If expiry is first observed at launch, the timeout
transaction reads the current wait, effect, charge and deadline before changing
state. Only successful expiry reaches the timeout hook.

After the repair, `cargo fmt --all` and `cargo clippy --workspace --all-targets -- -D warnings`
passed. Repeating the seven-test command produced run
`186a0320-dd85-45fa-87fe-2d7e16152b3e`. All seven passed in 1.048 s, with 21 skipped
and exit 0. The two refusal tests observed the expected conflict or missing-charge
error on every attempt, the original adapter counts, zero timeout notifications
and identical journal rows.

The following supplemental selection ran in 0.514 s and exited 0. All three
passed and 25 were skipped. These tests cover direct ledger accounting, launched
wait recovery and refusal of an unlaunched spent probe outside grant expiry.

```sh
cargo nextest run --workspace --locked --offline --profile ci \
  --build-jobs 2 --test-threads 1 --test grant_suspend \
  -E 'binary_id(afl-engine::grant_suspend) & test(/^(grant_ledger_enforces_max_sends_idempotent_retry_and_expiry|suspend_wait_crash_recovery_initiating_suspended_and_timeout|spent_initiation_probe_refuses_unlaunched_suspend_wait)$/)'
```

## Direct charge retry follow-up on `32df193e8a38`

The 5B23 goal evaluation remains `changes_requested`. Both reviewers and the kernel and
Markdown checks passed. The evaluator identified one remaining storage path. A direct
`Store::charge_grant` retry could recreate a missing charge for an existing wait while there
was available capacity. At exact expiry it returned ordinary `GrantExpired`.
[Issue #1389, comment 7713409184][5b23].

The Task identifies the input as Snapshot
`sha256:fa6423778bdaf623e661b5401bf7c0d77618223dd1fd5d91e8da0c6c63e8f012`.
The Worker tree lacks Git metadata. Its input SHA-256 for `storage/grant.rs` was
`4e4404d5d65ff433e88916e945768f2e69552a9e3863e0d7f811702790728222`, and for
`reducer/grant.rs` it was `66fa89a29a69f78bf391702281ff8312027b9ae7a685926181fdef988157a969`.
The original `tests/grant_suspend.rs` was
`c93dd72e33aa615271e5abf58e0bc4a0c54ac256fea39936209f6542542c9374`. After adding and
formatting the regression, that file was
`8dda2c1ec4b5879aee03dd767cfc3fc76e16d2446349b253e423a502e966498f` for the paired runs.

The signed tag fixture verifies direct replay at one millisecond before expiry and ordinary
`GrantExpired` at exact expiry with the valid charge present. It then removes the matching
ledger row from each fresh signed Store, leaving one send available, and makes two direct
attempts per Store. It checks the typed result, grant usage, adapter and hook counts, the
checkpoint, effect, attempt, wait and ledger rows, and SQLite's database-wide data version
across Store reopens. The focused selection also exercises first charge without a wait,
launched reconciliation, the five existing signed reducer regressions and expiry before
reservation. The valid reducer timeout control checks exact-once hook delivery.

Run from the checkout root with the pinned toolchain and the checkout's own target directory.
The nested namespace gives SQLite Store admission an owned root. It inherits the outer
sandbox's network restrictions and uses disposable scratch.

```sh
export PATH=/home/lab/.cargo/bin:/home/lab/.local/bin:$PATH
export RUSTUP_HOME=/home/lab/.rustup CARGO_HOME=/home/lab/.cargo TMPDIR=/scratch
TIMEFORMAT='elapsed=%3R s'
time bwrap --unshare-user --uid 0 --gid 0 \
  --ro-bind /usr /usr --ro-bind /etc /etc --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
  --dev /dev --proc /proc --tmpfs /tmp --tmpfs /scratch \
  --ro-bind /home/lab /home/lab --bind "$PWD" "$PWD" --chdir "$PWD" \
  /home/lab/.cargo/bin/cargo nextest run --workspace --locked --offline --profile ci \
  --build-jobs 2 --test-threads 1 --test grant_suspend \
  -E 'binary_id(afl-engine::grant_suspend) & test(/^(grant_backed_wait_.*|grant_expiry_refuses_charge_only_and_reserved_replay_but_reconciles_a_claim|grant_ledger_enforces_max_sends_idempotent_retry_and_expiry|suspend_wait_crash_recovery_initiating_suspended_and_timeout|spent_initiation_probe_refuses_unlaunched_suspend_wait)$/)'
```

1. The baseline compiled the formatted regression with unchanged production code. Nextest run
   `c35f2226-6ab4-4769-b21f-b4bc1b1c8557` started at 20:52:29 UTC on 2026-12-14.
   It selected 11 tests and finished in 1.274 s with 10 passed, 1 failed, 0 ignored and
   18 filtered out (shown as skipped by nextest). Command time was 205.340 s, exit 100.
   The new test took 0.147 s and reported all four direct attempts.

   | Expiry offset | Attempt | Direct result | Used sends before and after | Journal and data version changed |
   | --- | ---: | --- | --- | --- |
   | −1 ms | 1 | `Charged` | 0 → 1 | Yes |
   | −1 ms | 2 | `Replayed` | 1 → 1 | Yes, the first attempt's write persisted |
   | 0 ms | 1 | `GrantExpired` | 0 → 0 | No |
   | 0 ms | 2 | `GrantExpired` | 0 → 0 | No |

   Both Stores retained adapter counts `[1, 1, 1, 0]` and recorded zero hooks.

2. The repair checks for the direct call's existing wait in the same writer transaction as
   the grant charge lookup. A missing charge for that wait returns `Missing("grant charge")`
   before the expiry and capacity decisions. The repaired `storage/grant.rs` SHA-256 is
   `a3fb4c0dd704d388c32cc2bc2aedbb2edb1526aad4b437e9a576504a4ee76ea5`.
   On that source, `cargo fmt --all` took 7.935 s and exited 0, then
   `CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true cargo clippy --workspace --all-targets -- -D warnings`
   took 206.702 s and exited 0. While Clippy ran, `python3 -I scripts/test-changelog-notes.py`
   passed all 13 tests in 1.017 s with no failures or skips (1.103 s command time, exit 0).
   `python3 -I scripts/changelog-notes.py --check` then took 0.065 s and exited 0.

3. The same nextest command and regression ran on the repaired source at 20:59:55 UTC on
   2026-12-14. Run `f3530e94-bb38-4de6-9cae-da244c359f1c` selected 11 tests and finished
   in 1.263 s with 11 passed, 0 failed, 0 ignored and 18 filtered out (shown as skipped by
   nextest). Command time was 4.086 s, exit 0. The direct regression took 0.153 s. All four
   attempts returned `Missing("grant charge")`, with zero sends used, zero hooks and identical
   adapter counts, journal rows and database-wide data version across reopens. The other ten
   selected controls passed on both sources.

[5b19]: https://github.com/PakhomovAlexander/afactory/issues/1389#issuecomment-7705274841
[paired]: https://github.com/PakhomovAlexander/afactory/issues/1389#issuecomment-7707360709
[5b22]: https://github.com/PakhomovAlexander/afactory/issues/1389#issuecomment-7711754972
[5b23]: https://github.com/PakhomovAlexander/afactory/issues/1389#issuecomment-7713409184
