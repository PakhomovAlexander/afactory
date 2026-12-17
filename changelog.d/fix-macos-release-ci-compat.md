---
kind: fixed
---
Fix macOS full-profile release CI compatibility for `minisign` 2.x (`-E` / `-x SHA256SUMS.minisig`), Homebrew dynamically linked `@rpath/libnode` detection in `kimi_cli_cases::confined_node`, `AF_REQUIRE_OVERLAY_CONFINEMENT` guarding in `bench_harness_adapter_*` tests, and deterministic Windows MSVC `/Brepro` linking for `afl-native-reference`.
