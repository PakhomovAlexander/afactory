# macOS `macos-release` Pre-Baked VM Image

This directory defines the immutable Tart/Orka Packer base image for dedicated
Apple Silicon `macos-release` runners (Blocker B5).

## Pinned Tools Baked Into the Image

- **Xcode Command Line Tools** (`xcode-select -p`, `clang`, `ld`)
- **Rust toolchain**: `1.88.0` (`clippy`, `rustfmt`, `aarch64-apple-darwin`) matching `rust-toolchain.toml`
- **cargo-nextest**: `0.9.132` (SHA-256 verified against `scripts/install-nextest.sh`)
- **sccache**: `0.19.0` matching `.github/workflows/validate.yml`
- **minisign**: signature verification & signing
- **Python**: `3.13`

## Building & Publishing by Immutable Digest

Pass an immutable digest-pinned Tart base image (never a floating tag):

```sh
packer init scripts/macos-image/packer.pkr.hcl
packer validate \
  -var 'base_image=ghcr.io/cirruslabs/macos-sequoia-xcode@sha256:<64-hex>' \
  scripts/macos-image/packer.pkr.hcl
packer build \
  -var 'base_image=ghcr.io/cirruslabs/macos-sequoia-xcode@sha256:<64-hex>' \
  -var 'image_name=afactory-macos-release-<git-sha>' \
  scripts/macos-image/packer.pkr.hcl
```

After building, push the Tart OCI artifact to the private registry and record its
immutable `@sha256:` digest in the runner pool configuration. Never run untrusted PR
workloads on `macos-release` VMs without full ephemeral disk wipe and reprovisioning.
