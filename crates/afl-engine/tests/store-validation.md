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
same filter with the default user temporary directory and its physical spelling. Inside a
sealed gate, use writable scratch under `/private/var` and its matching `/var` spelling
when the system user temporary directory is outside the writable roots.

```sh
alias_tmp="$(getconf DARWIN_USER_TEMP_DIR)"
physical_tmp="$(cd "$alias_tmp" && pwd -P)"
TMPDIR="$alias_tmp" cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::storage) | (package(afl-engine) & test(/^storage::/))'
TMPDIR="$physical_tmp" cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::storage) | (package(afl-engine) & test(/^storage::/))'
```

On Linux use the same filter with a private temporary directory created under `/tmp`.
The tests cover a live Store committing before and after an ordinary directory rename,
reopening it at the new pathname, and checking WAL mode and SQLite integrity. Separate
fixtures cover relocation before open, replacement of the original pathname after a
move, concurrent access and preservation of process-owned locks. Disposable SQLite
fixtures exercise untouched refusal of a cold WAL with a foreign schema, malformed WAL
and recovery from a committed prefix followed by spilled and partial frames. A child process opens a live WAL greater than
5 MiB three times and verifies the WAL-only row while its temporary directory is unusable.

To exercise bind aliases, expose one empty disposable fixture directory at `/rw` and `/peer`
with write access and at `/ro` with read-only access inside the test container. Use a non-root
runner with write access to the fixture through the writable mounts. Run the separate test
selection in that container with the same pinned toolchain and nextest profile. The
Linux-only test retains its functional classification and has a reviewed `live-container`
reason in the inventory.

```sh
AFL_TEST_STORE_RW=/rw AFL_TEST_STORE_RO=/ro AFL_TEST_STORE_PEER=/peer \
  cargo nextest run --workspace --locked --profile ci --run-ignored only --no-tests fail \
  -E 'binary_id(=afl-engine::storage) & test(=linux_bind_mounts_preserve_store_authority)'
```
