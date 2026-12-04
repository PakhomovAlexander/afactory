# AFL Store admission validation

AFL retains the admitted parent directory while SQLite holds the Store open. Its private
VFS keeps the directory anchor in SQLite's path and verifies the main file's open descriptor.
The bundled Unix VFS supplies POSIX locking, live shared memory and no-follow leaf opens.

Admission checks the WAL header and frame checksum chain before asking SQLite to recover the
committed view with a private in-memory WAL index. The probe opens main and WAL read-only,
uses no on-disk scratch and leaves the live SHM alone. If main or WAL changes during the probe,
admission discards the result and retries. An empty WAL, older frames left over after a
checkpoint reset, and an incomplete or uncommitted tail can represent valid recovery.

Admission permits a main database of up to 1 GiB and a WAL of up to 256 MiB. It reads WAL
frames in order with a 64 KiB buffer and one frame of up to 64 KiB plus its header. SQLite
recovers the WAL into at most 4 MiB of private index pages and checks the database in place.
Contention retries, frame validation and SQLite query progress share a five-second deadline.

## macOS and Linux regression commands

Use the pinned Rust toolchain and the repository's nextest gate profile. On macOS, run the
same filter with writable physical and ordinary alias spellings of the temporary directory.
The latter example assumes the checkout is already in the physical macOS user temporary
tree and was entered through its physical path.

```sh
mkdir -p target/afl-store-mac-tmp
export AF_CHECK_SCRATCH="$PWD/target/afl-store-mac-tmp"
TMPDIR="$AF_CHECK_SCRATCH" cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::storage) | (package(afl-engine) & test(/^storage::/))'
TMPDIR="${AF_CHECK_SCRATCH#/private}" cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::storage) | (package(afl-engine) & test(/^storage::/))'
```

On Linux use the same filter with the writable temporary directory supplied by the runner.
The tests cover directory relocation before open and after a live handle opens, refusal
after a main-file replacement, concurrent access and preservation of process-owned locks.
Disposable SQLite fixtures exercise malformed WAL and recovery from a committed prefix
followed by spilled and partial frames. A child process opens a live WAL greater than
5 MiB three times and verifies the WAL-only row while its temporary directory is unusable.
