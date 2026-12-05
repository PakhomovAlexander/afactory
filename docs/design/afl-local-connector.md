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
replayed Git tree ID before checking. It materializes the staged file bytes and
removes the temporary Git metadata before launching the check. The caller
selects a named profile. The host fixes the executable and arguments and may
provide a pinned, read-only Cargo cache for offline checks. Linux uses
Bubblewrap's isolated filesystem, network and PID namespaces. macOS uses a
no-network Seatbelt profile with only the executable, system runtime, writable
overlay and optional read-only cache accessible. macOS profiles run a single
process. All commands share the call's deadline and cancellation, and each
call disposes of its overlay after settlement.
