# Issue sync reference extension

The manifest selects the worker executable and both operations' input and output schemas.
The directory's `.gitattributes` pins the manifest and four schemas to LF on checkout. Bundle
export and aggregate verification use those exact bytes for every target.

Build the worker and its host with `cargo build --locked -p af-connector --bins --target TARGET`.
Create a target-specific offline bundle with
`python3 -I scripts/issue-sync-ref.py export TARGET target/TARGET/debug bundle.zip`.
Install it with `python3 -I scripts/issue-sync-ref.py import TARGET bundle.zip EXPECTED_DIGEST DIR`,
using the trusted bundle SHA-256 with its `sha256:` prefix and a new private directory.

Pass the absolute installed entrypoint and `--state-dir ABSOLUTE_DIR` to `issue-sync-ref-host`.
Create a private, local directory for each tenant or independent issue scope. Use the same directory
across exchanges within that scope and restrict it to the host's account. On Unix the host requires
ownership and rejects group or other permission bits. On Windows provision the directory with a
private ACL for the host account. Keep the directory and its SQLite database together.

The host starts one confined worker through `af-extension` for each batch of length-prefixed
`afl-ext/rpc@1` JSON-RPC requests. The exchange enforces a 1 MiB limit in each direction,
separate limits on the two private context frames, and a 20-second worker timeout. The host admits
`fetch_status` as read-only. Status-only batches use a read-only snapshot of the committed database.
The `external_id` input also accepts `issue-key:<issue_key>` for a lookup bound to the exact
key supplied to `sync_issue`. The host stores those keys in version 2 of the database and refuses
earlier database versions.
A fresh scope returns the unknown status at revision zero and stays empty. Invalid existing
databases fail the exchange. Both read and write batches require the SQLite rollback-journal
format for an existing database. The host checks the header before opening the file. SQLite's
file layer refuses WAL access if the mode changes before SQLite locks the database, so the host
does not create WAL sidecars. The write transaction holds SQLite's rollback-journal lock
through commit. Pass `--approve-sync` immediately after the worker path to admit
`sync_issue`. This mutation requires a nonempty idempotency key. In the selected scope the
same key and arguments replay the original result, even after later changes to the issue.
Different arguments under the same key fail the exchange. A new mutation also fails the exchange
if the resulting `fetch_status` result, including its revision and JSON escaping, exceeds 65,536
bytes when serialized as JSON. A rejected batch leaves prior issue revisions and key bindings
intact, including when a preceding mutation in the same batch had been staged.

The host gives the worker only the relevant state through its stdin pipe. The confinement profile
grants the worker no access to the state directory. The host checks the worker replies against the
admitted requests, declared schemas and read-only reconciliation results. It commits the issue
revisions and their key bindings together before releasing any replies. A failed launch or invalid
worker reply rolls back the staged changes. If a reply is lost after commit, another approved
exchange using the same scope, key and arguments can reconcile and return the committed result.
If a matching lookup confirms absence after a worker rejection, the host returns the original
JSON-RPC error. The refused mutation leaves the key available for retry, and any later status read
in the batch observes the last successful revision.
For a fresh scope, the host stages the schema, revisions and keys in memory. It publishes the
complete database only after validating an exchange that adds a revision. A competing first write
that loses publication can retry against the committed database.
The reference keeps committed revisions and keys indefinitely in that scope, exceeding the
manifest's 86,400,000 ms minimum. Retain the scope and its database to preserve that guarantee.

On Windows the host operator supplies the absolute path of the separately built launcher in
`AF_WIN_CONFINEMENT_HELPER`. The
[native CI workflow](../../../../../../.github/workflows/afl-native-reference.yml) builds this
launcher with MSVC. On Windows the host supervises the launcher over anonymous pipes using the
same 20-second exchange deadline and retains a bounded stderr prefix. Unix workers keep their
existing process-group supervision. The launcher requires permission to provision an AppContainer
and install Windows Filtering Platform rules. It applies the rules before resuming the worker
in a kill-on-close JobObject. A requested mapping is inherited with read-only access. Linux
uses Bubblewrap and macOS uses Seatbelt. On Ubuntu runners with restricted user namespaces, CI
loads the distribution's Bubblewrap AppArmor profile before the native test.

On cancellation or timeout, the host can terminate the launcher. Its separate resource owner
observes the inherited launcher process handle, closes the JobObject, and removes its own
AppContainer profile and private staging image. On the designated Windows host, build the helper
with the existing MSVC command, set `AF_WIN_CONFINEMENT_HELPER` to its absolute path, and run
`python -I crates/af-extension/native/test-windows-confinement.py`. The regression checks normal
exit, forced termination after profile creation, directory creation and image copy, and termination
with a live confined worker. It also checks that cleanup leaves a concurrent run's image in place.
Then run the existing installed Windows qualification to verify RPC and confinement on the same
revision.

The macOS worker's Seatbelt profile permits the read-only `hw.pagesize_compat` query that Rust
uses to set up its stack guard page. The launcher regression test compares the native page size
inside and outside the profile and checks that the unrelated `kern.argmax` read is denied.
The Apple Silicon CI leg selects that single test by its exact name and records its command,
exit, test counts and sysctl observations with the target, revision and bundle digest. Qualification
requires that proof alongside the installed RPC and network results.

The native CI matrix checks both operations, replay, and network denial from the installed
artifact. It starts separate host exchanges to check persisted status, changed-argument refusal,
scope isolation, and reconciliation after a deliberately lost reply. The Windows leg also verifies native raw socket denial, a read-only mapping and
termination on JobObject close. CI persists command exits, the bundle, the worker and manifest
digests, and the originating revision for each target. The
[native receipt v2 schema](reference-native-receipt-v2.json) covers the restart commands, including
the conflict refusal and the deliberately lost reply. Aggregation checks command exits and
replays the restart transcripts against their expected replies and recorded digests.
The same matrix runs the reference host and worker in separate exchanges to verify readback at
the exact serialized limit, rejection one byte over, and replay and corrected retry. It also
puts the committed fixture in WAL mode, checks that an approved sync leaves the database and
sidecars untouched, and restores rollback-journal mode to verify same-key retry and replay.
The cross-OS report requires qualifying
receipts for all four targets from the same revision, with their matching bundles. Rust callers
replaying a report supply the trusted package, manifest digest, declared platforms and locked
target-to-artifact digests to the verifier before using the recorded eligibility. Report
construction and replay require each platform result to name a nonempty confinement mode.

Run `aggregate` with `--manifest` pointing to the approved manifest and its adjacent operation
schemas, `--lock` pointing to the independently approved `afl-lock/1`, and `--verifier` pointing to
the built `issue-sync-ref-verify` executable. The reference package entry in the lock must bind
`afl-ext.toml` as an artifact and list exactly the four native targets with their worker digests.
CI reads the independently approved lock JSON from the repository variable
`AFL_REFERENCE_APPROVED_LOCK`. Missing approval prevents report publication. Aggregation removes
an earlier report at the requested path before checking receipts and atomically publishes a
replacement after the Rust verifier accepts it.

For a failed matrix job, inspect the named target job and its `stage5e-<target>` bundle, receipt,
and command evidence from that revision. The aggregate names missing targets, counts unexpected
target artifacts, and identifies per-target bundle, locked worker, receipt field, restart,
RPC/network, and confinement mismatches. A failure in the approval check points to the approved
lock or reference manifest. Review those inputs separately from the native evidence.

For an intentional reference change, the approving maintainer reviews the exact source revision
and the proposed `afl-lock/1` closure through the existing lock approval process. Verify the
reference package selector, the manifest digest, and the worker digests and native evidence for
Linux GNU, Linux musl, Apple Silicon, and Windows MSVC. Check any digest drift against the reviewed
source and build inputs before approving. The maintainer updates `AFL_REFERENCE_APPROVED_LOCK`
through repository settings only after that review, then reruns qualification for the same revision
and confirms the report was produced. CI and release tooling leave the approval variable intact.

The functional catalog runs `scripts/test-issue-sync-ref.py` with fixture binaries and receipts.
The [Stage 5E focused evidence](../../../STAGE-5E-FOCUSED-EVIDENCE.md) records local coverage.
Native qualification comes from the installed bundle runs in the CI matrix.
