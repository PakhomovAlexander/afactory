#!/usr/bin/env bash
# Provisioner for the pre-baked macOS `macos-release` VM image (Blocker B5).
# Installs pinned Rust, cargo-nextest (SHA-256 verified), sccache, minisign,
# Python 3.13, and verifies Xcode Command Line Tools, leaving zero credentials
# or stale Cargo caches in the resulting immutable VM image.
set -euo pipefail

: "${RUST_TOOLCHAIN:=1.88.0}"
: "${NEXTEST_VERSION:=0.9.132}"
: "${NEXTEST_SHA256:=6ce5c844ae3cdac3f6f42fd86bf71a8bf99aecd76bab9f6743c808223d31fad1}"
: "${SCCACHE_VERSION:=0.19.0}"
: "${PYTHON_VERSION:=3.13}"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "provision.sh must run inside a macOS VM" >&2
  exit 1
fi

# 1. Verify Xcode Command Line Tools are installed and functional.
xcode-select -p
xcrun --find clang
xcrun --find ld

# 2. Ensure Homebrew environment is active.
if [ -x /opt/homebrew/bin/brew ]; then
  eval "$(/opt/homebrew/bin/brew shellenv)"
fi
command -v brew >/dev/null

# 3. Install pinned Python and minisign.
export HOMEBREW_NO_AUTO_UPDATE=1
export HOMEBREW_NO_ANALYTICS=1
brew install "python@${PYTHON_VERSION}" minisign
brew link --overwrite --force "python@${PYTHON_VERSION}" || true

# 4. Install rustup (if absent) and exact pinned Rust toolchain.
if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 --fail --silent --show-error https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain none --profile minimal
fi
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
rustup toolchain install "$RUST_TOOLCHAIN" \
  --profile minimal \
  --component clippy,rustfmt \
  --target aarch64-apple-darwin
rustup default "$RUST_TOOLCHAIN"

# 5. Install cargo-nextest verified by exact SHA-256.
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
archive="cargo-nextest-${NEXTEST_VERSION}-universal-apple-darwin.tar.gz"
curl --fail --location --retry 3 --max-time 180 \
  "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST_VERSION}/${archive}" \
  --output "${stage}/${archive}"
(cd "$stage" && printf '%s  %s\n' "$NEXTEST_SHA256" "$archive" | shasum -a 256 -c -)
tar -xzf "${stage}/${archive}" -C "$stage" cargo-nextest
sudo install -m 0755 "${stage}/cargo-nextest" /usr/local/bin/cargo-nextest

# 6. Install pinned sccache and expose outside CARGO_HOME.
cargo install --locked sccache --version "$SCCACHE_VERSION"
sudo install -m 0755 "$HOME/.cargo/bin/sccache" /usr/local/bin/sccache

# 7. Clean temporary caches so the base VM image carries zero credentials or bloat.
rm -rf "$HOME/.cargo/registry" "$HOME/.cargo/git" "$HOME/.cache/sccache"
brew cleanup --prune=all || true

# 8. Final pinned version verification gate.
rustc --version | grep "^rustc ${RUST_TOOLCHAIN} "
cargo clippy --version
cargo fmt --version
/usr/local/bin/cargo-nextest --version | grep "${NEXTEST_VERSION}"
/usr/local/bin/sccache --version | grep "${SCCACHE_VERSION}"
minisign -v
"/opt/homebrew/opt/python@${PYTHON_VERSION}/bin/python${PYTHON_VERSION}" --version | grep "Python ${PYTHON_VERSION}\."
echo "macos-release base image verification: PASS"
