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

## Local checks and sealing

The trusted host can install an `Overlay` on the connector with admitted descriptors
for the following operations. These calls use `Connector::invoke_with_descriptors`.
The host pins the SHA-256 of a self-contained Git pack containing the base commit
and the full SHA-1 of that commit. Every call names that base pack as its admitted
resource and supplies it in the read-only `base_tree` descriptor. The descriptor's
`artifact_ref` and digest both name the exact bytes. The host selects the Git
executable, approved repository-relative file paths, and available check profiles.
The local tools refuse all network permits and broker mounts.

| Operation | Arguments | Result |
| --- | --- | --- |
| `@std/exec.run@1` | `tree_ref`, `profile` | `passed`, `exit_code` |
| `@af/git.apply_patch@1` | `base_tree_ref`, `base_sha`, `patch_ref` | `patch_ref`, `tree_ref` |
| `@af/git.seal_snapshot@1` | `base_tree_ref`, `base_sha`, `patch_ref` | `base_sha`, `commit_sha`, `tree_ref`, `diff_ref`, `diff_digest`, `changed_paths` |

Apply takes a second read-only descriptor named `patch`, with the digest and
artifact reference of the supplied patch. It can start from the original base or
a tree previously produced within the same overlay scope. Git stages the patch
in a temporary repository. The connector checks exact path membership against
the actual index and creates a deterministic commit with the pinned base as
its parent. Apply returns the cumulative binary diff as its patch artifact.
Seal accepts the original base and a retained patch reference, replays it in a
fresh repository and returns the cumulative change and its approval inputs.
Both return SHA-256 references to immutable artifacts scoped to the connector.
`Connector::overlay_artifact` retrieves their bytes for host storage. The tree
artifact binds the base pack, base commit, result tree and commit, cumulative
diff and changed paths. These outputs carry candidate evidence for a later
decision. The local tools have no publication operation.

Exec rebuilds the selected tree in its own disposable overlay and verifies the
replayed Git tree ID before checking. It materializes the staged file bytes in a
separate worktree. The check receives that worktree as its working directory with
a fresh offline environment. The Git setup directory and its environment stay
with the setup commands. The caller selects a named profile. The host fixes the
executable and arguments and may provide a pinned, read-only Cargo cache at
`CARGO_HOME`. Linux uses Bubblewrap's isolated filesystem, network and PID
namespaces. Only the host-selected Git commands receive an individual device bind
of `/dev/urandom` for Git's temporary files. Bubblewrap applies `nodev` when
remounting the device read-only, which prevents Git from opening it. macOS uses a
no-network Seatbelt profile with the executable, system runtime, writable
overlay and optional read-only cache. The profile grants metadata lookup on the
ancestors of those directories and read-write access to the literal `/dev/null`
device for Git. macOS profiles run a single process and must declare the actual
executable. For example, declare `/bin/bash` directly for a Bash check, since the
system `/bin/sh` launcher delegates to another executable. All commands share the
call's deadline and cancellation, and each call disposes of its overlay after
settlement.

## Authenticated inference

`af_connector::Connector::invoke_inference` runs one admitted
`EffectClass::Inference` operation over the private Unix descriptor. The host
constructs an `InferenceChallenge` from its selected invocation and Provider
configuration. The challenge generates a fresh invocation ID, used as the RPC
launch nonce. The authority signs `InferenceGrant::signing_bytes` with Minisign.
The host calls `InferenceChallenge::authorize` with the signed grant, signature
and independently configured public key. It verifies exact equality to the
challenge before producing a single-use `InferencePermit`. The signed bytes use
the domain prefix `afl/inference-grant/1` followed by a newline and compact JSON
in the Rust grant's field order.

The grant binds the operation, resource, canonical arguments digest and harness
SHA-256 to the selected Provider, exact HTTPS hostname, address, port and path,
and Provider environment digest. The host supplies the digest of its admitted
Provider environment and keeps the selected executable immutable throughout
launch. The connector checks the harness bytes when admitting the invocation.
The grant pins model and effort, caps request bytes, response bytes and output
tokens, and authorizes one attempt before the signed deadline. The invocation's
own timeout can shorten the deadline.

The harness sends `req.inference` with the opaque permit handle and a typed
request containing model, effort, role-tagged text messages and a maximum output
token count. The broker compares this request to the grant and consumes the
handle before dispatch. It sends `inference/result` with the actual response bytes
and observed or explicitly unknown usage. Responses over the limit and
transport errors produce closed status replies. An inference invocation needs a
successful broker response before the connector accepts its final result.
The [local schema](../../crates/af-extension/protocol/inference-v1.schema.json)
records the grant and the new messages. Frame limits, signature checks, budgets
and exact binding comparisons are enforced by the host.

`InferenceTransport` is the host composition interface for an existing HTTP or
SDK transport. It receives the verified binding, typed request, cancellation
flag and deadline. The adapter owns credentials and must use the bound route,
cap reads, suppress credential material and honor cancellation on all paths.
`HttpsInference` executes a single authenticated JSON POST to an endpoint that
accepts this request shape. It uses TLS verification for the signed hostname
and routes to the signed address. It disables ambient curl configuration and
proxies, follows no redirects and supplies credentials over private subprocess
stdin. The generic transport returns successful response bytes with unknown usage.
A host protocol adapter can use the same HTTPS POST boundary and decode usage
from its provider protocol. Provider transport diagnostics stay in the host.

The local fixture uses a native child and a disposable host-owned Unix protocol
service. It checks the exact authenticated request, the service's one commit,
actual response bytes, stale and consumed permit denial, and cancellation while
the response is pending. When a surrounding sandbox blocks nested confinement,
the independent socket fixture still exercises the broker and the native
launcher probe reports its refusal. On a host with native confinement, set
`AF_REQUIRE_OVERLAY_CONFINEMENT=1` to require both the real inference exchange
and the real Git overlay checks. The inference fixture uses zero live Providers.

The original pure and read-only calls retain their ABI. Unbound
`@std/agent.run@1` is refused before subprocess launch, including when a custom
operation table declares that name. The `af` crate composes the one-turn Codex
Responses and Pi Kimi Chat Completions routes. The Codex route sends one
structured-output request and extracts the typed result from the completed SSE
event. The host forwards a completed event containing
only the result and carries observed token counts in the broker's typed usage
field. The broker screens the forwarded result for credential material. The
upstream wire format follows the [Responses API reference](https://developers.openai.com/api/reference/python/resources/responses/methods/create).
The Pi route confirms an assistant stop, observed usage and the stream terminator
before forwarding its JSON result and typed usage. The legacy Task adapters keep
their own protocols. See the [AFL host registry](../afl-approval.md#executing-compiled-workflows)
for the provider declarations and limits.
