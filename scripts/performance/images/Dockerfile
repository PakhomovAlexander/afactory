# Toolchain source is the verified linux/amd64 manifest, not a mutable tag.
FROM rust:1.88.0-bookworm@sha256:4727898c104ecd2e22d780925832502faee9fe4e70581b8572af081370b315a0 AS gnu
RUN apt-get update && apt-get install -y --no-install-recommends python3 strace linux-perf \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add rustfmt clippy \
    && rustc --version | grep '^rustc 1.88.0 '
# Samples have private homes and the builder mounts its Cargo cache at /cargo.
# Tools remain installed outside both; the image never contains repository credentials.
ENV RUSTUP_HOME=/usr/local/rustup

FROM gnu AS musl
RUN rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
    && cargo install --locked cargo-zigbuild --version 0.23.4 \
    && curl --fail --location --retry 3 --max-time 180 \
       https://ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz -o /tmp/zig.tar.xz \
    && echo '02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239  /tmp/zig.tar.xz' | sha256sum -c - \
    && mkdir /opt/zig && tar -xJf /tmp/zig.tar.xz --strip-components=1 -C /opt/zig \
    && rm /tmp/zig.tar.xz \
    && ln -s /opt/zig/zig /usr/local/bin/zig \
    && test "$(zig version)" = 0.15.2 \
    && cargo-zigbuild --version | grep '0.23.4' \
    && mkdir -p /opt/af-perf-tools/bin \
    && ln -s "$(command -v cargo-zigbuild)" /opt/af-perf-tools/bin/cargo-zigbuild \
    && ln -s /opt/zig/zig /opt/af-perf-tools/bin/zig \
    && test "$(/opt/af-perf-tools/bin/zig version)" = 0.15.2 \
    && /opt/af-perf-tools/bin/cargo-zigbuild --version | grep '0.23.4'
# One directory holds both shipping tools for an executor's zigbuild_bin (ADR-0266); the
# cargo bin and /usr/local/bin paths above stay as they were.

FROM musl AS ci-linux
RUN apt-get update && apt-get install -y --no-install-recommends \
        minisign \
        bubblewrap \
        apparmor-profiles \
        openssh-client \
        openssh-server \
        qemu-user-static \
        ca-certificates \
        curl \
        git \
    && rm -rf /var/lib/apt/lists/* \
    && curl --fail --location --retry 3 --max-time 180 \
       https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.132/cargo-nextest-0.9.132-x86_64-unknown-linux-gnu.tar.gz \
       -o /tmp/cargo-nextest.tar.gz \
    && echo 'e22f14ecaff5519dbfe521e8717d64e9989648bddc23eb1f71bb0053518a52e7  /tmp/cargo-nextest.tar.gz' | sha256sum -c - \
    && tar -xzf /tmp/cargo-nextest.tar.gz -C /usr/local/bin cargo-nextest \
    && chmod 0755 /usr/local/bin/cargo-nextest \
    && rm -f /tmp/cargo-nextest.tar.gz \
    && cargo install --locked sccache --version 0.19.0 \
    && install -m 0755 "$(command -v sccache)" /usr/local/bin/sccache \
    && rm -rf /usr/local/cargo/registry /usr/local/cargo/git \
    && rustc --version | grep '^rustc 1.88.0 ' \
    && cargo-nextest --version | grep '0.9.132' \
    && sccache --version | grep '0.19.0' \
    && test "$(zig version)" = 0.15.2 \
    && cargo-zigbuild --version | grep '0.23.4' \
    && minisign -v \
    && bwrap --version \
    && qemu-aarch64-static --version
