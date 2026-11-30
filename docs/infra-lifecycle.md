# Proxmox allocation lifecycle

AF infrastructure controls a physical allocation through the lab management host. Cluster
membership and Task execution use their own authority. A lab configured with zero workers can
plan, allocate, inspect and release physical VMs.

## Management host setup

Choose a lab scope, one broker dynamic pool that AF may manage exclusively, and one quota.
Existing VMs stay under their current owner. AF releases only VMs it created and subsequently
verified. If Terraform or another controller can write to the same scope, establish exclusive
ownership before enabling AF. The broker chooses among its dynamic hosts at create time.
A fixed node restriction requires atomic placement enforcement and is refused by this adapter.

Install the same AF release on the clients and the management host. As the management account,
initialize one private journal directory on a durable local filesystem for the broker:

```sh
install -d -m 700 /srv/af-infra/lab
/path/to/af infra controller-init --scope lab --state /srv/af-infra/lab
```

Keep the directory and journal together across restarts. Initialize it once for the exclusive
scope and use the same directory on every authorized key. Initialization refuses an existing
journal. A missing journal causes the controller to refuse requests. Restore the authoritative
journal before attempting recovery. Use the release that wrote the journal for in-flight
operations. The journal has a 1,024-slot consent budget. An allocation preview uses one slot
for the consent and reserves one more for each child’s eventual release plan. Repeated release previews
return the same saved consent, including across authorized clients. Account for persistent
journal storage on the management host.

Install the owner-reviewed policy as a [versioned manifest](../schemas/infra-config-v1.json)
in JSON or YAML (`.yaml` or `.yml`).
This example uses an illustrative scope and quota:

```json
{
  "schema": "af/infra-config@1",
  "providers": [
    {
      "name": "pve-lab",
      "kind": "proxmox",
      "connectionRef": "homelab-control",
      "credentialRef": "lab-allocation-operator",
      "scope": {"providerPool": "dynamic", "exclusive": true}
    }
  ],
  "pools": [
    {
      "name": "general",
      "provider": "pve-lab",
      "limits": {"instances": 3, "vcpu": 16, "ramGiB": 32, "diskGiB": 512}
    }
  ]
}
```

Resolve those references on the management host. Install a trusted local `control-api` route
authorized for the declared loopback endpoints. The adapter invokes it with curl-style
`--noproxy '*'` and `--write-out '\n%{http_code}'`. It uses `--request POST` for POSTs, sends JSON
through `--data-binary @-` for preview and create, and attaches the create idempotency key in an
`Idempotency-Key` header. Configure authentication in the management host's route. Keep credentials
out of the manifest and on their respective machines.

Give each controller client's SSH public key its own restrictive forced command using
`authorized_keys` with `restrict,command="…"` or equivalent server policy. Pin the host key in the
client's fleet context. The server sets all controller arguments. One command value is:

```sh
/path/to/af infra controller-v1 --scope lab --state /srv/af-infra/lab \
  --principal operator --grant mutation --policy /path/to/lab.infra.json \
  --connection-ref homelab-control --provider-credential-ref lab-allocation-operator \
  --control-api /path/to/control-api
```

Use `--grant inventory` to allow inspection and setup preview. With `--grant mutation` the server
also allows the principal to plan and approve setup, allocation and release within the scope.
Keep the existing [fleet inventory reader](fleet-visibility.md#owner-configuration) for
`af infra connect` and live pool and allocation inventory. A key restricted to inventory must never
receive a mutation controller command. The controller has no guest preparation or enrollment
grant. Both Terraform and Kubernetes lifecycle, existing-host allocation, Ansible preparation,
adoption, fixed placement and disk reclamation are unsupported in Step 2.

## Operator walkthrough

Connect the owner-supplied context with its reader identity. Install separately issued
controller identities in the same local fleet credentials directory. These examples use
`inspector` and `operator` as the local references for inventory and mutation.

```sh
af infra connect --context lab --from ./lab.afcontext --credential-ref reader
af infra setup --context lab --credential-ref inspector --file ./lab.infra.yaml --plan
af infra setup --context lab --credential-ref operator --apply "$setup_plan_id"
af infra plan --context lab --credential-ref operator \
  --pool general --count 3 --vcpu 2 --ram 4GiB --disk 80GiB
af infra inspect --context lab --credential-ref inspector "$allocation_plan_id"
af infra apply --context lab --credential-ref operator "$allocation_plan_id"
af infra status --context lab --credential-ref inspector
af infra allocations --context lab --credential-ref inspector --json
```

Use the exact IDs printed in `consent.id`. The reviewed YAML file has the same fields and
version as the JSON example above. The briefing shows the pinned SSH
target, provider binding, quota, grants, advisory placement, current readiness and next action.
The count may range from 1 to 32 within pool quota. CPU, RAM and disk arguments specify
one VM. Batch consent shows `per_instance`, `total` and the ordered child allocation IDs,
broker keys and advisory placements. Count one keeps the single-allocation consent shape
and uses the plan ID as the allocation ID. A preview repeated by the same principal for the
same request and capacity revision returns the saved plan.

An applied binding pins the owner policy and selected provider route. If the host's policy
or route changes, restore the approved configuration before applying outstanding plans.

`af help infra --json` lists the public commands and their effects. Setup, allocation and release
previews save consent plans in the management journal. Setup apply saves the approved binding.
Allocation and release apply can change VM state. Inspect reads the management journal, and
`controller-init` creates it on the machine where the command runs.

Every client sees the same management receipts through `af infra inspect --json --context lab
--credential-ref inspector`. Both `status` and `allocations` try the context's SSH identity for
the journal. Use `--credential-ref` to select a different identity for that read. The linked JSON
output exposes the controller's readiness, grants, AF allocation IDs, owners, reservations and
recovery action under `lifecycle`. The context's inventory reader supplies the separate
`inventory` briefing. If the default journal read fails, the ordinary inventory briefing's
next action explains how to inspect the journal with an authorized identity. With an explicit
override, the linked briefing gives the error in `lifecycle_unavailable`.
If a client exits or a create reply is lost, use a mutation
identity on either machine to apply the same allocation plan ID. The controller reserves quota
and saves every child key and owner in one journal revision before any create POST. A stale
competing plan fails before a create. The controller checks the returned VM identity with a separate
GET after the broker acknowledges an allocated VM. The controller saves valid conflicting
vCPU, RAM and SSD dimensions from a successful create reply even when malformed VM identity
fields prevent it from confirming the allocation. The controller rejects replies with duplicate
resource fields and retains the largest positive integer that fits the resource field's
32-bit unsigned range. Smaller, zero and malformed occurrences cannot replace that evidence.
A replay that omits a dimension preserves its recorded mismatch.
A mismatch keeps create pending and reserves at least the largest conflicting observation per
dimension until a new GET confirms the approved size and the create reply has no conflict.
A broker reply in `needs-review` keeps the
operation pending and its full quota reserved, even if the reply includes the VM identity and
reports running power. A batch may continue to settle other children after recording
`needs_review`. A terminal broker reply `{"state":"refused","task":"<original key>"}` with
no VM or resource evidence and no conflicting evidence already recorded leaves that child
`refused` with zero charge. An HTTP error, lost reply or unconfirmed VM holds the reservation.
Apply the same plan ID to reconcile pending children. Settled children keep their identities
and are skipped on replay. Inspection shows each child’s identity, phase, accounted footprint
and next action.
Preview a competing plan for the same capacity revision again after the first reservation.
A busy journal is retryable with the same plan ID.

Use the allocation ID printed in `allocations[].allocation_id` to plan release:

```sh
af infra release --context lab --credential-ref operator "$allocation_id" --plan
af infra apply --context lab --credential-ref operator "$release_plan_id"
af infra inspect --context lab --credential-ref inspector "$release_plan_id"
```

If the create reply and the separate GET agree on the allocated VM's identity, the controller
can plan release of that exact VM even while a footprint mismatch keeps create pending.
Release checks the owned VM identity, then uses the broker's shutdown-and-retain operation.
Retry with the same release plan ID after an interrupted reply. The controller records
`shutdown_verified` after observing both released state and stopped power. This returns the
instance, CPU and RAM reservation. Disk remains reserved. A separately observed positive SSD
charge on that VM is evidence for `retained_disk_gib`. If the broker omits charges, the owner can
configure `--disk-probe /path/to/verifier` on every controller key before setup. The trusted
read-only verifier receives VM ID, VM name and node as three arguments and returns a JSON
object with `vmid`, `name` and positive `retained_disk_gib` only after it has observed the exact
VM's backing disk. With missing evidence, the release receipt still shows verified shutdown
and disk retention stays unknown. New allocations are blocked from the time release is applied
until its retained disk charge is known. The disk reservation covers the largest of the requested
size, any unresolved SSD mismatch and the observed charge rounded up to GiB. Replay the release
plan to refresh evidence after shutdown. For example, a measured charge of 8.00390625 GiB
reserves 9 GiB and blocks a new positive-disk allocation against an 8 GiB quota.

## Historical journals

The [v1 trial exception](adr/2026-11-30-authenticate-historical-infra-consent.md) allows
`af infra inspect --context lab PLAN_ID` to read the original setup, allocation or release
approval. The output marks it as `historical_v1`. The original ID covers the recorded binding,
scope, planner and effect. For an allocation, the approved effect includes the original
footprint and broker key. Current resources and accounted quota appear separately in
`allocations` and `reserved`. If the original representation or ID cannot be authenticated,
text reports a journal error and `--json` returns an `af/error@2` without consent fields.
The current controller leaves the historical journal on disk as supplied and can return
completed setup and release receipts. Use the original controller for pending v1 mutations.
Other unsupported journal versions are refused.

## Contract checks

The [fleet integration suite](../crates/af/tests/it/fleet.rs) uses distinct SSH identities and
client homes, one private management journal and a [local broker fixture](../crates/af/tests/fixtures/fleet/control-api.py).
It checks exact approval and policy drift, refusal of fixed placement, intent before provider
effects, a killed client, an uncertain broker replay, capacity contention, identity-checked
release even at the consent budget limit, cold text and JSON reads from both inventory and
lifecycle authorities, footprint mismatches, lost release replies and retained disk quota. The
[Durability E2E launcher](../scripts/durability-e2e/README.md#lost-infrastructure-create-acknowledgement)
compares the broker create and release effects with the CLI receipts for one VM and a batch.
It also runs the v1 journal upgrade case. The fixtures use a disposable local broker.
