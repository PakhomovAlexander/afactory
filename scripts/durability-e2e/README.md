# Manual AF durability E2E runbook

Manual qualification suite, design and executable contract prototype. The unit of delivery is one AF Scenario invocation. A Task, Attempt, worker session and external check each have their own identity and lifecycle. A Scenario can remain waiting on the same child across several failures and several workers. An Ant can start a Scenario; it does not define how that Scenario recovers.

## Deployment and trust

The operator starts each trial manually. The two-VM profile uses a compatible broker control API. Select a coordinator and an independently disposable worker. Place the dependency fixtures, append-only evidence collector, and judge outside both failure domains. Record machine IDs and storage placement. A worker replacement must have a different instance identity. Loss of the coordinator must preserve whichever storage the engine normally promises to preserve. Run fixture traffic over an isolated route and retain management access. Use a bounded volume for disk trials and witness a failed system write there.

For broker runs, fetch the live guide using your deployment's pinned controller SSH helper. Use running AF-profile allocations with available capacity. The current API provisions plain Debian and supports job submission only on existing AF-profile allocations. Journal allocation requests before submission, label resources by trial, and reconcile ambiguous replies. Make bounded jobs and their retained evidence discoverable by trial ID. Release an allocation only on a separate owner request naming its ID. Missing independent placement or durable storage is unsupported.

An engine adapter installs the pinned build, starts its ordinary services, submits one Scenario, exports AF evidence, and maps logical crash targets to the actual processes. Restart only the service affected by the test. No harness call may replan, resubmit, resume a Task, manufacture a wake, or repair receipts. Record each actor and management command. AF's normal background recovery is part of the implementation under test. A local development topology is useful for fixture work; only witnessed distinct allocations qualify as distributed results.

## Executable contract

cases.json defines required milestones and causal edges. An arrow means the later fact must have the earlier fact in its causal ancestry. Workers need no synchronized wall clocks. Observations carry a unique ID, named fact, parent observation IDs and a reference to source evidence. The prototype checker consumes a completed trace. Production collection must bind observations to their run, subject, evidence digest, source sequence and authenticated producer. Gaps, incomplete exports and inaccessible evidence prevent a pass. A poll that jumps between two states cannot prove the intermediate transition.

Use native AF Run statuses ready, running, waiting, succeeded, failed and cancelled and its decision, condition, reconcile and task wait types in adapter output. Keep Task outcomes and Attempt events in a separate stream. The tests below specify required semantic transitions. An adapter may map multiple internal transitions onto one public milestone. It must explain the mapping and link a durable receipt. A normalized fact such as budget.exhausted does not assert that AF currently exposes a resumable budget state.

Always judge the complete history and final external ledger. Acceptance requires the exact candidate, every required gate and evaluator receipt. Terminal Runs are immutable. Stale writers cannot advance the Run. Pins, grants, reservations and settled charges survive restart. An ambiguous charge retains its exposure. Count logical external effects separately from physical requests. Every accepted child eventually settles its parent's wait and admission. Validate release by admitting a second eligible fixture objective. A trace ending early or missing a decisive boundary is inconclusive.

## Case semantics

| Case | Workflow contract and discriminator |
|---|---|
| Clean | The child produces a real patch in a temporary Git repo. Run a real local check. Verify candidate-bound acceptance, parent success and admission reuse. |
| CI reply and notification lost | Witness one check creation. Drop its response, return 503 on reads, kill the coordinator, finish CI during downtime and lose the notification. Restore reads and boot normally. Reconcile that check on that revision. Repeat with a genuine failing check. |
| Required gate fails | Run a real failing check on candidate A and preserve its exit status and evidence. In the repair-authorized variant, retain A's failure, produce B through the captured repair policy and rerun the required gate for B. Verification of A or acceptance using A's receipts fails the trial. With repair forbidden, require the declared unsuccessful outcome and release admission. |
| Task budget exhausted | Admit the first call, settle known usage, then make the remaining grant insufficient for the next reservation. Include a sibling Task with available funding. Across restart the blocked Task causes zero further paid calls under the old grant and the sibling progresses. Run a terminal budget-policy variant and a replenishment variant only where a supported explicit grant or linked continuation exists. Preserve original Task identity in historical evidence and sum spend across the objective. Repeat with unknown usage to catch accidental release of reserved exposure. |
| GitHub authentication expires | Expire a fixture credential after the child seals its candidate. Return genuine HTTP 401 until the fixture rotates a scoped credential. Witness the auth failure and preserve the check identity. The dependency must distinguish invalid credentials from 503, permission denied and a red check. On rotation, reconcile and complete within the deadline without another implementation call. Until rotation, bound attempts by the captured retry policy. Keep credential material out of traces. |
| Network and provider failures | Interrupt once before acceptance and once after acceptance. Use the provider truth ledger to distinguish retries, ambiguous charges and duplicate work. Exercise slowness, malformed usage, duplicated usage and untrusted instructions as separately witnessed cases. |
| Worker loss and disk exhaustion | Kill an executing worker, admit its replacement and deliver the stale completion. Separately force ENOSPC during artifact write and journal write, restore space, and cold boot. Previously committed evidence must remain verifiable. |
| Cancellation and pause | Cancel a child while its parent is stopped and verify eventual slot reuse. Pause during retry and reboot before releasing the hold. An Ant replay later must respect occurrence identity and owner pause. |

## Provider and reporting

Implement the mock provider as a standalone process with versioned behavior scripts, thin real runner protocol adapters, and independent data, control and private ledger endpoints. Record received, accepted, produced, charged and delivered independently. The engine receives only what the case allows it to see. Optional Codex Personal and Kimi via pi-personal trials exercise real integration; publish those separately with actual usage and limits. Deterministic comparisons use the same scripted workload. Neither profile grants publication authority.

Pin both engines, workload and fixture versions, fault schedule, resource envelope and deadlines in a trial manifest. Use collector monotonic time for recovery latency. Report recovered objectives / eligible witnessed recoverable objectives, correct policy outcomes / policy cases, safety violations, scope of unsupported cases, missed faults, timeouts, duplicate calls, repeated steps, tokens, CPU seconds and settlement gaps. A legitimate budget stop or red gate is its own successful policy case. Include raw evidence, causal trace, allocation receipts and matched per-case deltas. Compare only like profiles. Any safety violation is reported even if the run later succeeds.

First distributed qualification requires one clean control and both CI outcomes, real AF submission, provider and Checks fixtures, independent ledger, cold restart and verified job completion. Save the pre-refactor baseline before changing native recovery. Then add gate, budget, authentication, worker death and disk cases. Backend two qualifies by changing only adapter and deployment. No CI workflow or periodic monitor is part of this design.

## Local prerequisites and native smoke

Run native trials on a disposable Linux machine with Git, Python 3.11 or later (including SQLite),
and a pinned AF executable built for that machine. Disk and artifact faults also require util-linux
`unshare`, `mount`, and working unprivileged user and mount namespaces. The provider contract,
comparison tests, and native capability probe only need Python and can run without AF or a broker.

Run from the root of a clean Afactory clone. Replace the example scratch base with an operator-owned
location outside the clone on a volume with enough space. Each invocation retains a fresh trial
directory with private AF state, a test repository, and evidence. Keep all raw evidence there.

```sh
cargo build --locked --bin af
af_bin="$PWD/target/debug/af"
scratch_base=/absolute/path/to/operator-scratch
export AF_DURABILITY_SCRATCH="$(mktemp -d "$scratch_base/af-durability.XXXXXX")"
suite=scripts/durability-e2e

python3 "$suite/native_smoke.py" "$af_bin" "$PWD" green
python3 "$suite/native_smoke.py" "$af_bin" "$PWD" red
```

The smoke uses command Workers, a real local gate, independent evaluation and zero Provider tokens.
It emits the binary digest, source checkout, usage and outcomes. The red control must fail the
required gate. Each launcher exits nonzero when an invariant fails.

## Process restart and metered Provider

These commands use the same variables and private scratch directory as the smoke examples.

```sh
python3 "$suite/native_recovery.py" "$af_bin" "$PWD" green
python3 "$suite/native_recovery.py" "$af_bin" "$PWD" red
python3 "$suite/native_recovery.py" "$af_bin" "$PWD" green --fault expired-auth
python3 "$suite/native_recovery.py" "$af_bin" "$PWD" green --fault wrong-revision
python3 "$suite/native_recovery.py" "$af_bin" "$PWD" green --fault disk-full

python3 "$suite/native_budget.py" "$af_bin"
python3 "$suite/native_budget.py" "$af_bin" --fault lost-usage
python3 "$suite/native_budget.py" "$af_bin" --fault hostile-output
python3 "$suite/native_budget.py" "$af_bin" --fault malformed-usage
```

The restart trials use separate processes on one VM. `recovery-summary.json` records the terminal
outcome, state invariants, HTTP counts, elapsed recovery time and budget and Attempt evidence. The
disk case requires a real ENOSPC from the pressure writer and AF's full-Store diagnostic on a
private 4 MiB tmpfs. The mount disappears with the namespace. JSON and logs live outside the mount.

The budget case uses a private Provider registry, mock executable and separate Scenario and grant
for the funded control. The mock retains its private ledger even when the transport drops usage.
Its HTTP protocol uses `X-Fixture-Operation` and a fixture bearer token. Export the independent ledger
on the fixture host with `mock_provider.py --ledger PATH --export`.

The following checks use temporary fixtures and do not start native fault trials.

```sh
python3 -B -m unittest discover -s "$suite" -p '*_test.py'
baseline="$suite/baselines/2026-11-20"
python3 -B "$suite/compare.py" "$baseline" "$baseline"
```

The baseline self-comparison checks report pairing and retains the actual verdicts in the
[baseline report](BASELINE-20261120.md).

## Compare matched qualification reports

Run `python3 scripts/durability-e2e/compare.py BASELINE_DIR CANDIDATE_DIR` over directories containing JSON trial reports. Report schema `af-durability/trial-report@1` describes the adapter output boundary. Each report has `case`, `profile`, `engine.build`, `inputs`, `expectation`, `fault_witnessed`, `verdict`, `violations`, `metrics`, and `evidence`.

- `inputs` holds SHA-256 digests of the workload, fault and placement manifests, a clock mode, and the integer seed. Pin the manifest bytes outside each engine so both runs receive the same declared workload and fault.
- `expectation` is `control`, `recover`, or `policy`. Use `pass` or `fail` for witnessed cases, `invalid` for an unwitnessed fault or harness error, and `unsupported` for a missing profile capability.
- `metrics` can name `first_progress_s`, `terminal_s`, `outage_s`, `repeated_steps`, `additional_calls`, `simulated_tokens`, `provider_tokens`, `cpu_s`, or `unknown_settlements`. Omit unmeasured fields. `evidence` points to the inspection data and independent ledger that substantiate the verdict.
- Paired results require matching case, profile, seed, expectation, and pinned inputs. The report retains unpaired entries and mismatches, and calculates timing or cost deltas for paired passes.

The neutral comparison schema and fixture contract are exercised with `python3 scripts/durability-e2e/compare_test.py`. Native trial directories retain raw evidence. The two-VM profile exports comparison records with the shared case manifests.

For journal exhaustion, use `native_recovery.py … green --fault disk-full` on Linux with user and mount namespaces. The job uses an unprivileged 4 MiB tmpfs and requires both a real ENOSPC from the pressure writer and AF's own full-Store diagnostic. The private mount disappears with the job. Preserve the already exported JSON and logs outside it.

## Lost infrastructure create acknowledgement

Use the private scratch directory above, the pinned Rust toolchain, cargo-nextest and OpenSSH
client and server on the local Linux fixture machine. The launcher runs focused fleet cases
against the same source and calls the real AF CLI through authenticated local SSH.

```sh
python3 -B "$suite/native_infra_recovery.py" "$PWD"
```

The count-one case loses the create acknowledgement and recovers from another client.
The batch case loses the acknowledgement after the second create. It checks competing consent,
the settled and pending reservations and release of the first child while a second remains
unconfirmed and a third was definitively refused. The VM608 case authenticates the original
historical setup, allocation and release receipts with zero provider effects.

The history checker compares broker VM ID, name and node with CLI identity. It checks that
release affects only the owned child, that an independent observation proves shutdown and
that retained disks remain charged. It runs four falsified histories and one with missing
shutdown evidence. `infra-recovery-summary.json` records both histories and control results.
`nextest.log` records the test run.

## Mac infrastructure lifecycle protocol

On Apple silicon macOS, set `AF_DURABILITY_SCRATCH` to an existing private scratch directory
and run the real CLI against a disposable supervisor fixture.

```sh
python3 -B "$suite/native_infra_recovery.py" "$PWD" --mac-fixture
```

The report retains exact image and disk refusals, lost create and release acknowledgements,
single-slot capacity, separate worker enrollment, a host-constrained native Task run, stale and
released session refusals, retained disk charges, and slot reuse after release. The fixture reports
native qualification as not run.

### Physical Mac qualification

Native qualification needs the owner-authorized allocation host, signed helper, pinned IPSW,
bounded backing image, and pinned guest runtime described in the
[Mac lifecycle instructions](../../docs/infra-lifecycle.md#bounded-macos-host-allocations).
Retain the exact source and binary pins, refusal receipts, the independent in-guest and
host resource observations, and the create and release operation receipts. Record host
unavailability or sleep only with an independent witness. Recheck Task eligibility from a cold
client using the native Task file, pinned context and physical host selector. Run the planned
Task from the enrolled guest with the pinned AF executable, and retain its execution evidence
separately. A missing prerequisite or unwitnessed fault is inconclusive and belongs in a separate
evidence record.

## Bounded load on existing AF workers

Use Python 3.11 or later on the controller and workers. Choose at least two distinct allocated,
running AF-profile VMs and an exclusive operator window. Stage the same suite on the controller
and each VM. Alongside `durability-e2e/`, stage `performance/perflab/` with `__init__.py`,
`af_wire.py` and `af_wire_versions.tsv` from the same checkout. These files are part of the
suite fingerprint and supply the Provider registry version for the native budget case.
The suite directory may have a different name on each machine. The fingerprint uses its
logical file paths and the adjacent `performance/perflab/` paths.
On each VM, use a pinned executable, a fixture checkout and an existing private
scratch directory owned by the broker job user (mode `0700`). Use canonical absolute paths.
Keep scratch separate from the checkout, suite, binary and any live Store. The driver creates a
new run directory and each concurrent case uses isolated repos, Stores, home and fixture services.
The controller uses its loopback API or the configured SSH helper. Fixture workers use loopback
fixtures and synthetic credentials created inside the case.

Save the worker bindings outside Git. Each worker entry has this shape. Replace the example
paths and pins with actual values, and include one entry per allocation in the `workers` array.

```json
{
  "schema": "af-durability/load-workers@1",
  "workers": [
    {
      "worker": "r-101",
      "binary": "/srv/af/bin/af",
      "binary_sha256": "<sha256 of that worker's af executable>",
      "source": "/srv/fixtures/afactory",
      "source_commit": "<git rev-parse HEAD of that checkout>",
      "source_workload": "<load_suite.py pins digest for those fixture bytes>",
      "suite": "/srv/suite/durability-e2e",
      "scratch": "/srv/durability-private"
    }
  ]
}
```

Compute `source_workload` on the controller from the staged fixture checkout with
`python3 -B scripts/durability-e2e/load_suite.py pins /path/to/fixture-checkout`.
Each worker verifies the actual fixture bytes, binary digest, source commit and suite bytes
before admission and again at case launch. The same binary and fixture bytes must be staged on
all selected workers. The controller saves the schedule before submitting any broker jobs.
Preflight refuses active unrelated jobs and checks distinct VM boot identities, scratch ownership,
CPU affinity, available memory, disk and inodes. Reserve one CPU and 1 GiB of available RAM and
disk per slot, plus 256 MiB and 4,096 inodes per retained trial and 4,096 inodes per slot.
Filesystem namespaces for disk faults are probed on each relevant worker. A verified namespace
permission refusal or independent-writer capability refusal reports `unsupported`.

With a fresh evidence directory outside Git, start with the short cohort and repeat it against
the second pinned build using the same placement and fixture inputs.

```sh
python3 -B scripts/durability-e2e/load_suite.py run \
  --profile short --workers /private/baseline-workers.json --repeat 2 --concurrency 2 --seed 0 \
  --evidence /private/baseline-load
python3 -B scripts/durability-e2e/load_suite.py run \
  --profile short --workers /private/candidate-workers.json --repeat 2 --concurrency 2 --seed 0 \
  --evidence /private/candidate-load
python3 -B scripts/durability-e2e/load_suite.py compare \
  /private/baseline-load /private/candidate-load > /private/comparison.json
```

Add `--connect /absolute/path/to/controller-ssh-helper` off-controller. The versioned
[case manifest](manifests/load-cases.json) supplies the ordered profiles. Use `--profile full`
for qualification across all required cases, including both scheduler restart outcomes, both
ENOSPC boundaries and the independent-writer capability probe. The `optional-fixtures` profile
covers authorized gate repair, hostile output and malformed usage. The two-VM broker Checks
profile below remains a separate experiment. Other contract prototype boundaries, such as a
replenished grant, live Providers or remote stale completion, require their own adapter and
evidence. For a pinned custom cohort, pass `--manifest PATH` with the same schema and case IDs.

`report.md` summarizes verdicts and effective load. `report.json` includes evidence references,
fault receipts, native Task and Scenario outcomes, invariants, timing, simulated Provider charges
and separate real Provider token measurements. A correct terminal red gate or budget refusal can
pass. A missed fault, timeout or incomplete harness receipt is invalid and retains its phase and
diagnostic. Checks restart, expired authentication and wrong revision require both a scheduler
SIGKILL with the fixture still alive and ordered create and fault read receipts for the same
persisted check and intent in `ledger-before.json`.

Case overlap and aggregate case wall time use complete monotonic subprocess intervals on each VM,
including failed trials, and throughput counts those intervals. Each interval covers setup,
post-terminal observation, teardown and orphan cleanup. The load runner leaves `terminal_s`
unmeasured because it has no dedicated terminal timing. Worker CPU covers user and system time
reported for the case's reaped subprocesses and excludes preflight and broker overhead. Missing
measurements appear as null in the suite report and are omitted from the neutral records in
`trials/`. An unresolved job submission or wait stops further submissions to that worker. A 503
acknowledgement is reconciled by job ID without sending a second POST. Keep the retained broker
receipts and raw VM directories private.

Compare uses the neutral records and reports aggregate transitions, per-trial verdicts, input
mismatches, missing pairs and missing metrics. Matching binds the case, repeat seed, actual fixture
bytes (including the catalog generated for budget cases), ordered cohort, fault arguments and
deadline, and worker placement and concurrency. Use measurements from paired passes and check
the observed overlap and measurement coverage before interpreting timing or throughput changes.

## Two-VM profile through the control API

The control host runs the trial driver as a finite detached process. AF runs on one existing AF worker and the Checks ledger lives on another. The driver uses the authenticated control API to relay the check request and final receipt. The engine receives a durable pending response until receipt delivery. Separate loopback HTTP cases exercise real socket failures and HTTP status codes. The broker profile exercises cross-VM placement, durable effects, and process recovery within the existing worker network controls.

Use existing AF-profile allocations with no active jobs. On the operator machine, run the preflight
from the repository root with your deployed SSH helper.

```sh
connect=/absolute/path/to/controller-ssh-helper
python3 "$suite/control.py" --connect "$connect" inventory
python3 "$suite/control.py" --connect "$connect" plan af-durability-e2e 4 8 40
```

For a broker smoke, use the controller client with a fresh job name and evidence path. Substitute
your worker allocation, pinned binary, checkout and private scratch path on the worker.

```sh
python3 "$suite/control.py" --connect "$connect" native-smoke --gate green \
  --work-base /absolute/engine/private-scratch \
  --evidence "$AF_DURABILITY_SCRATCH/broker-smoke" \
  r-101 durability-smoke /absolute/engine/bin/af /absolute/engine/afactory
```

For the two-VM run, make this directory available on the controller and each worker, for example by
checking out the same commit on all three. Use a callable control API on the controller's loopback
and existing AF worker job access. Run from the controller clone root with a fresh trial name, two
distinct allocation handles, and an owned private scratch directory on each worker.

```sh
python3 scripts/durability-e2e/distributed_trial.py trial-001 r-101 r-102 \
  /absolute/engine/afactory/scripts/durability-e2e/distributed_worker.py \
  /absolute/fixture/afactory/scripts/durability-e2e/distributed_worker.py \
  "$AF_DURABILITY_SCRATCH/trial-001/control" --result green \
  --source /absolute/engine/afactory --binary /absolute/engine/bin/af \
  --engine-scratch /absolute/engine/private-scratch \
  --fixture-scratch /absolute/fixture/private-scratch
```

The critical sequence is native dispatch, remote check commit, confirmed scheduler death, remote check completion, receipt delivery, and ordinary scheduler cold start. The controller supplies no Run ID or resume command. A nonzero exit from the restart job records an invariant failure when the run settled and emitted complete evidence.

Store the controller's evidence directory under `control/` and the fixture's closed
`checks.sqlite` under `fixture/`. Copy `before.json`, `after.json`, `task-before.json`,
`task-after.json` and `ant.json` from the engine trial directory (the outbox's `root`) into
`engine/`. The `ant.json` is the generated Ant definition the worker passed to
`af ant validate` and `af ant add`.

For older outbox evidence without `fixture_git_tree`, include `engine/provenance.json` with
the engine host in `host`, the trial checkout path (`<outbox root>/repo`) in `repository`,
and that checkout's recorded `HEAD^{tree}` in `fixture_git_tree`. Run the evidence exporter
with the pinned inputs manifest for the case.

```sh
python3 scripts/durability-e2e/export_distributed.py TRIAL_EVIDENCE \
  scripts/durability-e2e/manifests/broker-green.json > BASELINE_DIR/green.json
```

The exporter opens the SQLite ledger read-only and checks the remote commit identity against the candidate snapshot and both AF histories. Compare a new build's report against the prior baseline with the same manifest. The checked-in
manifests pin the historical placement and workload. Use a separate private manifest for a new
placement and keep the original manifests intact. The comparator reports different inputs when pins
change.

## Gate repair, admission and artifact faults

```sh
python3 "$suite/native_gate_repair.py" "$af_bin" "$PWD"
python3 "$suite/native_admission.py" "$af_bin" "$PWD"
python3 "$suite/native_admission.py" "$af_bin" "$PWD" --pause
python3 "$suite/native_artifact_fault.py" "$af_bin" "$PWD"
python3 "$suite/native_writer_loss.py" "$af_bin" "$PWD"
python3 "$suite/native_child_cancel.py" "$af_bin" "$PWD"
```

- Gate repair uses the checked-in implementation generator. It retains the first failed gate
  and the repaired candidate's exact check and evaluation receipts.
- Admission holds one Ant's active slot with a pending check, witnesses `skipped_busy` and verifies
  the next eligible occurrence starts a distinct Task and check. The pause survives restart.
- Artifact pressure uses a private 4 MiB Linux mount for the Task CAS and requires both the
  pressure writer's ENOSPC and AF's CAS error on the second Task's prepared intent. It exports
  the prior object digests, the original and reopened wait, and the final Scenario and Task
  records. The original scheduler is killed while full. After capacity returns, an ordinary
  scheduler restart must complete precisely one Task under the original intent and deadline.
  A binary that witnesses ENOSPC and leaves the Scenario failed yields a failure verdict.
  Use `--file-checks` when loopback sockets are unavailable. The private trial scratch volume
  must meet AF's normal sandbox disk floor.
- Writer loss verifies and kills the fixture command Worker's exact AF Writer ancestor. The
  scheduler recovers through the production lease. The trace records any attempted orphan reply.
- Child cancellation retains the exact process-scoped cancel receipt and requires replay to
  honor it as a child-level stop.

A local Linux replay on 2026-11-23 used the file-backed Checks fixture because the sandbox
refused loopback sockets. Both binaries encountered errno 28 during the second Task's CAS
preparation and preserved the first Task and all 164 prior CAS objects. The predecessor stayed
failed after restart. The candidate retained the prepared intent and deadline and completed one
Task after restart. The trial exports the raw CAS digest lists and native JSON receipts for both
outcomes. This replay covers the recovery behavior on one host.

Use `--clean` with the two-VM driver for the undisturbed broker control.

Supply `--trace TRACE_FILE` to the distributed exporter to write the neutral sequence with verified evidence digests. Check the exported sequence separately with `check_trace.py CASE TRACE_FILE --evidence-root TRIAL_EVIDENCE`. A transition pass and a terminal invariant failure can appear together.

## Portable Worker replacement contract

```sh
python3 scripts/durability-e2e/worker_failover.py ENGINE_ADAPTER \
  scripts/durability-e2e/manifests/worker-failover.json TRIAL_EVIDENCE
```

The driver sends JSON to an executable adapter on stdin and receives JSON on stdout. Every call carries the pinned trial inputs and the private evidence directory. The adapter surface is:

| Action | Evidence |
|---|---|
| `capabilities` | Return the engine build, supported capabilities, and provenance. The independent Worker profile requires remote Worker placement/replacement and a stale-completion delivery path. |
| `start` | Submit an authorized Scenario through the engine's ordinary entry point and return its stable identity. |
| `observe` | Export an append-only causal trace with evidence file and SHA-256 digest for every observation. Worker facts carry the allocation and Attempt identity. |
| `isolate_worker` | Apply the loss to the original fixture-owned Worker. The separate Worker-loss observation proves the fault fired. |
| `deliver_stale` | Release the original buffered completion after a different allocation verifies its replacement. Preserve the original Attempt identity and independent usage evidence. |

The engine owns fencing, replacement, acceptance, and release of admission. The test adapter owns fault injection and extraction of durable evidence. Keep the final check pending until the stale delivery has been witnessed. Assertions require all milestones including late usage reconciliation and admission reuse. An unsupported capability exits 3 before any Scenario starts. The native baseline demonstrates that path with `native_worker_capabilities.py` and includes its result in the comparison cohort. The driver tests exercise the phase ordering, the same-allocation rejection, and the unsupported outcome.

Run the native capability probe from a clean clone with the same scratch variable.

```sh
python3 scripts/durability-e2e/worker_failover.py \
  scripts/durability-e2e/native_worker_capabilities.py \
  scripts/durability-e2e/manifests/worker-failover.json \
  "$AF_DURABILITY_SCRATCH/native-capability"
```

This exits 3 and writes the capabilities and unsupported report. The live probe exercises the
adapter contract without inspecting a binary, so it reports the build as `unprobed`.
The [retained unsupported result](baselines/2026-11-20/worker-failover.json) records the historical
build digest.

### Fresh Task journal exhaustion

Use `python3 scripts/durability-e2e/native_task_journal_fault.py AF SOURCE open` and
repeat with `proposal`. Use a debug build of `af` for the observation barriers.
Set `AF_DURABILITY_SCRATCH` to a private scratch directory. The Linux trial puts only the
native Task journal and its SQLite sidecars on a private 4 MiB tmpfs. It fills that volume
at the named boundary and records the actual ENOSPC and the kernel's typed capacity
diagnostic. The Scenario Store and CAS stay on the scratch filesystem.

The trial retries while the journal is full, then restores space and loses the driver's
response after the plan proposal commits. A final resume must bind the original plan,
settle the original intent within its original deadline, and record exactly one Task
execution with zero model spend. The evidence directory contains the native history,
Scenario observations, pressure witness and earlier accepted Task receipt.

## Cluster metadata qualification

The metadata driver executes the built AF binary through `cluster init`, `status` and
`metadata`. It records AF replies with native voter IDs, Raft terms, revisions, exact request
identity and durable dispatch readback. The separate checker evaluates that file and can reject a
history even when all commands exit normally.

Run the offline wire fixture with the built binary. This fixture uses a process-local simulated
etcd gateway and checks AF's command and transaction behavior without network or provider effects.
It covers a last-slot race and budget refusal, stale epoch, lost replies both before and after
commit, loss of two voters, leader change, and compaction plus suffix recovery. It also refuses
mutated histories and starts a standalone local Task command with the cluster profile absent.

```sh
AF_CLUSTER_TEST_BINARY="$PWD/target/debug/af" python3 -IB "$suite/test_cluster_metadata.py"
```

For lab qualification, use a separate preauthorized disposable namespace per case in the
[pinned three-voter profile](../../docs/cluster-metadata.md). Provide explicit endpoint and TLS
references through the profile under the supplied XDG config root. Keep the stdout history and
the independent service witness files in private scratch. Supply the exact candidate binary.
Start with `--case race`; the other cases require an explicit supervisor hook.

```sh
python3 -B "$suite/cluster_metadata.py" "$af_bin" lab "$lab_config" "$trial_directory" --case race
python3 -B "$suite/cluster_metadata_judge.py" "$trial_directory/history.json"
```

The driver passes one step name as an argument to the supervisor hook and a JSON packet on stdin,
and expects a JSON object on stdout. The hook belongs to the allocated disposable lab resources
and should preserve its native evidence for independent inspection. The driver never invokes a
provider lifecycle tool. For a missing hook or a failed/unsupported step the trial exits nonzero.

| Case | Required live controls |
|---|---|
| `leader` | `isolate_leader` partitions the named voter's peer links while leaving its client endpoint reachable. `restore` heals the partition. Wait for the other two voters to elect a new leader before returning from isolation. |
| `outage` | `stop_two` stops both voters except the named survivor. The `sample` step independently checks service state on each guest and returns `observed_ns` on the driver clock and a `voters` map with `host`, `boot_id`, `running` and `activation` for each voter. `restore` starts the voters and waits for quorum. The sample must bracket the AF requests on the same boot and service activations. |
| `reply-loss` | `arm_reply_loss` targets the named operation's compare-and-write on the selected voter through the authorized lab fault path. When `commit` is true, forward the proposal, retain the etcd commit revision and drop the client reply. Otherwise drop the proposal before forwarding. `disarm_reply_loss` restores the path and returns `operation`, `forwarded`, and, for a committed proposal, the native `revision`. Run separate trials for each branch and use `--expect-replay` for the committed branch. |
| `watch` | `compact` compacts the isolated etcd deployment at the supplied revision and waits for the compacted prefix to be observable by the next AF client. |

Retry the original request ID after quorum recovers. The checker requires one durable dispatch
and one debit, read through fresh AF processes on each pinned endpoint. The outage test accepts
either a new commit or a replay after quorum recovers. The two-voter stop can refuse the
pre-transaction linearizable read before sending any proposal. The separate reply-loss
cases require a witnessed mutation boundary and exercise each ambiguous write outcome. A direct
etcd probe only establishes a fault witness. It does not qualify AF product behavior. Sealed
restore and artifact recovery are unsupported in this metadata slice.

The checker reports `incomplete` when an outage service-state sample or a required cold
endpoint readback is missing and the available evidence passes every check. A service restart
during the outage, a reused guest boot ID or an invalid readback produces `rejected`, even when
other evidence is missing. Both verdicts exit nonzero.

## Cluster artifact qualification

Run the offline receipt judge tests:

```sh
python3 -IB "$suite/test_cluster_artifacts.py"
```

To include native Work and Gate execution, set `AF_CLUSTER_TEST_BINARY` to the built AF binary.
The fleet integration test also runs
`NativeAdmission.check_mac_claim_requires_dispatch_binding_and_authenticated_epoch`.
It covers two separately planned Task claimants, the protected-prefix permissions simulated by
the gateway fixture, epoch tampering with an invalid signature, and successful execution by the intended Task.
The driver edits a writable copy of the pagination fixture, including when AF supplies it
from a read-only check Snapshot.
The native artifact fixture uses `AF_CHECK_SCRATCH`, then `TMPDIR`, then the checkout's ignored
`.scratch/` directory. That volume must meet AF's production free-disk floor.

For live cases, use a fresh separately authorized namespace on each run, three independent
persistent mounts and the pinned candidate binary. Follow the
[artifact attach instructions](../../docs/cluster-artifacts.md). The driver launches each AF
command in a new session directory, checks the native receipts with the pinned public keys, and
checks the cluster, generation, namespace, physical version, length and domain-separated content
ID of each cold download. A zero exit from a catalog command is insufficient to satisfy the read
checks.

For `baseline`, `host_loss` and `missing_bytes`, the driver plans native implementation Tasks
with captured Work and Gate input declarations, claims each dispatch and invokes `af task run`.
The assigned commands write witnesses from their verified inputs. The driver independently
hashes those bytes, reads the exact acknowledgement from the catalog, and checks the native
Task result and Gate verdict. An unreadable version must leave the affected command unstarted.
Use at least two slots and budget units for `baseline`, six for `host_loss` and four for
`missing_bytes`. The profile holds the slots until the end of the trial. The component fixture
also drops an acknowledgement reply after commit, kills a writer before launch and verifies
exact Task retry and result replay. Real volume persistence, crash boundaries on the replicas, and physical failure
tolerance require the live trial.

```sh
python3 -B "$suite/cluster_artifacts.py" --binary "$af_bin" --config "$lab_config" \
  --context lab --case baseline --evidence "$trial_directory/artifacts.json"
```

Fault cases take an explicit `--hook` from the supervisor of the disposable resources. The
hook receives a JSON request on stdin with `case`, `action` (`arm`, `checkpoint` or `restore`), `context`
and version or replica selectors. It returns that exact `request`, `confirmed: true`
and its independent witness. The driver retains native command results and hook responses.
Preserve the independently observed host, guest and disk mappings and any operator proof of
the boundary where each fault took effect.

| Case | Required evidence from the supervisor |
|---|---|
| `before_sync`, `after_sync_before_ack` | Interrupt enough replica calls to suppress quorum at the respective native CAS boundary. Record the version and whether the directory sync finished before the interruption. |
| `after_ack_before_commit`, `after_commit_before_reply` | Suppress the catalog proposal or the response respectively. Record the two acknowledged versions and, for a lost successful reply, the actual commit revision. The retry after a lost successful reply must return a replay receipt. |
| `publisher_partition`, `catalog_loss` | Isolate the publisher from the metadata quorum, or stop enough metadata voters to lose quorum. Preserve the resulting transport and quorum read evidence. |
| `host_loss` | Remove the selected host's metadata voter and artifact endpoint through the fetch and both Work and Gate executions. Record physical host identity and the outage interval. |
| `corruption`, `missing_bytes` | Corrupt the named replica, or hide every acknowledged replica's bytes while retaining the committed catalog entry. Record the affected versions and independent raw reads. The repair must return a receipt from the replica whose bytes were corrupted. During `missing_bytes` the driver requires a claim and a pending execution for each kind to refuse, with no local handoff, child launch, debit or dispatch change. |
| `publish_gc_race` | Pause publication while its staging lease is live. Confirm that boundary at `checkpoint` so collection must refuse before publication resumes. |
| `delayed_delete` | Prevent acknowledgement on at least one replica after the deleting mark. Restore it after publication of a new physical version of the same content. |
| `cross_project` | Pass `--other-context` for a distinct foreign namespace. The driver checks attachment before attempting the foreign fetch. The foreign client lacks the original namespace's credentials and endpoint grants. |

The offline native wire fixture uses signed synthetic placements and replaces the two transport
programs. The standalone SSH fixture runs with Python's `-IBS` flags and checks the replica's
pinned host key. Synthetic Ed25519 keys and signed placements are prepared once per judge
process, then copied to private trial directories. The trial checks cold Work and Gate
execution, failover, missing and malformed bytes, failed commands, replay refusal at
execution, read-pin expiry and catalog retirement during admission replay. Live disk
persistence and physical host loss require the independently witnessed live cases. Provider
failover and backup restore are outside this driver.

### Required Mac placement for a direct Task

The offline direct Task trial uses local processes and simulates the required host label.
Use the separate live mode with an attached disposable cluster, a fresh namespace and a
separately provisioned Mac running the candidate AF build. Pin its SSH host key and use a
builder account with read and write grants for the cluster artifacts and no model credentials.
Provision and advertise the compute session and provision the Mac epoch without advertising it.

Confirm a direct Task using the pagination fixture with
`--require-host root.nodes.check=macbook` and run its compute stage. In this copy of the
fixture, make the pagination check print its machine witness before the existing assertion.
Use the following Python statement in the check's `-c` argument:

```python
import os; print("cold-gate-host", os.uname().nodename, os.uname().sysname, os.uname().machine)
```

Start the live trial while Task show reports `placement_wait` for the published candidate on
that Mac. Use absolute paths for binaries and config directories. The Mac config argument
is the remote `XDG_CONFIG_HOME`.

```sh
python3 -IB "$suite/test_cluster_artifacts.py" --live-mac \
  --binary "$af_bin" --config "$lab_config" --context lab --scratch "$scratch" \
  --evidence "$trial_directory/direct-mac.json" --task "$task_id" \
  --compute-worker compute --compute-epoch 1 --mac-worker builder --mac-epoch 1 \
  --mac-label macbook --mac-hostname "$mac_hostname" --mac-arch arm64 \
  --mac-binary "$mac_af_bin" --mac-config "$mac_config" \
  --ssh-config "$ssh_config" --ssh-host "$mac_ssh_alias"
```

The trial independently reads the pinned SSH peer's hostname, OS and architecture, starts
the dedicated builder session, and checks the accepted Gate result and the Gate process's
machine witness in its replicated receipt. It answers the exact Decision and finishes the
original Task on the compute worker. Keep the resulting JSON with the host provisioning
evidence. The wire fixture and the live Mac trial produce separate results.

## Native Report Collection

Run the cold-process qualification against a debug AF binary. The debug observation barrier lets
the harness kill a real process after it durably reserves analysis and before it groups Reports.

```sh
export AF_DURABILITY_SCRATCH=/path/to/private/scratch
python3 -I scripts/durability-e2e/native_report_collection.py target/debug/af "$PWD"
```

The trial retains independent producer receipts, the central checkpoint at analysis interruption,
the replayed receipt, and cold observations of manual and Ant Runs. It checks both backlog and
collection delivery orders, acknowledgement loss, producer disconnection, catch-up, an excluded
Project, and grant revocation. The three-voter etcd wire fixture takes two endpoints offline.
The native metadata CLI verifies that the survivor refuses a linearizable read and write.
A local Report is captured while the quorum is unavailable and reaches the collection after
restoration. An independent SQLite reader checks the native Task journal before, during, and
after the faults, along with the Task's execution and spending records. Recovery retains the
frozen batch budget and cutoff. Deduplication, split and reanalysis preserve origin and evidence
identities, and manual Run replay preserves the original cursor after a later Run advances it.

The functional gate also runs `scripts/test-durability-report-collection-quorum.py`. It uses
the same quorum fault, checks Task history and spend independently, and catches up via signed
file exchange. The initial Ant start is 15 seconds ahead to allow for cold registration,
enable, leader change, and both pre-due ticks under CI load. The 20-second period gives the
lost replies, leader failover, cold recovery and pause race time to finish before the next
occurrence, with the existing 7,750 ms lateness limit. The replacement starts 8 seconds ahead
to leave time to validate the changed pin, refuse the old confirmation and race the confirmed
replacement with a cold tick. The test checks the real pre-due and post-due boundaries and
records millisecond offsets from due, returned modes and durable run counts in the
schedule witness and test output.

Run both quorum cases normally and with fixed elapsed delays using the same debug binary.
The delayed run adds 3.1 seconds before the uncertain pre-due tick, 8.1 seconds before the
pause race and 2.6 seconds before the replacement race. Each delay exceeds the corresponding
former margin while leaving the clock, CLI, and assertions in use.

```sh
export AF_REQUIRE_OVERLAY_CONFINEMENT=1
export AF_DURABILITY_BINARY="$PWD/target/debug/af"
AF_DURABILITY_SCHEDULE_DELAY=0 python3 -I scripts/test-durability-report-collection-quorum.py -v
AF_DURABILITY_SCHEDULE_DELAY=1 python3 -I scripts/test-durability-report-collection-quorum.py -v
```

With no explicit scratch directory, it uses the external gate target's
`af-report-quorum-scratch` directory when writable, then the system temporary directory.
For a standalone run, set `AF_DURABILITY_SCRATCH` outside every checkout on a volume that
meets the native Task's free-disk floor. AF refuses the Scenario authority if a scratch
ancestor contains `.git`. The e2e case exercises mounted collection, interrupted analysis,
and Ant runs.

### Recorded Linux quorum qualification

The candidate CLI was built in the checkout's default `target/` with Rust and Cargo 1.88.0
using `cargo build --offline --locked -p af --bin af` (exit 0, 5m 28s). It reported `af 0.15.4`
for `x86_64-unknown-linux-gnu` with `commit` equal to `unknown` in the supplied source Snapshot.
The SHA-256 of `target/debug/af` was
`06361f7c8056d44141d6a27be27599fb9f33cb5447ebad002a450c87c68d34d6`.
The SHA-256 of the candidate `native_report_collection.py` was
`e58a3c617b8aa78994f4af0632dc44ddfc727f8de9e5fc6ed04ab6dc20b44e81`.

The commands below mounted the source read-only and gave each invocation a fresh, private
12 GiB scratch filesystem for the native Task's 10 GiB free-disk floor.

```sh
umask 077
for delay in 0 1; do
  bwrap --bind / / --dev /dev --ro-bind "$PWD" "$PWD" --size 12884901888 \
    --tmpfs /dev/shm --chmod 0700 /dev/shm -- \
    env AF_REQUIRE_OVERLAY_CONFINEMENT=1 AF_DURABILITY_BINARY="$PWD/target/debug/af" \
    AF_DURABILITY_SCRATCH=/dev/shm TMPDIR=/dev/shm \
    AF_DURABILITY_SCHEDULE_DELAY="$delay" python3 -I scripts/test-durability-report-collection-quorum.py -v
done
```

Both invocations passed `test_capture_and_catch_up_preserve_native_task_history` and
`test_scratch_stays_outside_source`.

| Run | Selected | Passed | Failed | Errors | Ignored | Skipped | Seconds | Exit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Normal (`0`) | 2 | 2 | 0 | 0 | 0 | 0 | 68.585 | 0 |
| Delayed (`1`) | 2 | 2 | 0 | 0 | 0 | 0 | 68.499 | 0 |

Offsets are milliseconds from the relevant due time. Each pair shows the observed start and
return or refusal. Run counts and outcomes apply to both invocations except where specified.

| Observation | Normal offset (ms) | Delayed offset (ms) | Durable runs | Outcome |
| --- | ---: | ---: | ---: | --- |
| Uncertain tick | −14610 to −14488 | −11529 to −11397 | 0 | Clock uncertainty refusal |
| Pre-due tick | −14487 to −13956 | −11397 to −10858 | 0 | `outage-reports` disabled, `scheduled-reports` enabled |
| Lost uncommitted reply | +571 to +835 | +575 to +889 | 0 | Acknowledgement lost |
| Lost committed reply | +878 to +1146 | +955 to +1245 | 0 to 1 | Acknowledgement lost |
| Recovery tick 1 | −18693 to −18252 | −18532 to −17929 | 1 | Enabled |
| Recovery tick 2 | −18693 to −17398 | −18532 to −16831 | 1 | Enabled |
| Pause acknowledgement | −17269 to −17050 | −8634 to −8438 | 1 | Paused |
| Pause race finished | −17269 to −17023 | −8634 to −8437 | 1 | Racing tick paused normally and enabled with delay |
| Paused due tick | +550 to +718 | +550 to +709 | 1 | Paused, occurrence skipped without a reservation |
| Replacement race tick | −7770 to −7457 | −5123 to −4902 | 1 | `Cluster Ant state changed`, CLI exit 1 |
| Replacement cutover upper bound | −7583 | −4981 | 1 | Paused, generation 2 |
| Replacement due tick | +551 to +1783 | +550 to +1829 | 1 to 2 | Enabled |
| Replacement replay tick | +1783 to +1936 | +1829 to +1982 | 2 | Enabled |

The recovery tick rows use the shared launch observation for the pair. In the delayed run the
uncertain tick, pause race, and replacement race started 471 ms, 3366 ms, and 377 ms after
their respective former deadlines. Both pre-due ticks still left zero runs. The pause race
finished 8437 ms before the new next due time, and the generation 2 cutover bound was 4981 ms
before replacement was due. Both runs checked the single child dispatch, signed catch-up,
the two captures, and the unchanged native Task witness.

The normal and delayed verbose log SHA-256 digests were
`fa833ce299d2e4065eb07d3c59d32227fa542966bf30cabd3f76946a3ebac223` and
`4ec9616892217a2cf81966c79034646f68a6bc4b8ca930657e16900c26d14b27`, respectively.

### Cluster Scenario qualification

The `NativeScenario` cases in `test_cluster_artifacts.py` use the existing metadata and
artifact wire fixtures with cold AF processes. They drop Run admission and child confirmation
replies after commit, remove the original controller's checkout and Store, and kill a
replacement controller during the Gate Decision wait. The judge checks the original
confirmation revision, immutable child identity, one reservation, native Decision and
content-addressed Task result. A second case cancels the parent while its evaluator process is
unsettled and checks the quorum receipt and refused completion. The offline case removes all
cluster profile files and checks local Scenario execution and an untouched wire journal.

```sh
AF_CLUSTER_TEST_BINARY="$af_bin" AF_DURABILITY_SCRATCH="$scratch" \
  python3 -IB "$suite/test_cluster_artifacts.py" NativeScenario
```

Set `AF_CLUSTER_SCENARIO_EVIDENCE` to an existing directory to retain `succeeded.json` and
`cancelled.json`. The Rust integration test validates those records and their child bindings
against the shipped cluster Scenario schemas. The cancellation case uses a private fixture
copy and refreshes the evaluator pin with `af catalog digest` before planning the child Task.

Live Scenario qualification requires a successful direct Task qualification receipt from the
same attached cluster profile, including its namespace and generation, using the candidate
binary. Check the retained direct confirmation, native passed Gate receipt and accepted
completion before starting live Scenario work. An offline wire-fixture result cannot satisfy
that prerequisite. Keep the live controller and Worker process evidence, the original
confirmation and child binding, the Decision and acceptance receipts, and the acknowledged
cancellation fence with the corresponding quorum revisions.
