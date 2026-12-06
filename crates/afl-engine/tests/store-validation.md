# AFL Store admission validation

AFL retains the admitted parent directory while SQLite holds the Store open. Its private
VFS keeps the directory anchor in SQLite's path and verifies the main file's open descriptor.
The bundled Unix VFS supplies POSIX locking, live shared memory and no-follow leaf opens.

On Linux, admission checks the held directory for a read-only mount and checks the main file
relative to that directory with effective credentials and final-component no-follow semantics.
The Linux raw backend uses `faccessat2` for those flags and refuses admission if the kernel
does not support them together. Linux `/proc/self/fdinfo` supplies the
mount ID of the held descriptor. A shared directory handle is scoped to its mount, device and
inode. Handles for the same directory on different writable mounts have separate descriptors that
stay live while the directory is in use, because SQLite can retain the first opener's SHM path.

Admission checks the WAL header and frame checksum chain before asking SQLite to recover the
committed view with a private in-memory WAL index. The probe opens main and WAL read-only,
uses no on-disk scratch and leaves the live SHM alone. If main or WAL changes during the probe,
admission discards the result and retries. An empty WAL, older frames left over after a
checkpoint reset, and an incomplete or uncommitted tail can represent valid recovery.

Admission permits a main database of up to 1 GiB and a WAL of up to 256 MiB. It reads WAL
frames in order with a 64 KiB buffer and one frame of up to 64 KiB plus its header. SQLite
recovers the WAL into at most 4 MiB of private index pages and checks the database in place.
Contention retries, frame validation and SQLite query progress share a five-second deadline.

Replacing the native adapter still requires a safe SQLite interface that preserves an anchored
path for the main file and all companions, checks the file SQLite actually opened, and can read
a bounded WAL snapshot without changing its shared index. The standard Unix VFS resolves
`/proc/self/fd` symlinks during pathname expansion. SQLite's `NOFOLLOW` open flag refuses
that spelling. The private-directory identity checks in
[ADR-0167](../../../docs/adr/0167-bound-every-supervisor-wait-and-verify-only-what-was-observed.md)
can protect a pathname operation, while SQLite also needs a stable name for sidecar operations
after the directory moves. Exclusive WAL locking uses a heap index but cannot serve a concurrent,
non-mutating probe of a live Store.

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
