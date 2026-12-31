#!/usr/bin/env bash
# Provisioner for the pre-baked macOS `macos-release` VM image (Blocker B5).
# Installs pinned Rust, cargo-nextest, sccache, minisign, and Python 3.13.x
# using exact versions and SHA-256 verified release artifacts (no unpinned
# Homebrew installs), and verifies Xcode Command Line Tools while leaving zero
# credentials or stale Cargo caches in the resulting immutable VM image.
set -euo pipefail

: "${RUST_TOOLCHAIN:=1.88.0}"
: "${RUSTUP_VERSION:?RUSTUP_VERSION must pin an exact rustup release}"
: "${RUSTUP_INIT_SHA256:?RUSTUP_INIT_SHA256 must supply the 64-hex SHA-256 of rustup-init for aarch64-apple-darwin}"
: "${NEXTEST_VERSION:=0.9.132}"
: "${NEXTEST_SHA256:=6ce5c844ae3cdac3f6f42fd86bf71a8bf99aecd76bab9f6743c808223d31fad1}"
: "${SCCACHE_VERSION:=0.19.0}"
: "${SCCACHE_SHA256:?SCCACHE_SHA256 must supply the 64-hex SHA-256 of sccache-v\${SCCACHE_VERSION}-aarch64-apple-darwin.tar.gz}"
: "${PYTHON_VERSION:?PYTHON_VERSION must pin an exact 3.13.x release}"
: "${PYTHON_PKG_SHA256:?PYTHON_PKG_SHA256 must supply the 64-hex SHA-256 of python-\${PYTHON_VERSION}-macos11.pkg}"
: "${MINISIGN_VERSION:?MINISIGN_VERSION must pin an exact minisign release}"
: "${MINISIGN_SHA256:?MINISIGN_SHA256 must supply the 64-hex SHA-256 of minisign-\${MINISIGN_VERSION}-macos.zip}"

case "$SCCACHE_VERSION" in
  *[!0-9.]*|""|.*|*.)
    echo "SCCACHE_VERSION must be a pinned numeric semver release, got '$SCCACHE_VERSION'" >&2
    exit 1
    ;;
esac

case "$SCCACHE_SHA256" in
  *[!0-9a-f]*)
    echo "SCCACHE_SHA256 must be a 64-hex lowercase SHA-256 digest" >&2
    exit 1
    ;;
esac
if [ "${#SCCACHE_SHA256}" -ne 64 ]; then
  echo "SCCACHE_SHA256 must be a 64-hex lowercase SHA-256 digest" >&2
  exit 1
fi

if [ "$(uname -s)" != "Darwin" ]; then
  echo "provision.sh must run inside a macOS VM" >&2
  exit 1
fi

case "$PYTHON_VERSION" in
  3.13.*) ;;
  *) echo "PYTHON_VERSION must be a pinned 3.13.x release, got '$PYTHON_VERSION'" >&2; exit 1 ;;
esac

case "$RUSTUP_VERSION" in
  *[!0-9.]*|""|.*|*.)
    echo "RUSTUP_VERSION must be a pinned numeric release, got '$RUSTUP_VERSION'" >&2
    exit 1
    ;;
esac

case "$RUSTUP_INIT_SHA256" in
  *[!0-9a-f]*)
    echo "RUSTUP_INIT_SHA256 must be a 64-hex lowercase SHA-256 digest" >&2
    exit 1
    ;;
esac
if [ "${#RUSTUP_INIT_SHA256}" -ne 64 ]; then
  echo "RUSTUP_INIT_SHA256 must be a 64-hex lowercase SHA-256 digest" >&2
  exit 1
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

# 1. Verify Xcode Command Line Tools are installed and functional.
xcode-select -p
xcrun --find clang
xcrun --find ld

# 2. Install exact pinned Python 3.13.x from python.org verified by SHA-256.
python_pkg="python-${PYTHON_VERSION}-macos11.pkg"
curl --proto '=https' --tlsv1.2 --fail --location --retry 3 --max-time 300 \
  "https://www.python.org/ftp/python/${PYTHON_VERSION}/${python_pkg}" \
  --output "${stage}/${python_pkg}"
(cd "$stage" && printf '%s  %s\n' "$PYTHON_PKG_SHA256" "$python_pkg" | shasum -a 256 -c -)
sudo installer -pkg "${stage}/${python_pkg}" -target /
python_bin="/Library/Frameworks/Python.framework/Versions/3.13/bin/python3"
sudo ln -sf "$python_bin" /usr/local/bin/python3

# 3. Install exact pinned minisign macOS release verified by SHA-256.
minisign_zip="minisign-${MINISIGN_VERSION}-macos.zip"
curl --proto '=https' --tlsv1.2 --fail --location --retry 3 --max-time 180 \
  "https://github.com/jedisct1/minisign/releases/download/${MINISIGN_VERSION}/${minisign_zip}" \
  --output "${stage}/${minisign_zip}"
(cd "$stage" && printf '%s  %s\n' "$MINISIGN_SHA256" "$minisign_zip" | shasum -a 256 -c -)
mkdir -p "${stage}/minisign-extract"
ditto -xk "${stage}/${minisign_zip}" "${stage}/minisign-extract"
minisign_bin="$(find "${stage}/minisign-extract" -type f -name minisign | head -n 1)"
test -n "$minisign_bin"
sudo install -m 0755 "$minisign_bin" /usr/local/bin/minisign

# 4. Install rustup (if absent) from SHA-256 verified rustup-init and exact pinned Rust toolchain.
export PATH="$HOME/.cargo/bin:/usr/local/bin:$PATH"
if ! command -v rustup >/dev/null 2>&1; then
  rustup_init="rustup-init"
  curl --proto '=https' --tlsv1.2 --fail --retry 3 --max-time 180 \
    "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/aarch64-apple-darwin/${rustup_init}" \
    --output "${stage}/${rustup_init}"
  (cd "$stage" && printf '%s  %s\n' "$RUSTUP_INIT_SHA256" "$rustup_init" | shasum -a 256 -c -)
  chmod 0755 "${stage}/${rustup_init}"
  "${stage}/${rustup_init}" -y --default-toolchain none --profile minimal --no-modify-path
fi
rustup toolchain install "$RUST_TOOLCHAIN" \
  --profile minimal \
  --component clippy,rustfmt \
  --target aarch64-apple-darwin
rustup default "$RUST_TOOLCHAIN"

# 5. Install cargo-nextest verified by exact SHA-256.
archive="cargo-nextest-${NEXTEST_VERSION}-universal-apple-darwin.tar.gz"
curl --proto '=https' --tlsv1.2 --fail --location --retry 3 --max-time 180 \
  "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST_VERSION}/${archive}" \
  --output "${stage}/${archive}"
(cd "$stage" && printf '%s  %s\n' "$NEXTEST_SHA256" "$archive" | shasum -a 256 -c -)
tar -xzf "${stage}/${archive}" -C "$stage" cargo-nextest
sudo install -m 0755 "${stage}/cargo-nextest" /usr/local/bin/cargo-nextest

# 6. Install exact pinned sccache release archive verified by SHA-256.
sccache_dir="sccache-v${SCCACHE_VERSION}-aarch64-apple-darwin"
sccache_archive="${sccache_dir}.tar.gz"
curl --proto '=https' --tlsv1.2 --fail --location --retry 3 --max-time 180 \
  "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/${sccache_archive}" \
  --output "${stage}/${sccache_archive}"
(cd "$stage" && printf '%s  %s\n' "$SCCACHE_SHA256" "$sccache_archive" | shasum -a 256 -c -)
tar -xzf "${stage}/${sccache_archive}" -C "$stage" "${sccache_dir}/sccache"
sudo install -m 0755 "${stage}/${sccache_dir}/sccache" /usr/local/bin/sccache

# 7. Clean temporary caches so the base VM image carries zero credentials or bloat.
rm -rf "$HOME/.cargo/registry" "$HOME/.cargo/git" "$HOME/.cache/sccache"

# 8. Final pinned version verification gate.
rustc --version | grep "^rustc ${RUST_TOOLCHAIN} "
cargo clippy --version
cargo fmt --version
/usr/local/bin/cargo-nextest --version | grep "${NEXTEST_VERSION}"
/usr/local/bin/sccache --version | grep -E "^sccache ${SCCACHE_VERSION//./\\.}([[:space:]]|$)"
/usr/local/bin/minisign -v | grep "minisign ${MINISIGN_VERSION}"
/usr/local/bin/python3 --version | grep "^Python ${PYTHON_VERSION}$"
echo "macos-release base image verification: PASS"
