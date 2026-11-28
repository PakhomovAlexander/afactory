# Fleet cache staging allocation controls

The published failure control is [commit `96b815ccf4ea5c37f42fff8ed7369213d2b99887`](https://github.com/PakhomovAlexander/afactory/commit/96b815ccf4ea5c37f42fff8ed7369213d2b99887)
(tree `7c3379408fe4662fe0c317e01917e71e650fbb1e`). The previous reviewed candidate was
Snapshot `sha256:870a17ac8189cc04b11907be9b7ded687cdb2c2d4e248e5b5b5a1b4d0059f08c`.
The continuation's input source is
`sha256:6d8d03d9827dc9b07aec749bc786bd861bcddf24fc7af4220808a709cafdfbec`.
These are separate from the corrected candidate.

`fleet_cache_staging_keeps_the_old_record_and_stays_within_budget` measures allocated
regular files in 512-byte units and the public `af storage --json` inventory. It inspects
an interrupted first write immediately after preallocation, an old record concurrent with
a synced replacement, and the stage left after a forced exit. A second `XDG_STATE_HOME`
counts the abandoned stage and reuses the space after reclaiming it. It also attempts
a sequential write at the first root's original admission threshold after that root commits.
A separate `af task start --execute` process reaches the producer lock after fleet inventory
and before preallocation. The fixture checks that the Task Store is absent at both boundaries,
then lets the Task create its Store and complete a warm check under a different
`XDG_CACHE_HOME`. Both roots subsequently report the same retained warm bytes. A refresh
with headroom for staging only when those bytes are omitted returns the live result and
keeps the existing record. An offline command launched while the writer is stopped reads
the old record. A new command after publication reads the replacement.

## Linux exact-head control

Use a debug binary built from the exact published commit and a debug binary built from
the corrected candidate. Record the source tree and binary digest for each. Build the
candidate's integration harness once using the command below. Use absolute paths and keep
the fixture on a qualified filesystem that has room above the configured free-space floor.

```sh
mkdir -p target/observation-evidence/roomy
export TMPDIR="$PWD/target/observation-evidence/roomy"
filter='binary_id(af::it) & test(/fleet_cache_staging_keeps_the_old_record/)'
cargo nextest run --workspace --locked --profile ci --success-output immediate -E "$filter"
cc -shared -fPIC -Wall -Wextra -Werror crates/af/tests/fixtures/fleet-cache-sync.c \
  -ldl -o target/observation-evidence/fleet-cache-sync.so
export AF_TEST_FLEET_PAIRED_SYNC_HOOK="$PWD/target/observation-evidence/fleet-cache-sync.so"
```

Run the same candidate integration harness directly with
`--exact fleet::fleet_cache_staging_keeps_the_old_record_and_stays_within_budget --nocapture`
once for each value of `AF_TEST_FLEET_PAIRED_CASE` (`first`, `refresh`, `oversized`).
Run all three cases with each binary using `AF_TEST_FLEET_PAIRED_BINARY`. The harness launches
that binary only under the fixture's private HOME and XDG directories. The external hook pauses
a real, successful `fsync` of a file under the fixture's cache root and works independently
of the candidate's debug pause. A refusal that reaches the hook prints the budget, native
inventory and allocated file bytes before and after killing the writer. Treat the old result
as a demonstrated failure only when the measured high water exceeds the budget and remains
allocated after the kill. A successful corrected run reports the inventory and file bytes
after the live CLI read and checks that no staging sync happened.

## Linux ext4 geometry

Ordinary ext4 exposes its block size through `statvfs`. On bigalloc, a block can be much
smaller than the cluster charged to a file. The staging bound uses the older kernel's
1 GiB cluster maximum. Because clusters are powers of two, rounding to the maximum
covers the data allocation at any smaller cluster size. The bound also covers the maximum
extent tree depth and charges allocations for inherited file attributes. AF inventory counts
regular-file bytes. It excludes shared filesystem metadata and directory blocks.
[Ext4 cluster limits](https://lists.openwall.net/linux-ext4/2026/06/08/13)
[Ext4 mapping formats](https://docs.kernel.org/filesystems/ext4/ifork.html)

On a dedicated host, use separate ordinary and bigalloc scratch ext4 volumes.
For the latter, prepare a 4 KiB block, 64 KiB cluster image with the instructions in
[the origin allocation evidence](fleet-observation-allocation.md). Use at least a
16 GiB image for the full fixture so the volume can clear the 10 GiB free-space floor.
Mount the scratch volume and use a writable directory on it as the harness's `TMPDIR`.
Run the paired cases and then the normal fixture on each volume. Compare the native inventory
with measured file blocks immediately after preallocation and after the forced exit. A one-block budget must decline
staging on the bigalloc volume. Use the recorded cluster geometry to check the staged file
at the larger admitted budget. The fixture derives its expected allocated bytes from the
measured file and accepts `AF_TEST_FLEET_EXPECT_CLUSTER_BYTES=65536` to assert bigalloc explicitly.

## Independent macOS APFS qualification

Run the integration fixture on an APFS volume, using a writable APFS directory as
`TMPDIR`. Record the candidate identifier and run the first-use test under the default
storage policy before any fixture record exists.

```sh
sw_vers
diskutil info /absolute/apfs/scratch
export TMPDIR=/absolute/apfs/scratch
AF_TEST_FLEET_REQUIRE_FIRST_USE=1 cargo nextest run --workspace --locked --profile ci \
  --success-output immediate -E 'binary_id(af::it) & test(/storage_pool_inventory_survives/)'
cargo nextest run --workspace --locked --profile ci \
  --success-output immediate -E 'binary_id(af::it) & test(/fleet_cache_staging_keeps_the_old_record/)'
```

Use separate empty contexts when testing the exact published and corrected CLIs. Issue the
authorized live read, record the cache file and its allocated blocks, and invoke a new CLI
process with the same context after the authenticated endpoint begins returning temporary
refusals. The old observation must return as stale with its recorded age. Repeat separately
with an authentication failure and a lost SSH transport. Neither may disclose the record.

For the three budget refusal controls, follow the Linux procedure with a macOS build
of the witness and set `AF_TEST_FLEET_PAIRED_SYNC_HOOK` to its absolute path.
The witness pauses on the stage file's allocated-byte query after `F_FULLFSYNC`.

```sh
mkdir -p target/observation-evidence
cc -dynamiclib -Wall -Wextra -Werror crates/af/tests/fixtures/fleet-cache-sync.c \
  -o target/observation-evidence/fleet-cache-sync.dylib
```

The APFS stage sets the logical length of a fresh sparse file before writing its data once
within that range. Admission rounds that range up to the APFS block size reported on the
stage directory's descriptor. The APFS file extent map uses logical data offsets and block
multiples. Its extent records are in the shared filesystem tree. AF counts the regular file's
allocation under its existing machine budget. Shared metadata updates and snapshot retention
have no volume-wide bound in this calculation. Darwin's `F_PREALLOCATE` can allocate more than
requested, so this path uses sparse sizing and ordinary writes.
[Apple File System Reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
[Darwin fcntl manual](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/fcntl.2)

### macOS worker receipts

The arm64 macOS 27.0.1 worker used APFS with 4,096-byte allocation blocks.
Separate empty HOME and XDG roots used default storage policy for each first-use trial.
The same fixture ran `af infra status --context lab --json` in separate processes.
The local SSH fixture emitted an inventory of three hosts, named alpha, beta and gamma,
then the exit status and diagnostics for each fault.

| Debug binary | Recorded allocation | Temporary refusal after restart |
| --- | ---: | --- |
| Published `96b815ccf4ea` | 4,096 bytes | Same inventory and timestamp, stale at 82 ms |
| Task source `c7e99ae4d0e2` | No record | Unavailable |
| APFS repair | 4,096 bytes | Same inventory and timestamp, stale at 82 ms |

The published, Task source and repair binaries reported no inventory for either the
authentication failure or the lost transport. The real pinned OpenSSH fixture requires
independent execution because this worker's sandbox denied Apple's pre-authentication
`sandbox_init`.

The budget controls used the published and repair binaries with the same sync witness.
In each published control the native inventory and the independent file-block sum agreed
at the pause and after a forced writer exit. The repair returned fresh inventory in
all three cases without reaching the witness, and kept the old record byte-identical
when present.

| Stimulus | Budget | Published at pause and after exit | Repair retained |
| --- | ---: | ---: | ---: |
| First write | 4,095 | 4,096 | 0 |
| Equal-size refresh | 4,096 | 8,192 | 4,096 |
| Oversized refresh | 8,192 | 24,576 | 4,096 |

The positive repair fixture held the first writer before sync with 4,096 staged bytes,
then killed it. The bytes stayed visible across state roots until a subsequent write
reclaimed the stage. A synced refresh held 8,192 bytes with the old record still readable.
The same total remained after a forced exit and returned to 4,096 on recovery. At the
concurrent Task boundary, the native and file-block measurements went from 4,096 to 8,192
while the Task waited to create its Store. After the Task retained a 12,288-byte warm
key in another cache root, both roots reported the same budget usage.

The supplied Linux mounted qualification applies to Task source `c7e99ae4d0e2`,
tree `802502043db740ca102503e93f51359f49f0553b`. Unit
`af-dist-mounted-access-c7e99ae4d0e2.service` exited 0 with log digest
`534b0b4429b2de8a4c6f7f25878ef533cd350a637e9870785856d92ac2c6fc09`.
The final candidate needs independent Linux mounted qualification and reconciliation of
both native reviews.

## Prior Linux receipts

The published source was reconstructed from the GitHub tree manifest and blobs. All
4,020 blob hashes and the root tree hash matched before compilation. Both binaries used
Rust 1.88.0. The published debug build has no local Git metadata. Its identity is bound
by the verified source tree and binary digest.

| Debug binary | SHA-256 |
| --- | --- |
| Published head | `53c3825b7f981efcd90a01f9da598234877d80b5bad7ace446ca2168ca590930` |
| Prior candidate | `81f7f296d2349848fedd1ba188b709bfaa9f9d79315d2baa36e5f276dd7a1739` |

The paired runs used Linux 6.12.115 and a mounted ordinary ext4 volume with 4,096-byte
blocks. On the published head, the native inventory and independent file-block counts
agreed during the pause and after the forced exit. Each corrected run finished with a
fresh live observation and no staging sync.

| Stimulus | Budget | Published head during sync and after kill | Corrected retained bytes |
| --- | ---: | ---: | ---: |
| First write | 4,095 | 4,096 | 0 |
| Equal-size refresh | 4,096 | 8,192 | 4,096 |
| Oversized refresh | 8,192 | 24,576 | 4,096 |

The corrected positive fixture measured 4,096 staged bytes immediately after
first preallocation. Both roots reported those bytes. After a forced exit they
remained visible until a second-root write reclaimed the stage. At the controlled
warm-Task overlap, native inventory and independent file counts each reported
8,192 bytes, comprising a 4,096-byte old record and a 4,096-byte replacement.
The Task succeeded with zero bytes in the retained warm root. A fresh offline
process read the old record during staging and the new record after publication.

The unmounted e2fsprogs 1.47.2 geometry control wrote the same 1,024-byte file
into separate 4,096-byte-block images. The ordinary ext4 inode reported eight
512-byte blocks. The bigalloc inode reported 128, matching its 65,536-byte
cluster. Mounted bigalloc and macOS APFS qualifications are separate from these receipts.

## Continuation Linux receipts

The paired controls were repeated on Linux 6.12.115 with an ordinary ext4 volume and
4,096-byte blocks. The published binary was built from an archive of the exact commit
and tree named above. Both binaries were built with Rust 1.88.0.

| Debug binary | SHA-256 |
| --- | --- |
| Published head | `b47255571c16f6650493e54cc53d2fe7828acdd2af9a51efe6c64eee73c49c3f` |
| Continuation candidate | `675c95382b7de443088d94a7cb32e44267feb08c107c98facdb90b078015de5b` |

| Stimulus | Budget | Published head at sync and after kill | Candidate after live read |
| --- | ---: | ---: | ---: |
| First write | 4,095 | 4,096 | 0 |
| Equal-size refresh | 4,096 | 8,192 | 4,096 |
| Oversized refresh | 8,192 | 24,576 | 4,096 |

Native inventory and the independent file-block measurement agreed in both binaries.
The published controls reached the sync hook and failed. The continuation returned fresh
inventory in all three controls without reaching the hook.

At the preallocation overlap, native inventory reported 4,096 bytes before allocation
and 8,192 bytes after. The old record and the staged file occupied 4,096 bytes each.
The Task Store path remained absent at both boundaries. Releasing the fleet writer let
the Task create its Store and retain 12,288 bytes in a separate XDG cache root. The two
cache homes returned equal native inventory totals. A subsequent fleet refresh at the
reservation boundary declined persistence and kept the prior observation byte-identical.

The Linux sandbox for these receipts had no loop or FUSE devices for mounting a private
bigalloc image.
