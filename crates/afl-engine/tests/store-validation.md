# AFL Store admission validation

AFL opens the private `afl/store@20` database through bundled rusqlite and uses standard
SQLite WAL for transactions. It retains a descriptor for the admitted parent directory
and supplies SQLite its physical pathname. Admission checks directory ownership and
permissions, checks the database and companion entries relative to the descriptor, and
opens the database with SQLite's no-follow flag. On Linux it also checks that the
held directory mount and the named main file permit writes.

The live connection opens its WAL and shared memory before returning the Store. It keeps
those handles across an ordinary parent-directory rename. Store handles close with automatic
checkpointing disabled. After the last local Store handle closes, a fresh connection at
the parent's current pathname lets SQLite attempt its normal last-connection checkpoint
and companion cleanup. SQLite coordinates the checkpoint with other processes.

Admission validates only the checkpointed file when the WAL is absent or empty. For a
nonempty WAL it checks the main schema, validates the WAL header and frame checksum chain,
then stages a SQLite backup of the checkpointed main and a bounded copy of the WAL in a
private temporary directory under the admitted parent. SQLite recovers and checks that copy
using its exclusive locking mode. The source's SHM is untouched by admission, including
when a rejected Store has no SHM yet. If the main or WAL changes during validation,
admission discards the result and retries.

The main database and WAL limits are 1 GiB and 256 MiB respectively. A nonempty WAL
requires space in the Store parent for the temporary snapshot. Contention retries, copying,
frame validation and SQLite query progress share a five-second deadline. A crash can
leave a private `.afl-probe-*` directory containing the disposable snapshot.

## macOS and Linux regression commands

Use the pinned Rust toolchain and the repository's nextest gate profile. On macOS, run the
same filter with writable physical and ordinary alias spellings of the temporary directory.
The latter example assumes the checkout is already in the physical macOS user temporary
tree and was entered through its physical path.

```sh
mkdir -p target/afl-store-mac-tmp
export AF_CHECK_SCRATCH="$PWD/target/afl-store-mac-tmp"
TMPDIR="$AF_CHECK_SCRATCH" cargo nextest run --workspace --locked --profile ci \
  -E 'package(afl-engine) & test(/^storage::/)'
TMPDIR="${AF_CHECK_SCRATCH#/private}" cargo nextest run --workspace --locked --profile ci \
  -E 'package(afl-engine) & test(/^storage::/)'
```

On Linux use the same filter with the writable temporary directory supplied by the runner.
The tests cover directory relocation before open and after a live handle opens, refusal
after a main-file replacement, concurrent access and preservation of process-owned locks.
Disposable SQLite fixtures exercise malformed WAL and recovery from a committed prefix
followed by spilled and partial frames. A child process opens a live WAL greater than
5 MiB three times and verifies the WAL-only row while its temporary directory is unusable.

To exercise bind aliases, expose one empty disposable fixture directory at `/rw` and `/peer`
with write access and at `/ro` with read-only access inside the test container. Use a non-root
runner with write access to the fixture through the writable mounts. Run the separate test
selection in that container with the same pinned toolchain and nextest profile. The
DevRec catalog records this Linux library test as an ignored functional test with
the `live-container` reason.

```sh
AFL_TEST_STORE_RW=/rw AFL_TEST_STORE_RO=/ro AFL_TEST_STORE_PEER=/peer \
  cargo nextest run --workspace --locked --profile ci --run-ignored ignored-only \
  -E 'binary_id(=afl-engine) & test(=storage::tests::linux_bind_mounts_preserve_store_authority)'
```

## Stage 0 compatibility fixture

`fixtures/afl-store/stage0.sql` uses the original Stage 0 declarations from
`crates/afl-engine/src/storage/schema.rs` at
`f5285fcd05ad667a6f821b972bb8861f69608922`, blob
`b292301ae04082a86b0db50b6e3c1abe3298db81`. Take the SQL statements from
`SCHEMA` in order, set the original application and user version PRAGMAs, and
insert the original `afl/store@20` identity. The separate `stage0-data.sql`
uses that layout to seed two runs, completed and ambiguous effects, and
pending, revoked and consumed decisions.

The compatibility tests create the fixture with SQLite, then open and update
it through the public Store. The fresh-process execution test runs requester
admission, signed decision consumption and durable call recovery against the
populated fixture. Its remote adapter writes deterministic receipts to a
temporary directory.
