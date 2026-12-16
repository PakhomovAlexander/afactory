# Stage 7A preflight validation for #1375

Worker validation on 2026-12-12 with the pinned Rust 1.88.0 toolchain and nextest's `ci` profile.

## Inventory

`python3 -I scripts/contract-inventory.py` exited 0.

```text
contract inventory: 854 schemas, 35 families; ownership and references valid
inventory warm/build-independent wall: 1.434s
```

`python3 -I scripts/test-contract-inventory.py` exited 0 with all nine tests passing.

```text
.........
----------------------------------------------------------------------
Ran 9 tests in 2.462s

OK
```

`cargo nextest run --workspace --locked --profile ci -E 'binary_id(af-runner::contract_inventory)'`
exited 0.

```text
Starting 3 tests across 1 binary (82 binaries skipped)
Summary [   1.634s] 3 tests run: 3 passed, 0 skipped
```

## Coordinator and receipt codec

```sh
cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::cluster_etcd_v2) & not test(/^(http_etcd_v3_backend_|http_etcd_mvcc_status_|real_etcd_)/)'
```

The command exited 0. The six excluded cases require sockets or a real Etcd process.

```text
Starting 58 tests across 1 binary (6 tests and 82 binaries skipped)
Summary [   0.967s] 58 tests run: 58 passed, 6 skipped
```

`maximum_admitted_sub_receipts_commit_and_decode_without_loss` and
`http_etcd_guard_and_bitmap_chunks_work_with_large_live_keyspace` passed. Both used the
production batch constructor, encoder, coordinator and decoder to commit 256 distinct
128-byte shard IDs with three-byte error codes. They checked the persisted receipt against
the schema, compacted it, decoded the content-addressed payload, and compared it with the
original data. An over-allowance entry was refused with the receipt absent and the original
fence still valid. The second test used the HTTP codec with an in-memory transport.
`http_receipt_key_pages_stay_at_one_revision_during_concurrent_changes` passed with three
pages over more than 512 KiB of underlying values through the same kind of transport.

## Receipt admission repair

The Task identifies `afl-v016-7a-codex-repair-21` as the prior candidate, at commit
`3206befb6ad00b115ac4ea71e0bad93e093d8fa4`. Its kernel and Markdown checks passed. Bugs and
correctness requested changes, and evaluation failed. The Worker received a source tree
without Git metadata, so the commit and tree identities could not be checked independently.

The previous oversized receipt assertion exercised rejection at commit. The new producer
regression declares both a three-byte and a four-byte code with 256 distinct 128-byte shard
IDs. Initialization refuses the configuration before providing the work handle, and the slot,
fence, Etcd revision and receipt progress remain at the before-admission values. With only
the three-byte code declared, the producer commits all 256 outcomes, recovers the receipt
window under a successor owner, compacts it and decodes the exact shard data from both the
embedded receipt and CAS. The smaller and final partial cases exercise healthy outcomes
and the four-byte quarantine code, and check that row-count overflow is still rejected.

The focused Worker command exited 0. It selected 60 tests and excluded six cases that
require sockets or a real Etcd process.

```sh
cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::cluster_etcd_v2) & not test(/^(http_etcd_v3_backend_|http_etcd_mvcc_status_|real_etcd_)/)'
```

```text
Starting 60 tests across 1 binary (6 tests and 82 binaries skipped)
PASS [   0.061s] (30/60) afl-engine::cluster_etcd_v2 maximum_admitted_sub_receipts_commit_and_decode_without_loss
PASS [   0.483s] (34/60) afl-engine::cluster_etcd_v2 http_etcd_guard_and_bitmap_chunks_work_with_large_live_keyspace
PASS [   0.009s] (39/60) afl-engine::cluster_etcd_v2 producer_rejects_four_byte_code_before_batch_admission
PASS [   0.036s] (43/60) afl-engine::cluster_etcd_v2 producer_admits_smaller_and_final_partial_batches_with_four_byte_code
Summary [   0.881s] 60 tests run: 60 passed, 6 skipped
```

The candidate's normal kernel gate, separate bugs and correctness reviews, and evaluation
are pending. The Worker evidence uses in-memory Etcd and an in-memory HTTP transport.

## Receipt contract replay and recovery

The Task identifies `afl-v016-7a-codex-repair-22` as the starting candidate at commit
`a61648071c148e7c12f86b66efbbeaa9678e08c8`, tree
`450e43571d6fba66d0c81ce54b7e1d82ea48552d`. Its kernel and Markdown checks passed.
Bugs and correctness requested changes, and evaluation failed. This Worker received an
empty `.git` directory, so it could not verify the requested commit or tree. The local
`.af/rules.md` SHA-256 was `3cc330f9d4ffc75bcbcb799bcd6465e7ee136692dd1d1f83af2794bc8a877a3e`,
which differs from the digest in the request.

The direct coordinator initializes only from a complete ordered inventory and code
vocabulary. It rejects a 256-shard inventory with 128-byte IDs and a permitted four-byte
code before creating the window or changing the fence, receipt count, or Etcd revision.
The three-byte case commits one receipt for all 256 shards and recovers under a successor epoch, with
exact equality through the embedded and CAS decoders. Smaller widths and the final
partial batch preserve healthy outcomes, four-byte codes that fit, and row overflow checks.

The lost-reply regression reads the durable claim, refuses substitutions in the shard
inventory, code domain, or derived allowance, and retries the exact contract from the
original fence without another transaction. Direct submission checks reject missing
DLQ codes, undeclared codes, and a mismatched shard ID. The partial-recovery regression
recreates the coordinator and producer with a compacted prefix, a still-live receipt,
and an unfinished final batch. The successor reads the existing window, refuses stale
and substituted producers, exposes only the missing work, and decodes the committed
Merkle result. A repeated completion returns the stored result without a revision change.

`python3 -I scripts/contract-inventory.py` exited 0 with 855 schemas in 35 families.
`python3 -I scripts/test-contract-inventory.py` exited 0 with all nine tests passing.

Six socket-dependent tests were excluded after an IPv4 socket probe returned
`PermissionError: [Errno 1] Operation not permitted`. The evidence covers in-memory
Etcd and the HTTP codec with an in-memory transport. The post-seal kernel gate,
independent bugs and correctness reviews, and evaluator have no receipts in this Worker.

`cargo fmt --all` and `cargo clippy --workspace --all-targets -- -D warnings` exited 0.

The focused nextest command exited 0 at 09:58:56 UTC on 2026-12-12.

```sh
cargo nextest run --workspace --locked --profile ci --test cluster_etcd_v2 --test contract_inventory \
  -E '(binary_id(afl-engine::cluster_etcd_v2) & not test(/^(http_etcd_v3_backend_|http_etcd_mvcc_status_|real_etcd_)/)) | binary_id(af-runner::contract_inventory)'
```

```text
Starting 65 tests across 2 binaries (6 tests skipped)
PASS [   0.012s] ( 5/65) afl-engine::cluster_etcd_v2 batch_admission_retry_requires_exact_inventory_and_code_domain
PASS [   0.008s] (24/65) afl-engine::cluster_etcd_v2 fresh_batch_producer_recovers_completed_prefix_and_finishes_partial_batch
PASS [   0.056s] (35/65) afl-engine::cluster_etcd_v2 maximum_admitted_sub_receipts_commit_and_decode_without_loss
PASS [   0.497s] (36/65) afl-engine::cluster_etcd_v2 http_etcd_guard_and_bitmap_chunks_work_with_large_live_keyspace
PASS [   0.040s] (43/65) afl-engine::cluster_etcd_v2 producer_admits_smaller_and_final_partial_batches_with_four_byte_code
PASS [   0.012s] (44/65) afl-engine::cluster_etcd_v2 producer_rejects_four_byte_code_before_batch_admission
Summary [   1.977s] 65 tests run: 65 passed, 6 skipped
```

## Ordinary aggregate and stored receipt validation

The Task identifies `afl-v016-7a-codex-repair-23` at commit
`de576027318683206c18c1091b8c1d481b1f8e4e`, tree
`823b1551b3cd586e481d62b2c7bdf4a48897a1b3`, and snapshot
`sha256:8ac2d4232b8a3e5c0333acdc6d7a47ffb6fb58d22acbdda852556a6a9031a7c7`.
The reported verdicts were kernel passed, Markdown passed, bugs clear,
correctness one major, and evaluator failed. The Worker received an empty `.git`
directory and could not verify those source identities independently. The observed
`.af/rules.md` SHA-256 was
`3cc330f9d4ffc75bcbcb799bcd6465e7ee136692dd1d1f83af2794bc8a877a3e`,
while the request listed
`ae28e2fbe6fd1de3a613aec6d83d75f87505daeed773a1bf29c5fb76aa4f7b65`.
This capture discrepancy is available to the supervising developer for the Project backlog
as `afl-7a23-source-capture-20261212`.

The earlier candidate's correctness review first identified a foreign ordinary aggregate
accepted when submitted with the admitted producer. The earlier recovery and compaction
paths also accepted live bytes without validating their admitted content. This Worker did
not rerun the earlier candidate. The first local validation failure was contract inventory
drift after versioning the two schemas. It listed both new schemas as missing and both
old schema entries as orphaned. The revised ownership fragment fixed that failure.

The aggregate regression produces matching healthy outcomes under two valid inventories.
Each aggregate is valid for its producing inventory. Submitting the foreign aggregate
with the admitted producer fails before any Etcd mutation. A digest copied into serialized
receipt bytes cannot make those bytes submit-ready. The genuine aggregate commits, the
same pre-timeout fence reconciles the lost reply, and a different aggregate conflicts.

The stored-content regression substitutes canonical bytes at the expected receipt key
with a fresh create revision. It changes one shard ID, one error code, or the aggregate's
origin while preserving range, index, epoch, generation and values. It also supplies
valid foreign CAS payload bytes at the genuine payload key. Direct compaction, duplicate
reconciliation, and fresh recovery refuse the corrupt state. The assertions compare
the entire keyspace and revision before and after each attempt. A separate regression
injects a concurrent replacement outside the active compaction slice as compaction or
takeover attempts to commit. Only the injected mutation survives.

A fresh successor resumes a compacted prefix with one live receipt, refuses the stale
owner and substituted producer, then commits and replays a healthy final partial batch.
The final Merkle leaves and decoded sub-receipts match the submitted results. The
maximum-width regression still commits and decodes 256 distinct 128-byte shard IDs
with a three-byte code through the producer, takeover and CAS. The four-byte case
fails admission before dispatch. Smaller batches retain four-byte coverage, and
the coordinator tests retain row-overflow and request-size checks.

Worker validation used Rust 1.88.0 and nextest's `ci` profile.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
python3 -I scripts/contract-inventory.py
python3 -I scripts/test-contract-inventory.py
python3 -I scripts/changelog-notes.py --check
cargo nextest run --workspace --locked --profile ci --test cluster_etcd_v2 --test contract_inventory \
  -E '(binary_id(afl-engine::cluster_etcd_v2) & not test(/^(http_etcd_v3_backend_|http_etcd_mvcc_status_|real_etcd_)/)) | binary_id(af-runner::contract_inventory)'
npx --yes markdownlint-cli2@0.22.1 changelog.d/afl-cluster-receipt-evidence.md \
  docs/design/afl-v1/DESIGN.md docs/design/afl-v1/IMPLEMENTATION-PLAN.md \
  docs/design/afl-v1/LANGUAGE-SPEC.md docs/design/afl-v1/stage-7a-preflight-validation.md
```

The inventory passed with 855 schemas in 35 families, and all 9 inventory script tests
passed. The focused run before the Markdown check selected 67 tests in two binaries.
All 67 passed. Six socket-dependent cases were excluded after a loopback socket probe
returned `PermissionError(1, 'Operation not permitted')`. The selection includes
the in-memory HTTP transport tests. The post-seal kernel gate, bugs review, correctness
review, and evaluator are separate from this Worker evidence.

## HTTP transaction receipt guards

The native AF report for `afl-v016-7a-codex-repair-24` records passed kernel and Markdown
checks. Its separate bugs and correctness reviewers each reported one major finding, and
the evaluator failed. The report and findings SHA-256 digests match the captured
continuation record.

- Report `551a017032978e7a122aed30df0bbc3cb6cc8f6743a33fc0d023130002840649`
- Findings `560a3ce554957322614945697c37ed0ab09dc126b39b8cf13672cbe62e14b3a6`

The continuation record names candidate commit `a0d7311b308b5984c2fbbf7414999464bae281c8`,
tree `d3e0ec97960cbda4de0c78314e1649cac6d6c77b`, and parent review snapshot
`sha256:4affa5fd07c7bd82b4f9d7e0e933d503bfbef7dcf8c6f577009f4e9a30f39860`.
The commit resolves to that tree in the supervising checkout. The delivered Worker
snapshot is `sha256:c5db24ad6f1c1c890ed5e580f597c5e42699009a48bc704dc05cadf18618986b`.
The Worker and candidate commit agree on the observed `.af/rules.md` hash recorded above.
The digest given in the request differs.

The first local regression run used only the three new HTTP deletion cases against the
original coordinator.

```sh
cargo nextest run --workspace --locked --profile ci --test cluster_etcd_v2 \
  -E 'binary_id(afl-engine::cluster_etcd_v2) & test(/^http_receipt_deletion_/)'
```

It exited 100 with 0 of 3 passing and 70 skipped. The first reported failure was takeover, which returned success after the external writer
deleted the validated receipt. Direct
compaction and receipt commit also returned success.

The HTTP transport test injects a deletion after the final revision check and immediately
before Etcd evaluates the transaction. With the fix, recovery, direct compaction, and
receipt commit reject the race. The compaction test deletes index 2 while the selected
slice ends before index 1. A separate case deletes the existing sub-receipt CAS entry for
index 2. Each test compares the keyspace and revision against the state with only the
injected deletion. The large-window test processes all 140 entries in bounded waves,
exercises backpressure at the 57-receipt HTTP limit, fills the reserved credit with the
missing cursor batch, and verifies successor takeover, compaction and final counts. The 128-operation limit remains
in force. Etcd applies that limit to nested transaction branches as well.
[Etcd transaction request validation](https://github.com/etcd-io/etcd/blob/v3.5.17/server/etcdserver/api/v3rpc/key.go#L132-L157).

Worker validation used Rust 1.88.0.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
python3 -I scripts/contract-inventory.py
python3 -I scripts/test-contract-inventory.py
python3 -I scripts/changelog-notes.py --check
cargo nextest run --workspace --locked --profile ci --test cluster_etcd_v2 --test contract_inventory \
  -E '(binary_id(afl-engine::cluster_etcd_v2) & not test(/^(http_etcd_v3_backend_|http_etcd_mvcc_status_|real_etcd_)/)) | binary_id(af-runner::contract_inventory)'
npx --yes markdownlint-cli2@0.22.1 changelog.d/afl-cluster-receipt-evidence.md \
  docs/design/afl-v1/IMPLEMENTATION-PLAN.md docs/design/afl-v1/LANGUAGE-SPEC.md \
  docs/design/afl-v1/stage-7a-preflight-validation.md
```

The focused selection passed all 71 tests across two binaries, including the
four deletion cases. Formatting and Clippy passed. The schema inventory passed with
855 schemas across 35 families, all nine inventory script tests passed, and the change note
check passed. The loopback socket probe returned `PermissionError(1, 'Operation not
permitted')`, so the focused filter excludes the six socket-dependent tests. The successor
kernel gate, independent bugs review, correctness review, and evaluator run after the kernel
seals the candidate. The stage's global MVCC headroom and stopped-owner and checkpoint
blockers remain open.

## Dispatch credits and completion admission

The continuation uses the retained native AF report and findings for
`afl-v016-7a-codex-repair-24-fix-4affa5fd07c7`. The report records kernel and Markdown
passes. Bugs and correctness each reported one major finding, and the evaluator failed.
The files matched the SHA-256 digests in the continuation record.

- Report `473a0f523042c08e6233f2cfcb3c772325f5339f2cc058f074390c06b81af925`
- Findings `464fa55ecc62370e32504edeb67911f636886c7ff489621661f3c27bdd748a80`
- Reviewed snapshot `sha256:c052db43f660ddd23584f9785aa5fd069fccd8a486977312a75a9b0c384102c3`
- Candidate commit `59874b5ab0b13f2b59b96ae447dc2e39d4b72125` and tree
  `b08404cbead1d45af16b4af56ac4a9cce2198dfb`

The admitted plan identifies the Worker source as
`sha256:5d120bb95789bd9e3c137ccae4efb0094a489f813a4daf5c485d1d247832086d`.
The delivered rules file again matched the candidate commit's bytes and the observed
SHA-256 above. The request still named the differing digest. The retained report and
findings for repair 24 also matched the continuation digests recorded above.

The initial fixture build failed with E0624 because it called the private receipt
encoder. The fixture now captures canonical bytes from the committed Etcd entry.
The baseline run then exited with 0 of 3 passing and 74 skipped. The first assertion
failure was receipt commit accepting a receipt with conflicting
bytes already stored at its sub-receipt CAS address. Completion accepted a receipt
inserted after the empty-prefix read, and dispatch exposed the 57th out-of-order batch
before any outcomes committed.

```sh
cargo nextest run --workspace --locked --profile ci --test cluster_etcd_v2 \
  -E 'binary_id(afl-engine::cluster_etcd_v2) & test(/^http_receipt_(dispatch_reserves|commit_refuses|completion_guards)/)'
```

The claims now record dispatch reservations. The HTTP regression admits 56 later
batches before any receipt commits, refuses the next later batch without changing
Etcd, and uses the remaining credit for the cursor batch. It tests cancellation,
stale cancellation refusal, takeover with outstanding reservations and a live receipt,
and out-of-order commit using retained outcomes. The final Merkle reconstruction
checks all 58 receipt digests. The claim parity test exercises an ambiguous dispatch
reply and checks that retry reuses the reservation. The receipt commit test injects
foreign CAS bytes both before submission and immediately before Etcd compares the
transaction. The completion test inserts a receipt after the empty-prefix response
and, independently, at transaction submission. In the race cases, only the injected
write changes the keyspace and revision.

Worker validation used Rust 1.88.0.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
python3 -I scripts/contract-inventory.py
python3 -I scripts/test-contract-inventory.py
python3 -I scripts/changelog-notes.py --check
cargo nextest run --workspace --locked --profile ci --test cluster_etcd_v2 --test contract_inventory \
  -E '(binary_id(afl-engine::cluster_etcd_v2) & not test(/^(http_etcd_v3_backend_|http_etcd_mvcc_status_|real_etcd_)/)) | binary_id(af-runner::contract_inventory)'
npx --yes markdownlint-cli2@0.22.1 changelog.d/afl-cluster-receipt-evidence.md \
  docs/design/afl-v1/IMPLEMENTATION-PLAN.md docs/design/afl-v1/LANGUAGE-SPEC.md \
  docs/design/afl-v1/stage-7a-preflight-validation.md
```

The first broad run passed 72 tests and failed two existing assertions that expected
the revision to stay constant across successful work admission. Those assertions now
check unchanged state through initialization retry and read-only resume. The final
selection passed all 74 tests across two binaries and skipped six socket-dependent cases. A loopback socket probe returned `PermissionError(1, 'Operation
not permitted')`. The inventory verified 855 schemas in 35 families, and all nine
inventory script tests passed. Formatting, workspace Clippy, the change note check,
and Markdown lint on the four changed Markdown files passed. The successor kernel and
Markdown checks, independent
bugs and correctness reviews, and evaluator belong to the post-seal Task pipeline.

## Batch initialization admission

AF Task `afl-v016-7a-codex-repair-24-fix-4affa5fd07c7-fix-c052db43f660` finished
with changes requested. Its kernel and Markdown checks passed on receipt `e97ba9c6345f`.
Both reviewers cleared the candidate and the evaluator rejected its initialization race.
The intervening implementation produced no review after its reply failed parsing.
[Evaluator record for #1375](https://github.com/PakhomovAlexander/afactory/issues/1375#issuecomment-7669348738).

The HTTP transport regression inserts a receipt at index zero after the empty range
response is formed and before initialization samples the transaction guard. It verifies
that the injected receipt is the only keyspace change and that the original owner fence
still holds. The same test verifies ordinary initialization and initialization during a
write to a neighboring batch's receipt prefix. The completion race test remains separate.

## Release requirements still open

- The stock Etcd transaction API compares key metadata and values. The cluster revision is
  available in the response header. The server's range comparison reads live keys. An
  external put followed by a delete, or expiry of a foreign lease, can advance the global
  revision and leave no newer live key to compare. A further client-side revision read
  still leaves a race at the commit boundary. Preserving the headroom floor with arbitrary
  writers requires a predicate that the store enforces when it applies the transaction.
  [Etcd API](https://etcd.io/docs/v3.5/learning/api/#transaction),
  [server transaction implementation](https://github.com/etcd-io/etcd/blob/main/server/etcdserver/txn/txn.go).
- The CLI still holds the process-lifetime local journal lock. A stopped process can retain
  the lock after its Etcd lease expires. The SQLite commit hook checks Etcd before local
  publication, leaving a separate race between the fence check and visibility of the commit.
  Stopped-owner takeover and the persisted journal lineage after both processes resume
  remain unverified.
- The isolated Worker returned `PermissionError: [Errno 1] Operation not permitted` on a
  socket probe before binding loopback. No Etcd executable was available and the fixture
  download failed to resolve the package host. The real Etcd headroom races, pagination via
  the admitted profile, and installed CLI takeover were not run. In-memory transaction and
  HTTP codec tests provide local evidence only. Native gates, independent reviews, and
  evaluator acceptance are pending.

## Sealed 7A28 follow-up

Control-01 ran the four installed CLI controls with Etcd 3.5.16 on task-606
(execution `20261214T212515-0d4377`). The paused root owner returned exit 0 after takeover,
where the fixture required exit 3. The other three controls passed. The completed-slot
receipt had been shared across owners, which let its idempotency lookup bypass the
stale owner's fence. The receipt key now binds the exact owner fence. The same owner
can replay a completion it committed.

The installed CLI delegates the short SQLite transactions for recovery, staging, and
projection to a local process on the same admitted database inode. It sends the entire
request before that process acquires the writer lock. The process settles or rolls back
independently of the owner. Etcd still authorizes publication by comparing the slot, its
lease lock, and the journal head in the same transaction. The local projection validates
the published identity and epoch under the SQLite writer lock.

The real-Etcd inventory comprises crash recovery, owner pause after slot open, pause
after journal authorization, pause after publication before acquiring the shared writer,
and pause after acquiring that writer before settlement. The last case stops the run
owner after the independent process has acquired the writer. The checks retain the
effect and decision receipts, checkpoint contents, journal head, revision, stale exit
code, and repeat recovery. All five cases require a real Etcd fixture and a readiness
marker for release evidence. They were excluded from the offline Worker selection.

The confined SQLite regression holds each writer window in the journal executor,
probes exclusion from another connection, then verifies takeover, stale projection
refusal, and repeat recovery on the same file. It uses a private SQLite fixture because
the Worker's unmapped root UID prevents normal Store path admission. The real-Etcd
fixture exercises the CLI subprocess boundary and stops the run owner itself.

The collision regression starts two private writers against the same empty entity
log before either redo settles. Projection allocates each sequence under the shared
writer lock and writes its idempotency receipt atomically. Reopening verifies both
rows and both replayed sequences. The Store entry-point regression also checks the
sequences returned to both callers and refuses a reused key with different bytes.

## Supplied 7A29 evidence

The 7A29 review covered commit `8c498e23cfaaa7ffefca5ac7ec3962ce05ab8cf1`, tree
`7705f376c61a1793d2ac4bbe1cdb60291b391d0f`. The kernel and Markdown checks passed and both
14-path reviews passed. The evaluator recorded `changes_requested` for the publication
boundary and incomplete evidence. Those dispositions remain attached to 7A29.
[Evaluator record for #1375](https://github.com/PakhomovAlexander/afactory/issues/1375#issuecomment-7716326698).

An independent Linux worker ran the following commands in order with one build job in
confinement. Etcd 3.5.16 had binary SHA-256
`c054131938a55a4a9826c1d566348d5695fe0e4d9ce655dfe936ab18a84e2983`.

1. `/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true`
   exited 0 in 0.253 s. Log SHA-256
   `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.
2. `/fixture/bin/etcd --version` exited 0 in 0.254 s. Log SHA-256
   `b8456aa04ce83cb3be4eedaf726ce8cb676381541997f93bfd4d49023c1bfaae`.
3. The command below exited 0 in 330.437 s. Log SHA-256
   `f3fcb1b4048998956f70f507672afb3a840c1e5acbb806adb07d7e826e278f85`.

```sh
cargo test --locked --offline --jobs 1 -p af --bin af -- --exact \
  lang::lifecycle::tests::installed_cli_lifecycle_recovers_real_etcd_root_slot_after_crash \
  lang::lifecycle::tests::installed_cli_lifecycle_recovers_real_etcd_root_slot_while_owner_paused \
  lang::lifecycle::tests::installed_cli_lifecycle_fences_real_etcd_paused_journal_publication \
  lang::lifecycle::tests::installed_cli_lifecycle_recovers_real_etcd_published_journal_before_projection \
  lang::lifecycle::tests::installed_cli_lifecycle_recovers_real_etcd_with_projection_writer_acquired \
  --test-threads=1 --show-output
```

The Rust harness finished in 125.79 s with 5 passed, 0 failed, 0 ignored, 0 measured and
926 filtered out. All five names appeared in the success list, and five servers reached
readiness and served requests. Each case ran with the real fixture.

The diagnostic wrapper exited 1 because server logs interrupted all five success lines.
A separate readback confirmed the success list, readiness markers and log hashes against
the saved result SHA-256 `5c3284f1ac7a8878b4c18846c0a0382b7f007ad2e40617443cb2a657fd01eeb9`.
This run covers only the 7A29 revision. It leaves the successor's real-server verification
and release acceptance open.

## Journal authorization candidate

The Task specifies the 40-path #1409 integration at commit
`06b2739e297ccfbfc90069314a68356df33d8e96`, tree
`ea155240d74ce9ae3b08efe48d20306108d41b89`. Local execution used the Worker Snapshot
`sha256:a2cddbd325bea5f9641c9d490ad46a045e1255572623b16b95566d3c0aeace74`
with the candidate edits. The checkout has an empty `.git` directory. The observed
`.af/rules.md` SHA-256 was `3cc330f9d4ffc75bcbcb799bcd6465e7ee136692dd1d1f83af2794bc8a877a3e`
and the Task listed `ae28e2fbe6fd1de3a613aec6d83d75f87505daeed773a1bf29c5fb76aa4f7b65`.

The worker reopens the run's admitted Etcd profile and uses linearizable reads under the
SQLite writer lock. The current owner fence and the head's committed revision distinguish
projection from predecessor recovery. The token binds the run, staged epoch, base and redo.
The confined authorization regression checks that a prepared but uncommitted operation,
an inconsistent token or payload, and a stale fence leave the database bytes intact.
The control projects and replays the authorized redo on a copy of the staged database and
recovers the pending transaction under a successor on the original.

All five installed CLI cases and both concurrent append regressions remain in the test
inventory. No real Etcd case was selected in this Worker. The Worker found no Etcd binary
on `PATH` or at `/fixture/bin/etcd`. Control-01 owns the exact candidate's real Etcd run.

### Local preflight

Rust 1.88.0 ran offline with one build job and one nextest test thread. The
SHA-256 of the candidate's `sha256sum` output for these Rust paths in order is
`18e2c92787e58ddd65bb15d653bfb05bb0734b5eb3e9d862ced994dc2bfc301a`.

1. `crates/af/src/cluster.rs`
2. `crates/af/src/cluster/etcd.rs`
3. `crates/af/src/lang/lifecycle/cluster_slot.rs`
4. `crates/af/src/lang/lifecycle/host.rs`
5. `crates/afl-engine/src/cluster/coordinator.rs`
6. `crates/afl-engine/src/storage/journal.rs`
7. `crates/afl-engine/src/storage/mod.rs`

The initial `cargo fmt --all -- --check` failed on a formatting difference in
`crates/af/src/lang/lifecycle/host.rs`. The Worker corrected it with
`cargo fmt --all` and passed the whole-source check before starting the build.
The Worker ran these checks in order before the first nextest command.

| Command | Exit and elapsed | Result | Log SHA-256 |
| --- | --- | --- | --- |
| `cargo fmt --all -- --check` | 0 in 5.857 s | Whole source formatted | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` |
| `python3 -I scripts/contract-inventory.py` | 0 in 11.643 s | 856 schemas in 35 families | `9ecf96d625c594bc920ab1883a8fb545772dda87d9d46daad5f80e2c4a0274a4` |
| `python3 -I scripts/test-contract-inventory.py` | 0 in 0.613 s | 9 passed, 0 skipped | `64080f5d06481a516278bb0a50431beb0ba5e7ebaef4fcb6f9183f1cff415758` |
| `/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true` | 1 in 0.001 s | Sandbox blocked the nested netlink socket | `31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe` |
| `sh -c 'cat /proc/self/uid_map; awk "/Seccomp\|NoNewPrivs/ {print}" /proc/self/status; command -v etcd \|\| test -x /fixture/bin/etcd'` | 1 in 0.001 s | One UID mapping, seccomp mode 2 with one filter, no new privileges, no Etcd executable | `042523c0651c1ecfae6c6921e518d6f363ac320d68daf56c52619fb311ab4f04` |

The first nextest invocation exited 2 in 0.024 s, before building or running tests.
It passed both `-j 1` and `--test-threads 1`, which nextest treats as the same
option. Log SHA-256 `9d3b897e8b959ba8448962ae85e424f5ce5d53630f19b7306b8565ebe2f30c42`.
The retry kept `--test-threads 1` and used `CARGO_BUILD_JOBS=1` for Cargo.

The Worker also verified that an IPv4 socket was refused with `EPERM` and that
the sandbox maps the root directory owner to UID 65534. The socket probe exited
1 in 0.023 s. Log SHA-256 `2ce226300135dd9cbd62d92c6b07fb811b7f6f624451fe9db98e06c7e023bc12`.
The nested read-only user namespace probe
`/usr/bin/bwrap --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true`
exited 0 in 0.002 s. Log SHA-256
`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

### Local journal and append selection

```sh
cargo nextest run --workspace --locked --profile ci --lib --test-threads 1 \
  -E 'binary_id(afl-engine) & (test(/^storage::journal::tests::/) | test(/^cluster::tests::root_journal_/))'
```

The first completed run started at 2026-12-14 23:00:37 UTC and exited 0 in 532.577 s.
The harness ran for 0.056 s with six passes, zero failures and 98 filtered
tests. Nextest skipped 29 other library binaries. Log SHA-256
`87d37c2d1b5f569f6610ef5c50cc865e22bfe30149a0cb0e97d8caed68ae91e7`.
This build compiled the journal before the last coordinator read-order adjustment.
Reported order within the `afl-engine` binary follows.

1. `cluster::tests::root_journal_rejects_a_prepared_publication_after_lease_revocation` (0.004 s).
2. `storage::journal::tests::clustered_event_log_rebases_two_private_appends_in_projection_order` (0.016 s).
3. `storage::journal::tests::clustered_writer_windows_recover_on_one_sqlite_lineage` (0.008 s).
4. `storage::journal::tests::conflicting_redo_rolls_back_the_whole_transaction` (0.010 s).
5. `storage::journal::tests::journal_worker_requires_committed_publication_for_projection_and_recovery` (0.007 s).
6. `storage::journal::tests::staged_redo_replays_only_the_published_transaction` (0.011 s).

The confined append case used a private SQLite fixture. The separate
`storage::tests::clustered_entity_appends_allocate_sequences_in_projection_order`
requires Store path admission and was excluded. This sandbox's UID mapping makes
the root directory owner neither root nor the effective user. The real Etcd
fixture probe also found no executable from `AF_TEST_ETCD_BIN`, `PATH` or
`/fixture/bin/etcd`. That probe exited 1 in 0.001 s with empty output
(SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`).

While the first nextest run held the build lock, the Worker queued
`cargo clippy --workspace --all-targets -- -D warnings`. It checked the final
Rust source and exited 0 in 507.419 s including the wait. Log SHA-256
`bda4a610431a30421aa6530cab0a9a877b85e24b2fe9c5c40b4650d5f4f28fa2`.

The final Rust edits passed `cargo fmt --all` and `cargo fmt --all -- --check`
in 6.568 s and 6.246 s respectively. Both exited 0 with empty logs
(SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`).
The earlier `python3 -I scripts/changelog-notes.py --check` exited 0 in 0.029 s
with the same empty log hash.

```sh
npx --yes markdownlint-cli2@0.22.1 changelog.d/afl-cluster-journal-authority.md \
  docs/design/afl-v1/DESIGN.md docs/design/afl-v1/stage-7a-preflight-validation.md
```

The first offline npm invocation exited 1 in 0.241 s because it could not read a cached
registry response. Log SHA-256 `d5fac71d11be70d5332cd9e45d8efa6edc2daf91ac107e85d7ae4c938a2e3912`.
Using a writable copy of the local cache, the lint command exited 0 in 0.423 s with
three files linted and zero errors. Log SHA-256
`1265e1f544f94ab6e354f2c99a0839dad3471507e7c788aaaf6502a07a33f90a`.

The 2026-12-14 23:13:28 UTC run rebuilt `afl-engine` from the final Rust source
and repeated the same nextest command after Clippy. It exited 0 in 2.802 s.
The same six tests passed in the order above with individual times of 0.004 s,
0.015 s, 0.008 s, 0.009 s, 0.006 s and 0.010 s. The 0.052 s harness run had zero
failures, 98 filtered tests and 29 unselected library binaries. Log SHA-256
`86306f2b06bf1424c579445bd81113a14d3c2c5fdf891c426fe547c10d19a363`.

## Bounded repair after the journal authorization candidate

The repair uses Worker Snapshot
`sha256:44684a2b6795f0712b7bc8ae0649212dade22b63498ccb35a9d7730acb865806`
with the source edits below. The checkout's `.git` directory is empty. The kernel seals the
repair and assigns its candidate Snapshot. The local preflight is separate from the supplied
7A29 evidence and the sealed 7A28 follow-up.

The production CLI worker resolves the run binding against protected host admission before
opening SQLite. The journal checks publication and ownership after acquiring the writer,
before committing redo and settlement, and before returning success. The confined checks
exercise a fence revoked after authorization and compare the database bytes before and
after refusal. They also exercise an alternate cluster with a matching publication,
successful projection, idempotent settlement, successor recovery and concurrent append order.

The five real-Etcd tests listed under supplied 7A29 evidence remain in the inventory. Neither
they nor the separate Store path admission append case were selected here. The confined
append test exercises the SQLite lineage with a private fixture. The Etcd executable was
unavailable from `AF_TEST_ETCD_BIN`, `PATH` and `/fixture/bin/etcd`. Exact candidate Etcd
measurement remains with control-01.

### Repair source and local commands

The SHA-256 of the repair's `sha256sum` output for these Rust paths in order is
`bc706de92d96d5e2fcd9d5d5a076cefba44419fb51d004a69b1ffcc8929febb4`.

1. `crates/af/src/cluster/etcd.rs`
2. `crates/af/src/lang/lifecycle/cluster_slot.rs`
3. `crates/afl-engine/src/cluster/coordinator.rs`
4. `crates/afl-engine/src/storage/journal.rs`
5. `crates/afl-engine/src/storage/journal_executor.rs`
6. `crates/afl-engine/src/storage/journal_protocol.rs`
7. `crates/afl-engine/src/storage/mod.rs`
8. `crates/afl-engine/src/storage/schema.rs`

Rust 1.88.0 ran offline, in the checkout's default `target/`, with one Cargo build job
and one test thread. The first whole-source format check exited 1 in 5.836 s on
formatting differences in the moved code (log SHA-256
`f99405e4ff49012425a9303d327db5e28db508c2230dc7833218ff3275dcbe06`).
`cargo fmt --all` exited 0 in 5.619 s and the repeated check exited 0 in 5.741 s.
Both successful commands had empty logs (SHA-256
`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`).
Before the focused engine build, the Worker ran these commands in order.

| Command | Exit and elapsed | Result | Log SHA-256 |
| --- | --- | --- | --- |
| `python3 -I scripts/contract-inventory.py` | 0 in 6.369 s | 856 schemas in 35 families | `eb0cc5e7a66ad90b4e8aeccf65285e0de0054362c46f75afc66eb80c1247e6bb` |
| `python3 -I scripts/test-contract-inventory.py` | 0 in 0.533 s | 9 passed, 0 skipped | `f796061d345189362aaaf9cf93f258df25e7c5425f735b4e09aad7502bf52d14` |
| `/usr/bin/bwrap --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true` | 0 in 0.002 s | Nested read-only user namespace | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` |
| `sh -c 'cat /proc/self/uid_map; awk "/Seccomp\|NoNewPrivs/" /proc/self/status; command -v etcd \|\| test -x /fixture/bin/etcd'` | 1 in 0.001 s | One UID mapping, no new privileges, seccomp mode 2 with one filter, no Etcd executable | `042523c0651c1ecfae6c6921e518d6f363ac320d68daf56c52619fb311ab4f04` |

The separate nested network namespace probe
`/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true`
exited 1 in 0.006 s when the sandbox refused a netlink socket (log SHA-256
`31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe`).
The executable probe
`sh -c 'test -x "${AF_TEST_ETCD_BIN:-/nonexistent}" || command -v etcd || test -x /fixture/bin/etcd'`
exited 1 in 0.001 s with an empty log. The changelog check
`python3 -I scripts/changelog-notes.py --check` exited 0 in 0.042 s with an empty log.

The check after editing the curl resolver exited 1 in 6.465 s on a formatting
difference (log SHA-256
`2be0357ee94dd67b3f24fabc0b428bdd9899b1211a821c67566a76771300da8f`).
`cargo fmt --all` exited 0 in 6.112 s and its check exited 0 in 6.105 s.
After updating the alternate-cluster fixture, `cargo fmt --all` exited 0 in 6.799 s
and `cargo fmt --all -- --check` exited 0 in 7.637 s.
These successful format commands had empty logs.
The Worker then repeated the contract inventory and its tests in the same order.
The inventory exited 0 in 0.458 s with 856 schemas in 35 families (log SHA-256
`4ed3bf7e316c99938aee14e98ce4fdb633095712426789d8be9229054ac301eb`).
The inventory tests exited 0 in 0.601 s with 9 passes and 0 skips (log SHA-256
`880285493272d573fbf788024b7fad940e5a42888288abd78ae6b5bdf9efe400`).
After using native file identity types in the CLI test fixture, the final
`cargo fmt --all -- --check` exited 0 in 6.309 s with an empty log.

The first test command selected the engine journal and root publication cases.

```sh
cargo test --locked --offline --jobs 1 -p afl-engine --lib -- \
  --test-threads=1 storage::journal::tests:: cluster::tests::root_journal_
```

It exited 0 in 167.401 s (log SHA-256
`338f3475e1bbc45def54ec8061dde074701955c9a7f98f93ceb3cb516a1e9e41`).
The harness ran for 0.05 s with 6 passes, 0 failures, 0 ignored, 0 measured and
98 filtered out. It reported these tests in order.

1. `cluster::tests::root_journal_rejects_a_prepared_publication_after_lease_revocation`
2. `storage::journal::tests::clustered_event_log_rebases_two_private_appends_in_projection_order`
3. `storage::journal::tests::clustered_writer_windows_recover_on_one_sqlite_lineage`
4. `storage::journal::tests::conflicting_redo_rolls_back_the_whole_transaction`
5. `storage::journal::tests::journal_worker_requires_committed_publication_for_projection_and_recovery`
6. `storage::journal::tests::staged_redo_replays_only_the_published_transaction`

The second test command selected the alternate-cluster refusal in the CLI.

```sh
cargo test --locked --offline --jobs 1 -p af --bin af -- --exact \
  lang::lifecycle::cluster_slot::tests::journal_worker_refuses_a_matching_publication_from_another_cluster \
  --test-threads=1 --show-output
```

It exited 0 in 450.215 s, including the build lock wait (log SHA-256
`244aee584e845bd412df890f74a8475f31c4b54906bbf8c04a102ed06c23b5db`).
The single named test passed in a 0.00 s harness run with 0 failures, 0 ignored,
0 measured and 939 filtered out.

`stat -c '%a %u %n' /usr/bin/curl /usr/bin /usr/local/bin` exited 0 in 0.001 s
(log SHA-256 `879e3e51eba820b9a6c50f1af1526fcadbe03e914bdb2dc40dbd6b4a51de8be6`).
The sandbox maps those three paths' owners to UID 65534. The focused tests
did not exercise the protected TLS transport.

The Worker linted the three edited Markdown files with cached markdownlint-cli2 0.22.1.

```sh
node markdownlint-cli2-bin.mjs changelog.d/afl-cluster-journal-authority.md \
  docs/design/afl-v1/DESIGN.md docs/design/afl-v1/stage-7a-preflight-validation.md
```

Markdown lint exited 0 in 0.212 s. The log reports three files and zero errors (SHA-256
`1265e1f544f94ab6e354f2c99a0839dad3471507e7c788aaaf6502a07a33f90a`).
