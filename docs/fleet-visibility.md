# Fleet visibility

Use `af infra --json` on a fresh Mac to see whether a fleet context is configured. Get the
connection descriptor and SSH host keys from the owner through a trusted channel. The descriptor
contains public pins and reader locations. Install the management SSH identity under
`${XDG_CONFIG_HOME:-$HOME/.config}/af/fleet/credentials/<ref>`. This entry can link to your private
identity file or to a public identity whose private key is available in your SSH agent. Use a
restricted read-only SSH grant and keep the private key on your machine.

```sh
af infra connect --context lab --from ./lab.afcontext --credential-ref operator
af infra --context lab --json
af infra status --context lab --json
af infra allocations --context lab --json
af cluster --infra lab --json
af cluster inbox --context lab --json
```

A sole context is selected automatically. With multiple contexts, select one explicitly.
Connecting checks the pinned host and reads both management capabilities concurrently under one
30-second deadline. It reports the cause for each failed capability and saves a private binding
only after both reads succeed. Repeat the same
command to verify it again. A different descriptor or credential
reference requires a different alias. Fleet commands use the running release independently of
the current checkout. Ordinary Task and Review commands continue to use local selection.

## Owner configuration

A descriptor is a JSON [fleet context](../schemas/fleet-context-v1.json). Set `schema` to
`af/fleet-context@1`, set `scope` to the stable owner-chosen identifier, and supply `management`
with `host`, `port`, `user` and `host_key`. The pin has the OpenSSH public-key format
`<algorithm> <base64>`, omitting the comment. The optional `cluster` field accepts `absent` when
the owner confirms the cluster has yet to be initialized and otherwise defaults to `unknown`.

Authorize the management account to run only these two commands. Both are GETs. Loopback resolves
on the management host through SSH.

```text
control-api http://localhost/pools
control-api http://localhost/dynamic/allocations
```

The broker's `static` and `dynamic` lists contain VM names from resource pool membership.
It reports SSD headroom at the host level and leaves storage pool inventory unknown. Static
availability is a separate view of the same host capacity and is excluded from the host's
headroom total. Physical totals, reservations and desired footprint are unknown. A stopped
allocation remains visible and can still carry a disk charge. For example, a broker-reported
`charged.ssd_gib` of `74.50580596923828` is displayed as `80 GB disk` on the stopped VM's row.
JSON retains the charge in GiB. If the broker omits the charge, the row says “charges unknown”
and the JSON field is null. The executor remains unknown. The infrastructure view withholds any
Task hint in the management response.

### Project access

Each descriptor `origins` entry is keyed by an owner-chosen origin label. A Project operator
supplies its `target` in the same pinned SSH format and the exact `project_id` and `store_id`.
Install a separately authorized identity under
`${XDG_CONFIG_HOME:-$HOME/.config}/af/fleet/project-credentials/<context>/<origin>`.

On the origin, the Project operator binds that SSH public key to a restrictive forced command
using `authorized_keys` options `restrict,command="…"` or the equivalent server policy. Use the
absolute path to the installed af release that wrote the Store. The command and all its options
are selected by the server. An example with placeholders follows.

```sh
/path/to/af cluster origin-read --scope SCOPE --origin ORIGIN --project PROJECT_ID \
  --workspace WORKSPACE_LABEL --principal PRINCIPAL --state-home /path/to/xdg-state
```

The SSH account needs read access to the Project's registered Workspace and Task Store,
including existing SQLite WAL and shared-memory files when present. The reader captures a
private in-memory SQLite image under the native file locks. For a live WAL it uses the
commit boundary published in SQLite's shared-memory index. For a cold WAL it recovers
through the last valid commit on disk, even when a stale index file remains. The reader
leaves source bytes and permissions untouched. An active write, checkpoint, rollback
journal, inconsistent live index, or inaccessible Store can make the origin temporarily
unavailable. Retry after SQLite has finished writing or recovered the Store. Running the
command on the origin also shows the precise Project and
Store identities to put in the descriptor. For a principal separately authorized to take native
plan Decisions, add
`--allow-plan-decisions` and map `--principal` to their captured native developer identity.
An undecided, unexpired outer plan or prepared experimental child plan waiting for review can
then show a Decision. A principal with
only read access can see waiting Tasks. The native signed Decision mechanism remains in charge
of approval and rejection. The reader does not need access to the signing key.

Inbox results include Task ID, waiting phase and reason, log sequence and age, and placement when
known. Each origin authenticates independently. The caller sees an unavailable origin when current
read access cannot be established. Project observations are never cached by the client. An
origin that returns a timestamp more than five minutes old under live read authority is marked
stale and its Decisions are withheld. Discovery readiness does not indicate execution readiness.

## Proxmox lifecycle

With a connected context and an owner-configured management controller, preview the binding
and inspect the saved consent before approving it. The controller resolves the provider
credential itself. To select a different local SSH identity for the controller, use
`--credential-ref` with a reference from the fleet credentials directory. The controller
grant determines whether that identity may read inventory or apply changes.

```sh
af infra setup --context lab --provider proxmox --plan
af infra inspect --context lab "$setup_plan_id" --json
af infra setup --context lab --apply "$setup_plan_id"
af infra plan --context lab --pool general --count 1 --vcpu 2 --ram 4GiB --disk 80GiB
af infra apply --context lab "$allocation_plan_id"
af infra status --context lab --credential-ref inspector
af infra allocations --context lab --credential-ref inspector --json
af infra release --context lab "$allocation_id" --plan
af infra apply --context lab "$release_plan_id"
```

Use the exact plan IDs from the corresponding previews and the AF-owned allocation ID from
inspection. The pool name must match the active binding. Setup also accepts `--file` with a
versioned JSON or YAML manifest matching the controller's approved policy. Allocation and release
previews record consent in the management journal. Applying a release stops the VM and
retains its disk. If an apply reply is lost, inspect the plan and retry with the same ID.
The lifecycle response reports the pinned target, readiness and next action even with zero
enrolled workers. Guest preparation, cluster enrollment, fixed placement and providers other
than Proxmox are outside this controller's capabilities.

## Reading the briefing

`status` and `allocations` use the context's SSH identity to read the lifecycle journal
alongside inventory. The [linked JSON briefing](../schemas/infra-observation-v2.json) includes
both authorities and the recovery action for pending operations. If the context identity
cannot read the journal, the inventory briefing explains how to inspect it with an authorized
controller identity. Use `--credential-ref` to override the identity for the journal read.

Text and JSON render the same [briefing](../schemas/fleet-briefing-v3.json), including the next
action, its reason and its success condition. JSON reports unknown storage pool inventory as
`inventory.data.pools: null` and a known empty inventory as `inventory.data.pools: []`. Text
displays “Storage pool inventory unknown” and “No storage pools” respectively. Host-level SSD
availability is reported independently. Infrastructure and Project reads run concurrently under
one 20-second deadline per invocation. A reading whose SSH command or OpenSSH connection
attempt times out has `timed_out: true` in JSON and a deadline message on its text row. This
includes OpenSSH connection diagnostics ending in `Connection timed out` or, on macOS,
`Operation timed out`. The reading's freshness is `unavailable` and its data is null. Other
readings retain their own outcomes, and identity, protocol or access failures still determine
the next action when present.

The infrastructure cache lives under `${XDG_STATE_HOME:-$HOME/.local/state}/af/fleet-cache`.
A successful management read can refresh its per-context observation if it fits the
machine's `[storage] max_bytes` budget. Admission includes the old record and the space
needed to stage and sync its replacement. The OS account keeps one registry of roots
used by cache writers, so switching `XDG_STATE_HOME` cannot hide those records from
`af storage` or a later cache admission. The old record remains readable during staging.
Producer registries live under the OS account home regardless of `HOME` and XDG overrides.
Writers create them owner-only and restore owner access removed by a restrictive umask
on the existing directory, preserving its inode and the shared lock identity.
On macOS, a writer can restore owner read access to its registration symlink in place.
It checks the link's ownership and identity and validates the target before using it.
`af storage` and prune previews leave registry permissions alone and report unreadable
registrations as incomplete inventory. Cache admission requires complete accounting.
A cache write declines persistence while a Task or another AF storage producer holds the
account's shared producer lock. When a cache writer already holds the exclusive lock,
a producer waits through the staging and publication interval. Admission checks retained
warm keys, warm Workspaces, and installed releases across registered roots, including
when a Task has already exited or the CLI runs under different XDG roots. An unreadable
install receipt makes inventory incomplete and prevents persistence. Storage sweeps keep
releases in alternate data roots so the owning installation can apply its activation and
pin protections.
Admission resolves warm-key parent paths before measurement so a key reached through an
intermediate symlink into a counted Project Store is charged once. The walk leaves symlinks
at the key itself or within its tree unfollowed.
If a writer dies before publication, `af storage` counts the staged bytes. The next cache
write or `af storage prune --apply` can reclaim them.

Linux tmpfs admission rounds up to the maximum huge-page allocation unit. On ext4, the reservation
uses the staging directory's allocated blocks to bound the volume's cluster size and allows
for possible file mapping and attribute allocations.
On macOS APFS, admission rounds the new record up to the volume's allocation block size.
The writer fills a fresh sparse file within its declared length, syncs it, and checks its
allocated file bytes before publishing. AF inventory counts regular-file allocation. Shared
APFS metadata and snapshots use volume space outside that inventory.
The conservative reservation can decline a refresh even when its final file would fit.
Each management capability accesses its cache as soon as its read completes, using only the
time remaining on the command deadline. Independent storage trees are measured concurrently
under the account admission lock. Live observations and reader diagnostics still print if
persistence stalls. Volumes without a qualified bound keep serving usable existing observations
and decline new writes.
An authenticated management command can return exit 75 to carry forward
a stale observation from the exact binding for up to 24 hours. A failed connection, refused
credential, host-key mismatch or invalid response cannot disclose a cached observation. Only
current [version 2 cache records](../schemas/fleet-cache-v2.json) are eligible. If the management
reader is temporarily unavailable after upgrade and only an obsolete record exists, the
observation is unavailable until a successful read refreshes it.

The origin checks existing AF-owned storage against `[storage] max_bytes` and independently
checks `[storage] min_free_bytes` on the volume of `[storage] sandbox_root` or the system
temporary directory. The byte budget counts registered external Store entries and overlapping
telemetry and cache directories once. Unknown measurements make the origin unavailable. A
reader at both exact limits can proceed because it creates no runtime directory, database,
WAL or shared-memory index on the volume. The check measures available space at admission.
Other processes can change available space independently.

The reader uses at most 64 MiB of database and WAL buffers across Project and Task observation.
Sparse inputs count by logical length, including database expansion declared by the selected
commit. SQLite takes ownership of the captured image, and the reader releases the Project image
before capturing the Task Store.
The reader holds an exclusive lock on its existing OS account home directory across
admission and replay. Other origin commands under that account wait for the same lock even
with different runtime roots. Process exit releases both the memory and the lock.
The [allocation evidence](implementation-evidence/fleet-observation-allocation.md) records
the public reader comparisons and the Linux filesystem fixtures.

The [fleet integration tests](../crates/af/tests/it/fleet.rs) exercise the six public commands with
local OpenSSH endpoints, disposable keys, the management wire formats and a native Task whose
waiting transition is still in the WAL. They also cover clean shutdown, read-only Store files
and directories, concurrent writes, interrupted WAL publication, and a fresh offline
standalone Task workflow.
The [Store snapshot regression](../crates/af-store/src/store/observation_snapshot.rs) checks
that no snapshot files are visible under umasks `000` and `022` while replaying committed WAL frames.

Run the Fleet tests from an ordinary user shell.

```sh
cargo nextest run --workspace --locked --profile ci -E 'binary_id(af::it) & test(/^fleet::/)'
```

The authenticated test requires `/usr/bin/ssh`, `/usr/sbin/sshd`, and `ssh-keygen`. The native SSH
test hands each accepted loopback socket to a separate Apple inetd-mode `sshd` so both management
reads can proceed concurrently and create audit sessions for their forced commands. It requires
a shell where the daemon can initialize its own sandbox.
The Linux fixture uses stdio so it can authenticate in gates that
forbid TCP listeners. Both use isolated per-test configuration and require no running SSH service.

For an owner-authorized Proxmox VM lifecycle with a management-side operation journal, see
[Proxmox allocation lifecycle](infra-lifecycle.md).
