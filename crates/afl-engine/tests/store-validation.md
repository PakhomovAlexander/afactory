# AFL Store relocation validation

## Local macOS runs

Both runs used macOS 27.0.1 (build 26A434) on arm64, Cargo 1.88.0 and
cargo-nextest 0.9.132, from the repository root on 2026-12-04 UTC.

The sandbox checkout was in the macOS user temporary tree. Its
`target/afl-store-mac-tmp` directory provided writable scratch under that tree
for the `/var` alias fixture during the `/tmp` run.

```sh
mkdir -p target/afl-store-mac-tmp
export AF_CHECK_SCRATCH="$PWD/target/afl-store-mac-tmp"
TMPDIR="${PWD#/private}/target/afl-store-mac-tmp" \
  cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::storage) | (package(afl-engine) & test(/^storage::schema::tests::/))'
TMPDIR=/tmp cargo nextest run --workspace --locked --profile ci \
  -E 'binary_id(afl-engine::storage) | (package(afl-engine) & test(/^storage::schema::tests::/))'
```

- The `/var` run used
  `/var/folders/f9/yd4dw2z57px3y_30m61l4r_c0000gn/T/af-sandbox-63827-TLTRCe/tree/target/afl-store-mac-tmp`
  at 19:58:11 UTC. Nextest exited 0 and reported
  `Summary [   0.368s] 18 tests run: 18 passed, 0 skipped`.
- The `/tmp` run used `/tmp` at 19:58:12 UTC. Nextest exited 0 and reported
  `Summary [   0.301s] 18 tests run: 18 passed, 0 skipped`.

The filter exercises both public constructors, concurrent opens and writes,
file-mode and symlink refusal, WAL consistency, and a live directory relocation
followed by another write and reopen. The unit test also relocates the directory
after admission and before creating and opening the database.

## Linux gate

The Linux gate result is pending. The same nextest filter includes the live
relocation and pre-open relocation cases on Linux, plus a Linux-only test that
checks refusal when the file bound to an open request has been replaced.
