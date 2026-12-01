# Cluster metadata attachment

AF can attach a named profile to an existing three-voter etcd v3.7.4 deployment. The metadata
capability has its own readiness result. An optional [artifact topology](cluster-artifacts.md) enables filesystem replicas.
[Direct Task confirmation](cluster-artifacts.md#confirm-direct-task-placement) records a
native plan in the attached namespace. Leased advertisements expose whether required worker
placement is currently available. [Mac worker enrollment](infra-lifecycle.md#enroll-a-worker)
uses a separate supervisor grant and reports its own liveness. Standalone Tasks use their local
Store and can start without a cluster profile. `af cluster` and `af cluster inbox` retain their
Project discovery behavior.

## Bootstrap and recovery

The lab operator provides a disposable deployment on three independently verified physical hosts
and failure domains, with persistent member storage, authenticated TLS peer traffic, and three
direct TLS client endpoints. AF compares the declared member IDs, names, advertised URLs and voter
status to etcd at attachment. Host placement, physical persistence, peer authentication and release
binary provenance require independent operator evidence. Acquire the pinned server build through
the [etcd v3.7.4 release](https://github.com/etcd-io/etcd/releases/tag/v3.7.4).

Save a profile as `$XDG_CONFIG_HOME/af/clusters/lab.json` (the default XDG config directory is
`~/.config`). The profile contains the native cluster ID and member IDs as decimal strings, an
operator-assigned generation and namespace, initial slot and integer budget limits, and references
to each member's physical host, failure domain, storage and recovery configuration. Supply
absolute references to the CA, client certificate and key. Use one direct DNS name or IPv4
authority per endpoint with an explicit port. Example profile:

```json
{
  "schema": "af/cluster-profile@2",
  "etcd_version": "3.7.4",
  "cluster_id": "42",
  "generation": "trial-one",
  "namespace": "trial-one",
  "slots": 1,
  "budget": 10,
  "tls": {
    "ca": "/path/to/lab-client-ca.pem",
    "certificate": "/path/to/af-client.pem",
    "private_key": "/path/to/af-client-key.pem"
  },
  "recovery_ref": "lab-recovery-plan",
  "voters": {
    "a": {
      "member_id": "11",
      "endpoint": "https://voter-a.example:2379",
      "peer_endpoint": "https://voter-a.example:2380",
      "physical_host": "host-a",
      "failure_domain": "domain-a",
      "storage_ref": "data-a"
    },
    "b": {
      "member_id": "12",
      "endpoint": "https://voter-b.example:2379",
      "peer_endpoint": "https://voter-b.example:2380",
      "physical_host": "host-b",
      "failure_domain": "domain-b",
      "storage_ref": "data-b"
    },
    "c": {
      "member_id": "13",
      "endpoint": "https://voter-c.example:2379",
      "peer_endpoint": "https://voter-c.example:2380",
      "physical_host": "host-c",
      "failure_domain": "domain-c",
      "storage_ref": "data-c"
    }
  }
}
```

The adapter uses the [etcd v3 JSON gateway](https://etcd.io/docs/v3.6/dev-guide/api_grpc_gateway/)
and needs a TLS-capable `curl` on the machine's executable path. Configure the service to require
the client certificate. For TLS-only lab authorization, use a dedicated client CA and a dedicated
deployment whose authorized clients are AF metadata administrators. If the deployment also enables
etcd role-based authorization, configure a current service-issued token through the optional
`tls.token_file` reference. With role-based authorization and required client certificates,
issue the AF client certificate with an empty subject Common Name. The v3.7.4 gateway refuses
requests using a client certificate with a Common Name in that configuration.
[etcd v3.7.4 gateway implementation](https://github.com/etcd-io/etcd/blob/v3.7.4/server/embed/serve.go#L437-L447)

The adapter needs access to read member status and the pinned voter
list, and read, watch and write `/af/distributed/<namespace>/v1/` according to the command.
The gateway expects an etcd auth token for role-based authorization. Keep these files outside
repository authority, restrict access to the client key and token, and keep TLS end-to-end to
each voter. The plan prints references, with credential contents held locally.

```sh
af cluster init --infra lab --plan
af cluster init --infra lab --apply "$plan_id"
af cluster status --context lab
```

The plan is offline. Its ID binds the context and complete normalized profile. Apply creates the
generation marker and capacity record together if absent. Reapply the same plan after interruption
to read the existing generation. Changed limits or voter IDs cannot be applied to the same
namespace. Provider provisioning, Proxmox host and storage lifecycle, etcd membership changes
and certificate issuance remain operator responsibilities.

### Mac metadata authority

Connect the owner-provided fleet descriptor before planning attachment. The plan and attachment
identity pin the controller's SSH route and fleet scope by digest. Put the owner's Ed25519 epoch
signing public key in `mac_epoch_key` in the machine-local profile. The plan binds this key as
part of the profile. Provision the matching private key under the fleet credential reference
`mac-epoch` inside the authorized guest. Keep it separate from the session-specific execution
grant. A namespace needs a pinned controller and signing key for Mac epochs. Use a fresh
namespace with the new profile and signed registration format.

Mac admission requires etcd role-based authorization. Read access covers the namespace,
including the two protected prefixes. Configure **disjoint** write permissions. Etcd role
grants are additive.

| Credential | Write permissions relevant to Mac admission |
| --- | --- |
| Ordinary metadata token | Regular namespace keys, excluding both protected prefixes |
| Mac epoch writer token | `capacity`, `operations/`, and protected `mac-workers/` |
| Dispatcher token | Protected `mac-assignments/` |

The keys in this table are relative to `/af/distributed/<namespace>/v1/`. Grant the ordinary
role access to the individual regular keys and prefixes it needs. A write grant across the full
namespace would also grant writes to the protected prefixes. Store the ordinary token in
`tls.token_file`. Supply each elevated token only to its command through
`--authority-token-file` using an absolute path. Keep both elevated tokens separate from the
ordinary token and keep the dispatcher token out of the guest. The deployment operator owns the
RBAC configuration.

After live guest proof, the epoch writer signs the registration with the pinned signing key.
The signature covers the cluster, generation, namespace, controller, epoch and full worker
identity, including the allocation and supervisor session. The transaction writes the
registration and capacity epoch together. AF verifies the signatures and checks that the
protected records exactly account for the reserved labels in capacity whenever it reads that
authority. A raw capacity-only edit is refused. The protected registration prefix fences
deletion and rollback by ordinary credentials, including replay of a previously valid
signature. Ordinary writers can still disrupt availability by corrupting shared metadata.
The cluster administrator, dispatcher role, and epoch signer and writer are trusted within
their respective permissions.

A backup procedure must pair an etcd snapshot with the artifact closure, generation fence and
independently retained external-effect history. A restored deployment has to close old dispatch
authority and reconcile external exposure before reopening admissions. Restore, cross-generation
migration, reconciliation with actual Task workers, and sealed-restore qualification are unsupported
in this slice. [etcd disaster recovery](https://etcd.io/docs/v3.6/op-guide/recovery/)

## Readback and transitions

Cluster metadata commands print `af/cluster-metadata@4` on stdout and return exit 1 for typed
refusals. `status` requires a linearizable read of the attached generation and checks the voter
list. The readback revision comes from the KV transaction. `metadata probe` exposes the
reporting member's local identity, term and leader view for fault evidence.
`metadata snapshot --operation ID` reads the capacity record, complete pending
range and optional original request from one linearizable transaction. It reports the responding
voter, native cluster/member IDs, Raft term and revision, and each record's creation revision,
modification revision and version. Use `--voter NAME` for independent cold reads and explicit
fault targeting. With no selector, an unavailable endpoint can fall back before attempting a
mutation. A missing mutation reply returns `ambiguous` and requires same-ID reconciliation.

Submit a request file with `af cluster metadata apply --context lab --request operation.json`.
For example, a claim after worker epoch 1 has been established:

```json
{
  "schema": "af/cluster-operation@1",
  "id": "request-1",
  "generation": "trial-one",
  "action": {
    "kind": "claim",
    "worker": "worker-a",
    "epoch": 1,
    "assignment": "task-a",
    "budget": 10
  }
}
```

- `advance_epoch` compares `worker` and `expected_epoch`, where zero establishes the first epoch.
  Advancing the epoch fences claims and acknowledgements from older sessions. It retains existing
  pending obligations and capacity exposure.
- Labels consisting of exactly 64 lowercase hexadecimal characters are reserved for Mac
  enrollment. Establish or advance a reserved label's epoch from inside the enrolled guest.
  AF resolves the exact worker at the pinned controller and checks the guest execution grant,
  pinned runtime and live supervisor session. Pass the separate epoch writer token using
  `--authority-token-file`. Mac claims and acknowledgements compare the authenticated
  registration and the epoch before giving out bytes.
- `claim` compares the generation, worker epoch, capacity, budget, assignment and operation ID.
  One compare-and-write transaction debits one slot and the requested budget, creates the
  assignment and pending dispatch and records the operation.
- `acknowledge` compares the `worker`, `epoch` and `assignment` of an existing pending dispatch.
  The same transaction records the acknowledgement and removes the pending key. It retains the
  assignment and the capacity debit pending a future physical release protocol.
- An [artifact-bound Work or Gate dispatch](cluster-artifacts.md#admit-work-and-gates)
  carries the exact object and native Task execution intent in its `af/cluster-dispatch@3`
  record. Claim it through the artifact entrypoints. The native Task acknowledges after a
  fresh verified read. The immutable assignment survives acknowledgement for exact replay.
  Profile generation, attachment, catalog revision and the read pin fence both operations.
- An exhausted slot or budget, stale epoch, immutable assignment, missing dispatch or out-of-bounds
  transition produces a typed refusal. Compare conflicts retry from a fresh revision up to four
  attempts, then return `conflict`. Transport loss before a write returns `unavailable` when no
  configured endpoint answers. A lost or invalid write reply returns `ambiguous`.

The initial profile admits up to 128 slots and 128 session entries. Operation IDs and assignments
are immutable within a generation. Acknowledgement retains physical exposure, so a pending scan
fits the same bound. The adapter offers no write operation whose decision depends on that range.
Each mutation compares all authoritative records used for its decision. See the
[etcd API and transaction semantics](https://etcd.io/docs/v3.6/learning/api/) and the
[etcd consistency and watch guarantees](https://etcd.io/docs/v3.6/learning/api_guarantees/).

Call `af cluster metadata reconcile --context lab --after REVISION` to watch pending keys after
the last processed revision and get a fresh linearizable pending snapshot. A watch only signals
work. Compaction is reported explicitly and the snapshot returns every unfinished obligation even
when no further update arrives. Continue from the returned snapshot revision; the next watch
starts at `next_watch_revision`. Records from the watch stream carry no dispatch authority.

See the [Durability E2E runbook](../scripts/durability-e2e/README.md#cluster-metadata-qualification)
for the offline fixture and the separately selected lab path.
