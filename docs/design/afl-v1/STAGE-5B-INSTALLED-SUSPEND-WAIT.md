# Stage 5B installed suspend-wait coverage

The targeted repair addresses the installed CLI demonstration requested in #1389 comment
7685361315. Review `afl-v016-5b-codex-repair-14-full-e94686875405` recorded
`changes_requested` after the kernel and Markdown gates passed. Bugs review had no findings.
Correctness identified the demonstration gap in `crates/af/src/lang/lifecycle/tests.rs:3424`.
The private run cited in #1389 comment 7685873133 is prior evidence on `e94686875405`.

## Reproduce on Linux

Use a host that permits nested unprivileged Bubblewrap confinement and TCP on private loopback.
The early-callback case also uses Linux pidfds and observes the confined connector's stopped
state in the test runner's `/proc`.
The tests put disposable, signed host admission under `/etc/af` inside private user, PID and
mount namespaces and use a fresh home and run store for each case. The private PID namespace
lets Bubblewrap mount a fresh `/proc` where the nested launcher can write its UID map. A private
tmpfs at `/tmp` provides writable scratch for the nested launcher. The outer CLI fixture retains
`CAP_SETFCAP` within its disposable user namespace because mapping that namespace's UID 0 into
the nested user namespace requires it. The confined connector launches with all capabilities
dropped. Each CLI invocation uses the installed production executable and samples its own live
boot and UTC clocks. The separate gateway test
process serves real HTTP over loopback using `GatewayService` and the documented `TestClock`
sampled from the guest wall clock for each request. This fixture supports a guest without NTP
and supplies no clock-synchronization evidence.

Run the following from the repository root with the pinned Rust toolchain, `cc`, Bubblewrap and
nextest.

```bash
set -euo pipefail
cargo build --locked --bin af
prefix="$(mktemp -d)"
trap 'rm -rf -- "$prefix"' EXIT
install -D -m 0755 target/debug/af "$prefix/bin/af"
export AF_SUSPEND_WAIT_INSTALLED_AF="$prefix/bin/af"
cargo nextest list --locked -p af-gateway --test gateway --message-format json > "$prefix/nextest.json"
AF_SUSPEND_WAIT_GATEWAY_TEST="$(python3 -I -c '
import json, sys
print(json.load(sys.stdin)["rust-suites"]["af-gateway::gateway"]["binary-path"])
' < "$prefix/nextest.json")"
export AF_SUSPEND_WAIT_GATEWAY_TEST
sha256sum target/debug/af "$AF_SUSPEND_WAIT_INSTALLED_AF" "$AF_SUSPEND_WAIT_GATEWAY_TEST"
export AF_REQUIRE_OVERLAY_CONFINEMENT=1
cargo nextest run --workspace --locked --bin af --profile ci --no-tests fail --run-ignored only \
  -E 'binary_id(=af::bin/af) & test(/^lang::lifecycle::tests::effects::installed_suspend_wait::(completed|pending_then_resume|callback_before_parking|timeout_runs_hook)$/)' \
  --success-output final
```

The four selected tests are registered as namespace-dependent tests. The gateway process helper
is separately registered. It binds a private loopback listener and submits real signed HTTP
requests to that listener.
To run one case independently, replace the parenthesized alternation in the filter with its
test suffix from the table below. Once selected, every case fails if a prerequisite is unavailable.
The test output records the reference connector hash and each completed case's durable state
assertions.

| Test suffix | Assertions |
| --- | --- |
| `completed` | The confined reference connector supplies the output synchronously with zero callbacks. |
| `pending_then_resume` | A successful start parks. The gateway rejects a bad signature, accepts the signed callback and reopens its database in a new process. A separate CLI invocation resumes the run and returns the callback output. |
| `callback_before_parking` | The connector stops after receiving `suspend/initiate`. HTTP 202 and read-only database inspection establish durable callback acceptance while the wait is `initiating` with a null suspend deadline. The test resumes the connector, which sends a valid `suspend/pending` reply. The original signed start returns the callback output. The stored suspend deadline proves the pending handshake ran before completion. |
| `timeout_runs_hook` | A successful start parks. Resume follows the recorded boot-time deadline, escalates with `suspend_wait_timeout` and checkpoints `on_timeout` once. |

All four cases check the durable launch, the single charge of 7 microusd and 3 tokens, the
settled obligation and its single cleanup checkpoint after replay. Callback cases also check that
redelivery after gateway restart returns the original acknowledgement and leaves exactly one
callback row and one redelivery row.

## Pre-repair worker evidence

The worker built the production debug binaries with
`cargo build --locked --bin af --bin af-gateway --offline` and used
`install -D -m 0755 target/debug/af "$prefix/bin/af"` for the disposable CLI prefix.
The build and installed CLI both hashed to
`4eda2998579f4012117cd8555ba6d92ab48de4f76a5f7102e0471e68aa0133cc`.
The installed CLI path was `target/stage5b-install/bin/af`. The gateway service fixture
from the nextest inventory was `target/debug/deps/gateway-86e34bf2af6e69fb`, with SHA-256
`98cadcce5438be03b16f55da7ca69487093af1c3ff852aac38a2d7bb470c572a`.
The installed executable ran `lang pkg lock` and `lang compile` in the private namespace.
All four nextest selections verified signed trust, pinned the compiled workflow and issued a
requester challenge. Each failed at the required confinement check, before signed start.
The per-case assertions in the table above require a qualifying runner.

| Selected test | Worker outcome |
| --- | --- |
| `completed` | Failed at required confinement |
| `pending_then_resume` | Failed at required confinement |
| `callback_before_parking` | Failed at required confinement |
| `timeout_runs_hook` | Failed at required confinement |

The required-confinement run exited 100 with 0 passed, 4 failed, 0 selected tests ignored
and 926 skipped by the filter. The existing runtime-store, gateway signature and dependency
isolation selection passed in a private user and mount namespace with 3 passed, 0 failed,
0 selected tests ignored and 951 skipped by the filter, exit 0. That selection exercised
the existing compatibility fixture under this worker's confinement fallback.

The pre-repair worker returned `EPERM` when creating IPv4 TCP and `NETLINK_ROUTE` sockets. Bubblewrap
reports `loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted`. The
separate gateway fixture also exited 101 at bind with `EPERM`. The four installed-binary
paths require a qualifying runner. Keep the kernel and Markdown gates,
independent bugs and correctness review, and evaluation on the targeted repair route.

## Repair worker evidence

With Rust 1.88.0, `cargo build --locked --bin af --offline` exited 0.
`install -D -m 0755 target/debug/af "$prefix/bin/af"` exited 0 with
`prefix` set to the disposable `target/stage5b-install` directory. Both `target/debug/af`
and `target/stage5b-install/bin/af` had SHA-256
`4578dca49d6874724b17fefb71a678987c0ed358ea001c90957ec5779afe815a`.
The `cargo nextest list` command above used the offline Cargo cache and selected
`target/debug/deps/gateway-f115e7682ad56714`, SHA-256
`9fc9402d3779357a423528d0a7b3510c224f249c4c035b80158b557883a51177`.

Both reference connector variants compiled with `cc -Wall -Wextra -Werror`. A framed
socket-pair smoke test in a private user and PID namespace observed the early variant
stopped with an empty response stream. The connector returned `suspend/pending` after
`SIGCONT` via its pidfd and exited 0.

The user and mount namespace probe exited 0. The required Bubblewrap probe exited 1
when creating its `NETLINK_ROUTE` socket. A separate IPv4 loopback probe also exited 1
at socket creation with `EPERM`. Running `suspend_wait_ingress_process` directly with a
disposable database failed at bind with `EPERM` and exited 101 with 0 passed, 1 failed,
0 ignored and 23 filtered out.

The exact four nextest selections above ran with `AF_REQUIRE_OVERLAY_CONFINEMENT=1`.
Each used the installed production CLI to pin the compiled workflow and issue a requester
challenge, which the test signed. Each then failed the required Bubblewrap check before
signed start.

| Selected test | Repair worker outcome |
| --- | --- |
| `completed` | Failed at required confinement before the connector ran |
| `pending_then_resume` | Failed at required confinement before signed start or resume |
| `callback_before_parking` | Failed at required confinement before signed start or callback delivery |
| `timeout_runs_hook` | Failed at required confinement before signed start or timeout |

Nextest exited 100 with 0 passed, 4 failed, 0 selected tests ignored and 926 skipped by
the filter. It reported reference connector SHA-256 values of
`74fe0fe2ccaa98022c071b05687b0f7e91647e10ec8f17d3fb26ac610b7dabed` for completed,
pending and timeout, and `8f38f1967b50f4a51601788f5f765109a77891deebcfaed262f5a12544ba0a66`
for the early-callback binary with this run's process marker. The durable state, accounting,
cleanup, replay and redelivery assertions in the installed-binary tests still require a
qualifying runner. The production CLI retained its live clock, and only the isolated gateway
fixture was configured with `TestClock`.

## 5B15 qualifying-host result and private control

Task 5B15 on `1058bee07787` ended `changes_requested`. Bugs and correctness each recorded a
blocker for the missing installed demonstration, and correctness recorded a major for the
pre-park pending handshake. The kernel and Markdown gates passed. On the qualifying Linux host,
the outer `can_confine` probe passed, but all four installed examples returned
`ConfinementUnavailable` at signed start before connector negotiation. The CLI fixture's
read-only `/proc` bind prevented the nested UID map. [Issue #1389, comment 7688478323][5b15].

The private test-only control on control-01 used the same installed CLI and gateway binaries
as the failing run. With private PID, procfs and temporary mounts and namespace-scoped mapping
authority, `completed`, `pending_then_resume`, `callback_before_parking` and `timeout_runs_hook`
passed in 5.82 seconds with 4 passed, 0 failed and 0 ignored. The separate on-seal installed run
on control-01 is required before full review of this candidate. The 5B15 verdict and findings
remain on record. [Issue #1389, comment 7688478323][5b15].

[5b15]: https://github.com/PakhomovAlexander/afactory/issues/1389#issuecomment-7688478323
