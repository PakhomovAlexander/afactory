# Cluster artifacts

AF can attach an opt-in replicated filesystem service to a
[three-voter metadata namespace](cluster-metadata.md). The metadata quorum holds placement pins,
version records, lease keys and signed receipts. Artifact bytes reside on the three AF-managed
Linux volumes. Standalone commands use the local Store and require no cluster configuration.

## Attach a namespace

An independent operator must verify each guest block device against its provider disk and
physical host before signing placement. For the initial lab the Proxmox hosts are a, d and c.
Provider-side LVM UUIDs distinguish the three volumes even when cloned guests report the same
filesystem UUID and virtual disk serial. Rechecking a filesystem UUID or reading two endpoint
addresses cannot establish distinct physical placement.

On each machine, create `$XDG_CONFIG_HOME/af/clusters/lab.replicas.json` with
`schema: af/cluster-artifact-topology@1` and these fields as JSON:

- `authority_key` contains the independently authorized Ed25519 public key, in OpenSSH format
  without a comment. Keep the corresponding private key outside the cluster and its clients.
- `replicas` maps the three metadata voter labels to replica endpoints. Each value contains
  `host`, `port`, `user`, `host_key`, `signing_key`, `placement_proof` and `placement`.
  The endpoint host key and replica signing key are distinct Ed25519 public keys. Every replica
  has its own keys and incarnation.
- The `placement` object contains `replica`, `incarnation`, `host`, `domain`, `provider_disk`,
  `backing_uuid` and `guest_device`. Its host and domain must match the voter pin. Its provider
  disk uses the `pool:volume` form, such as `local-lvm:vm-605-disk-0`. The guest device is the
  absolute `/dev/disk/by-path/…` name of the mounted device or partition. It may be identical
  on different guests.
- `placement_proof` contains the base64-encoded armored OpenSSH signature of the compact UTF-8
  JSON array below. Serialize the placement object in the field order above, with compact JSON
  separators and no trailing newline. Sign with
  `ssh-keygen -Y sign -n af.cluster-artifact.placement.v1 -f AUTHORITY_PRIVATE_KEY -`.

```text
["af.cluster-artifact.placement.v1",cluster_id,generation,namespace,
 endpoint_host,endpoint_port,endpoint_user,host_key,signing_key,placement]
```

Provision a private root directory on each assigned mounted volume. Place its local
`placement.json` marker there with fields `schema` (`af/cluster-artifact-placement@1`),
`cluster`, `generation`, `namespace` and the exact signed `placement`. Keep the root and
configuration under a dedicated service account and mount the filesystem read-write. A separate
machine-local volume file contains `schema` (`af/cluster-artifact-volume@1`), `root`
(the absolute directory path) and `signing_key` (the absolute private key path).
AF checks the mount ID, backing block device, writable mount, marker and version directory.
This relies on trusted host provisioning and restricted access to the volume root.

Assign separate restricted, forced-command SSH keys for read, write and collection within that
namespace. Pin the candidate AF binary in the forced command and bind its local profile, replica
label and volume path. Bound forced-command lifetime even when a client stalls. For example, the authorized-keys entry for a write key begins with

```text
restrict,command="/usr/bin/timeout --kill-after=5s 70s /opt/af/af cluster artifact-serve --context lab --replica a --volume /etc/af/replica-a.json --grant write"
```

Use `--grant read` and `--grant gc` on the matching separate entries. The caller's
`lab.artifact-grants.json` contains `schema` (`af/cluster-artifact-grants@1`) and local
absolute `read_key`, `write_key` and `gc_key` references for the roles it holds.
A replica's metadata credentials read its namespace identity, capacity, artifact topology,
version index and lease keys. Allow clients to access only their namespace. Fetch clients
need permission to create and revoke leases for the read-pin prefix and to record
unreadable-replica observations under the repair prefix. Publishers and
collectors need the additional metadata writes for version transitions and staging.
Work and Gate admission uses the replica read grant and needs metadata authority for the
namespace's capacity, assignment, pending dispatch and operation records.
The metadata writer is a trusted role because the index is a single fenced transaction record.

```sh
af cluster init --infra lab --plan
af cluster init --infra lab --apply "$plan_id"
af cluster status --context lab
```

The offline plan binds the metadata profile and signed topology. Apply checks all three pinned
endpoints and their placement before writing the artifact index. A changed topology or generation
requires a separately attached namespace. Status reports catalog and placement readback,
stored versions and repair obligations represented by missing receipts or durable observations
of unreadable replicas. It reports failure
tolerance as unqualified until separate fault evidence exists. Placement probes and the catalog
alone cannot establish byte availability.

## Publish, fetch and collect

```sh
af cluster artifacts --context lab publish version-one ./input.bin
af cluster artifacts --context lab fetch version-one ./verified.bin
af cluster artifacts --context lab repair version-one
af cluster artifacts --context lab release version-one
af cluster artifacts --context lab collect version-one
```

Use `af schema show af/cluster-artifacts@5` to inspect the JSON response schema.
Run `af cluster artifacts --context lab fetch --help` for an example of the per-command
argument descriptions.

Use a fresh physical version label when publishing a new reference, including when the
content ID matches an older version. An exact retry reconciles a lost response. It reports
`replayed: true` when returning the historical commit. Stage roots have a 600-second etcd
lease. Each stream is capped at 256 MiB and the namespace admits up to 128 version labels,
including tombstones. Each replica hashes the bytes, runs the native CAS publication barrier
and signs the exact version and placement. An etcd transaction then compares the attachment,
placement, live staging key and index revision before publishing the reference.

Fetch requires a current namespace grant and a read pin. It reads raw bytes from pinned
replicas, independently verifies their domain-separated AF content ID and exact length, then
exposes the destination atomically. Read pins last up to 600 seconds and are revoked at the
end of the stream, with at most eight concurrent pins per version. Repair copies from a
verified survivor and refreshes the committed receipt set when two replicas acknowledge the
version. Report a catalog outage separately from an unreadable committed version.

Release closes admission to new reads. Collection waits for staging or read leases to expire
and makes a transactional deleting mark before touching any replica on disk. A failed or
interrupted collection resumes against that same version. Tombstones fence reuse and late
deletes. Active clusters must keep storage quotas consistent with the profile's byte and version
limits.

The native CLI handles raw, explicitly supplied files. It does not discover local Reports or
grant any Ant export rights. Generation replacement and full backup restore still require
separate qualification.

## Admit Work and Gates

Declare artifact inputs in `.af/cluster-task-inputs.json` on the committed Authority Snapshot.
`af help config` lists it as a versioned project authority file.
The file uses `af/cluster-task-inputs@1`. Its `tasks` object maps Task IDs to qualified plan
node names (for example `root.nodes.implement` or `root.nodes.check`). Each node declares the following fields.

- `kind` of `work` or `gate` and the machine-local cluster `context`.
- `object` with the exact cluster, generation, namespace, version, content ID and length from
  the publication receipt.
- `assignment`, `worker` and `epoch` for the dispatch, and its distinct `acknowledge`
  operation ID.

AF captures these declarations into the plan's authority. Use a captured implementation
Pipeline with trusted-local command Workers and cold local Gates for cluster artifact inputs.
Inspect the declaration schema with `af schema show af/cluster-task-inputs@1` and obtain
qualified node names with `af task explain TASK --tree`.

Establish the worker epoch with `cluster metadata apply`. Submit each claim using the
[metadata operation contract](cluster-metadata.md#readback-and-transitions) and the same Task
Store that will run the Task.

```sh
af task plan --file ticket.json --context lab
af cluster artifacts --context lab admit-work version-one ./verified-work.bin \
  --request work-claim.json --task example --node root.nodes.implement
af cluster artifacts --context lab admit-gate version-one ./verified-gate.bin \
  --request gate-claim.json --task example --node root.nodes.check
af task run example --confirm-plan "$plan_id" --context lab
af task show example --context lab
```

For these artifact-bound Tasks, `--context` selects the named namespace already declared for
all cluster input nodes. Planning and confirmation check the local profile against the
captured cluster ID, generation and namespace. Text plan and Task views show the source
Snapshot, token ceiling, artifact digests and assigned worker epochs. Inspection uses the
captured Task Store and works with the profile offline. The native runner still executes on
the machine running the Task. Worker dispatch and artifact claims use the commands above.

The claim stores the immutable artifact input and the execution intent, including the Task's
Store identity, exact plan and qualified node. The example's two calls require two distinct
assignments and acknowledgement IDs. The claim destinations let the coordinator verify the
read independently. The native runner takes its own fresh copy.

For a [Task placed on a Mac](infra-lifecycle.md#plan-and-run-a-task-on-the-enrolled-guest),
establish the epoch from inside the enrolled guest using the
[Mac metadata credentials](cluster-metadata.md#mac-metadata-authority). Then, from the
coordinator with the dispatcher token, bind each planned node before admitting its claim.

```sh
af cluster artifacts --context lab bind-assignment --task example \
  --node root.nodes.implement --authority-token-file "$dispatcher_token_file"
```

Select the same `--repo` and `--state` used to record the Task plan. The dispatcher binding
is immutable. It pins the Task ID, Store owner, plan, node, acknowledgement, object and enrolled
worker identity, including the physical host, allocation, guest OS, architecture, session and
epoch. Retry the same binding to recover a lost response. Use a fresh assignment ID when
dispatching a new plan or a new session.

The guest submits the claim with its live execution proof. Every claim on the assignment
checks the binding, regardless of the worker named by the request. Both a separately planned
ordinary Task and a different placed Task with live guest proof are refused. Admission and
acknowledgement compare the binding and signed registration revisions in the same transaction as
the dispatch operation. The ordinary metadata role has read-only access to the protected
assignment and registration prefixes. The dispatcher role grants authority to choose the
intended Task.

Before starting each bound Attempt, the Task runner resolves the committed version using the
namespace read grant, verifies its signed replica receipts, streams the bytes under a read pin
and checks their exact length and domain-separated content ID. If a replica is unavailable or
corrupt, AF tries another acknowledged replica. The acknowledgement transaction compares the
live pin, catalog, topology, worker epoch and exact dispatch. The assigned command Worker or
local Check receives the private verified file in `AF_CLUSTER_ARTIFACT_INPUT`. The Gate's
Checks and acceptance are recorded in the native Task log.

Retry the same plan if the acknowledgement reply is lost or a writer dies before launch.
The immutable assignment and acknowledgement receipt let the retry reconcile the metadata
write, and native Attempt state decides what remains to run. Recorded outputs and a finished
Task's recorded result are reused. Interrupted Attempts remain subject to the normal Task
recovery allowance. An acknowledgement alone is no evidence of a completed process.

If no acknowledged replica supplies valid bytes, AF reports `unreadable_bytes` and the
affected Attempt stays unstarted. With no catalog quorum it reports `unavailable`. After
restoring access, retry the same plan. For a lost claim reply, retry the identical request
with a fresh destination. Standalone Tasks without a declaration use their local inputs with
no cluster setup.

See the [artifact qualification runbook](../scripts/durability-e2e/README.md#cluster-artifact-qualification).

## Execute a direct Task

Direct execution uses a static implementation Pipeline with one local Gate and no remote
Checks. Plan in the checkout with a named cluster context. A required host label applies
to the named Worker or Gate and must match the session on which that stage is claimed.

```sh
af task plan --file ticket.json --context lab --require-host root.nodes.check=macbook
af task run example --confirm-plan "$plan_id" --context lab
af task show example --context lab --json
```

The plan binds the attach-profile digest, exact source Snapshot, captured Worker packages,
token ceiling, Attempt limits and required placement. Confirmation replicates the exact
Task input package and atomically records the original Task ID and compute dispatch in
etcd. Use a project-specific namespace and grant access only to that Project's principals.
If the confirmation reply is ambiguous, repeat the command or read the original Task
ID with `task show --context`. Clients with their own authorized TLS credentials can
read that Task without the submitter's checkout or Store. The inbox also lists retained
dispatches, including placement and artifact waits. Task show without a context
can still read the local plan offline.

A [cluster Scenario](scenarios.md#run-a-scenario-in-a-cluster) can own this confirmation.
Controllers need access to the namespace's `scenario-runs/` keys alongside the direct
confirmation and artifact grants. Direct workers and Decision clients need read access to
those keys for parent-owned Tasks. Grant the Scenario metadata writes only to the authorized
controller. The cluster inbox displays the same revision-bound
Gate Decision for the child.

Establish each worker's epoch with `cluster metadata apply`. On the assigned host,
advertise a session and run the pending stage by its Task ID. For example, the compute
worker runs these commands in its own account:

```sh
af cluster worker advertise --context lab --worker compute --epoch 1 \
  --host compute-a --capability compute
af cluster worker run example --context lab --worker compute --epoch 1
```

The compute claim reserves one cluster slot and the confirmed token ceiling. Native
Task admission and Attempt accounting remain in force. The worker writes the native
journal and candidate objects under its private AF state home during compute. At the
Gate boundary it sizes the encoded bundle in memory and verifies that the bundle, checksum
and filesystem overhead fit the machine storage budget and free-space floor before creating
the pending checkpoint directory. The compute worker excludes concurrent AF storage writes from
that measurement through the final usage check and checkpoint rename or cleanup.
While waiting for active storage producers to finish, it releases account admission so those
producers can complete diskless origin reads.
Restart `worker run` from the same host and state home after a process loss or replica
outage. The same worker
identity can recover under a newly advertised epoch. Recovery checks the native history
against the confirmed input, clears interrupted pending checkpoints under the worker lock,
rebuilds from the native journal when needed, and publishes with the original compute
provenance and token reservation.

After replica quorum, the artifact catalog and the `publishing` state commit in one
metadata transaction fenced by the exact candidate Snapshot, package digest and current
session. Any eligible worker can then queue the Gate from that package. The transaction
releases the compute slot and retains the original spend exposure. An expired or fenced
compute session without a committed candidate reports `reconciliation_required`. If the
worker has neither a checkpoint nor a native journal that reached the Gate boundary,
it requires reconciliation before any model replay.

The build worker can use a fresh account with no model credentials. It needs the
namespace's artifact read and write grants, its metadata grant and the local tools for
its captured Check:

```sh
af cluster worker advertise --context lab --worker builder --epoch 1 \
  --host macbook --capability build
af cluster worker run example --context lab --worker builder --epoch 1
```

`placement_wait` identifies a required host without a live matching worker. A returning
eligible worker can claim the retained Gate within the admitted Task wall. `artifact_wait`
records a worker's failed attempt to read any committed copy. The queue stays available for a
new verified read. Renew advertisements before their 90-second
leases expire. The session binds its host, capability, OS and architecture for the epoch.
Provision host labels through trusted operators. The builder checks the replicated
package's exact digest and candidate Snapshot, then runs the captured local Gate via the
native Task runtime. It records an independent Gate receipt and puts the native Task
into a human wait. If publication succeeds and the metadata handoff fails, the same
build session can retry `worker run` against that package. An optional `--candidate-digest` selects the exact package the
operator inspected.

Only the current assignment can advance the Task to `awaiting_decision`. The cluster
compares the live worker session, epoch, exact dispatch and committed artifact record in
the acceptance transaction. Read the resulting Decision revision and receipt digest from
Task show or the inbox:

```sh
af cluster inbox --context lab --json
af cluster decision answer example --context lab --expected-revision "$revision" --choice accept
```

Give the owner write access to the namespace's `direct-answers/` prefix. Workers read
that prefix and write to `direct-dispatch/`. The answer transaction requires an absent
answer and the supplied revision of the exact accepted Gate result. `accept` requires
a passing Gate. Either answer queues a compute worker to apply it to the native Task:

```sh
af cluster worker run example --context lab --worker compute --epoch 1
```

The compute worker verifies the accepted Gate package and writes `TaskGateDecided@1`
to the native journal with the Decision ID, choice and exact Gate receipt digest.
Acceptance resumes the graph under the confirmed plan and original spend ceiling.
Rejection records an unsatisfied native result and suppresses the remaining operators.

When replica quorum commits a completion package, the same transaction binds it to the
finishing assignment. An eligible successor can verify that package and complete the
Task after the publishing epoch is lost. A successor can also take over an expired or
fenced assignment from the exact Gate package if no post-Gate model call started. The
original worker can also restart in the same epoch on the assigned host. A machine
account lock excludes concurrent runs of that Task by the same worker, including
processes with different XDG homes. The metadata transaction advances the finishing
generation.

The worker records provider dispatch under the active assignment. An ambiguous model
failure with missing usage stops automatic retries. If the worker loses its session or
returns an error after dispatch and before completion commits, Task show reports
`reconciliation_required` and the original spend stays reserved.
Task show reports `completed`, `failed` or `rejected` only after verification of the
replicated native history, run report and terminal result.

Task show emits `af/cluster-task-status@7`. The receipt retains its confirmation, dispatch,
candidate, Gate result and completion for reconnection. The offline wire regression
simulates required host placement. The
[artifact qualification runbook](../scripts/durability-e2e/README.md)
describes the separate live Mac qualification.
