# macOS `macos-release` Pre-Baked VM Image

This directory defines the immutable Tart/Orka Packer base image for dedicated
Apple Silicon `macos-release` runners (Blocker B5).

## Pinned Tools Baked Into the Image

Every tool is installed by exact pinned version and SHA-256 digest (no unpinned
Homebrew installs):

- **Xcode Command Line Tools** (`xcode-select -p`, `clang`, `ld`)
- **Rust toolchain**: `1.88.0` (`clippy`, `rustfmt`, `aarch64-apple-darwin`) matching `rust-toolchain.toml`
- **cargo-nextest**: `0.9.132` (SHA-256 verified against `scripts/install-nextest.sh`)
- **sccache**: `0.19.0` matching `.github/workflows/validate.yml`
- **minisign**: exact pinned release archive verified by `minisign_sha256`
- **Python**: exact pinned `3.13.x` official universal2 `.pkg` verified by `python_pkg_sha256`

## Building & Publishing by Immutable Digest

Pass an immutable digest-pinned Tart base image and the verified SHA-256 digests
for the pinned Python and minisign installers (never floating tags):

```sh
packer init scripts/macos-image/packer.pkr.hcl
packer validate \
  -var 'base_image=ghcr.io/cirruslabs/macos-sequoia-xcode@sha256:<64-hex>' \
  -var 'python_version=3.13.<patch>' \
  -var 'python_pkg_sha256=<64-hex>' \
  -var 'minisign_version=<version>' \
  -var 'minisign_sha256=<64-hex>' \
  scripts/macos-image/packer.pkr.hcl
packer build \
  -var 'base_image=ghcr.io/cirruslabs/macos-sequoia-xcode@sha256:<64-hex>' \
  -var 'python_version=3.13.<patch>' \
  -var 'python_pkg_sha256=<64-hex>' \
  -var 'minisign_version=<version>' \
  -var 'minisign_sha256=<64-hex>' \
  -var 'image_name=afactory-macos-release-<git-sha>' \
  scripts/macos-image/packer.pkr.hcl
```

After building, push the Tart OCI artifact to the private registry and record its
immutable `@sha256:` digest in the runner pool configuration. Never run untrusted PR
workloads on `macos-release` VMs without full ephemeral disk wipe and reprovisioning.
