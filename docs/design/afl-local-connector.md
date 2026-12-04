# AFL local connector

The `af-connector` library uses the sealed `af-extension` transport to run one
admitted agent call. The host selects the executable and declares the available
operations with typed descriptors and argument and result schemas. The executable
receives `--rpc-fd 0` and inherits one end of a private Unix-domain stream socket
at descriptor zero. The inherited socket and launch nonce bind the channel to
this launch. The original `af-extension` entry point uses anonymous stdin and
stdout pipes.

Frames carry a four-byte big-endian length and one JSON document, with a 1 MiB
limit in each direction. The agent returns its protocol identifiers and the launch
nonce in its hello before receiving any call arguments. The host validates the
result against the declared schema and byte limit.

The Linux launcher requires Bubblewrap at `/usr/bin/bwrap` with network and PID
namespace isolation and nested user namespaces disabled. The macOS launcher
requires the system Perl and Seatbelt profile loader and denies networking and
process creation in the agent. The launcher clears the environment. Failure to
enter confinement prevents dispatch. The connector uses one process per call with
a host deadline and process-group termination on cancellation.

A host-issued permit authorizes one exact HTTPS GET for the admitted read-only
operation and resource. The agent can request consumption only by presenting its
opaque handle. The host connects to the pinned address with TLS for the declared
hostname, takes no headers or URL from the agent, and follows no redirects.
Permit replay and unissued handles are denied. Remote error responses remain
outside the agent protocol. Agent-authored error text passes through `af-redact`.

A broker artifact stream supplies bounded bytes only for a mount declared on
the call. The host verifies the byte length and SHA-256 digest before launch
and services each admitted artifact reference at most once.

For native mounts, the host supplies already opened regular files held immutable
for the call. It checks descriptor access mode, size and digest before dispatch.
When a call declares any native mounts, a one-byte `M` marker carrying the ordered
`SCM_RIGHTS` descriptors follows the call frame. A worker reads the frame without
buffering past it, then receives the descriptors in `ancillary_index` order with
`receive_descriptors`. The child receives no host pathname for these mounts.

The connector currently accepts pure and read-only subprocess operations.
It rejects `@std/agent.run@1` before starting a subprocess, including when a
custom operation table declares that name. The Unix socket's permit callback
can consume one exact HTTPS GET, which cannot carry a provider inference request.
A provider route requires a host-verified pinned harness and signed authority for
the exact inference operation and resource, with authentication confined to the
host broker.

The legacy Task adapters use Codex `exec`, Claude stream JSON, a Pi SDK host
with a selected auth context, and Antigravity stream JSON. The existing Codex
app-server and Antigravity ACP paths probe readiness and discover models.
Wiring provider inference through AFL requires a confined inference transport
for each route. Overlay execution, patch sealing and reconcilable mutations
also remain unavailable. Each platform requires independent execution of the
confinement probes before qualification.
