# ADR for #1262 — Isolate Provider kinds from Task wire versions and bind admission to compiled authority

## Findings

The compiled binary has the authority to say which Providers it can run. Today that decision is partly duplicated in JSON Schema. An unfamiliar kind can already satisfy the name grammar in task-contracts v5, while its Provider-specific conditions determine whether a model binding may omit a principal or must carry Pi SDK evidence. Conversely, a legitimate new CLI cannot appear in several public documents without changing their enumerations. Moving only the kind enums would leave independent barriers in discovery, model catalog reporting and persisted graph identity.

The graph is the consequential version boundary. The compiler writes the admission receipt type into a node’s result port, serializes the graph to CAS with the Task revision and engine as inputs, and records both engine and graph IDs in the Execution Plan. The engine descriptor itself fixes the graph format. Updating the receipt reader alone would leave a plan capable of naming an old admission contract. The graph, engine and plan must advance together.

The supplied design records the historical Antigravity change as touching 280 files, including five dedicated implementation files. This is historical evidence from the design. No comparison or measurements were bound for this Task. The footprint of a subsequent Provider, runtime performance and live CLI conformance have not been measured here.

## Decision and authority boundaries

Proposed decision, dated 2026-11-28, binding on reviewed merge. Define ProviderKindId as an exact ASCII full-string match for `^[a-z][a-z0-9-]{1,31}$`. Reject leading or trailing whitespace, line terminators, case folding and normalization. Apply the same spelling wherever the five Provider documents serialize an implementation kind, including fields spelled kind. Keep the machine-local registration ID, the Provider kind and the account principal distinct.

The af binary owns one ALL_PROVIDERS registration table. Build an immutable ProviderCatalogView from its linked drivers and refuse invalid or duplicate descriptors before use. The dependency-neutral af-provider-api defines the identifier, authority tags, descriptor and view. Lower layers receive the view explicitly. ProviderSpec remains the machine-local registration record. A schema match, a CAS payload, an installed executable, a registry entry or a Worker declaration cannot register a driver.

Rust must resolve each kind through this view at four boundaries. At registry load, validate every row’s transport-specific fields, reject the whole invalid registry and preserve its bytes. At Task compilation and planning, resolve the package requirement and selected registration, require agreement, validate model and effort under the descriptor’s policy, and run required strict-output preflight before admission or charge. At Store replay, validate recorded kinds, authority variants, artifact types and graph lineage using the release’s compiled view. Replay verifies captured evidence without substituting fresh discovery for historical facts. At dispatch, re-resolve the exact planned kind and registration, verify current authority against the captured proof, and grant only the planned driver its declared inputs. Unknown kinds, wrong variants, stale proofs and conflicting bindings fail before prompt delivery. An unknown kind that satisfies the wire grammar must fail independently at each boundary.

## Worker execution and independence

Replace WorkerExecutionV3 with WorkerExecutionV4. Keep command execution a closed, fieldless command variant. A model binding retains provider, provider_kind, resolved model and effort and requires a closed, tagged authority object. Define principal_present with a required nonblank principal_id, principal_unavailable with required principal_id equal to null, and pi_sdk with a required principal_id and the full typed PiAuthority proof. Disallow additional fields and reject absent tags, omitted principals and cross-variant fields. The descriptor declares which variants it can produce and the representation it verifies. Claude and Codex require present identity. Antigravity permits an admitted digest or genuinely unavailable identity. A new CLI may reuse those variants only with the corresponding evidence. A label, path or synthetic digest cannot stand in for an account.

For pi_sdk retain identity_mode, backend, auth_method, sdk_version, sdk_entrypoint, node_program, auth_context_id, model_config_id and adapter_policy_id. Preserve the pinned SDK, absolute-path, digest, backend/model spelling and effort checks. The openai-codex account mode requires OAuth and a digest principal. Unavailable mode requires the admitted non-openai-codex backend and a null principal. Carry backend and sdk_entrypoint through registration and setup. Preserve exact native catalog matching, host prepare/acknowledgement, recheck before releasing a prompt, and kernel-granted sandbox-readable roots. Pi remains explicit-config-only and uses its SDK transport.

Preserve independence checks on effective Worker packages, canonical Provider kinds and resolved models. distinct_principals requires known unequal account identities. Two registration aliases for the same principal fail, as does either model participant with an unavailable identity. Command-worker package independence retains its separate policy. A descriptor may select an established authority shape. Adding a new proof shape requires its own versioned decision.

## Discovery and model catalog documents

In provider-detect v6, the serialized install-suggestion array is install. Set maxItems to 32 for both install and binaries. Apply ProviderKindId to binary, install and candidate kinds. Remove the per-kind command and docs enums and their conditional const pairs. Keep closed row structures. Require a nonempty display command matching `^[ -~]{1,512}$` and an HTTPS docs value of at most 2048 ASCII characters matching ``^https://[A-Za-z0-9.-]+(/[!-~]*)?$```.` Require a full match, including refusal of trailing controls. Rust verifies each complete kind, command and docs tuple by exact equality to that discoverable CLI’s compiled ProviderDescriptor. Emit one hint per missing scanned CLI and one binary row per found scanned CLI. Reject duplicates and over-bound catalogs at admission instead of silently truncating results. Commands are display text and grant no execution authority.

The existing positive URL cases are ``https://code.claude.com/docs/en/setup```,` ``https://developers.openai.com/codex/cli```,` and ``https://antigravity.google/docs/getting-started```.` Each has the literal HTTPS prefix, a nonempty host composed entirely of lowercase letters and dots, and a slash-prefixed printable path. The slash inside the Codex and Claude paths and the hyphen in getting-started are all in the path character range. All three satisfy the proposed pattern and length bound by inspection. Keep these literal positives in schema parity tests alongside a valid-looking URL paired with the wrong kind, which Rust must refuse.

In candidates[].markers, retain unique entries and replace the enum with bounded single-component names matching `^[.]?[A-Za-z0-9_-][A-Za-z0-9._-]{0,125}$`. This admits existing hidden basenames and excludes empty names, dot, dot-dot, separators, tilde expansion and controls. Rust requires exact membership in that kind’s compiled marker declarations. Model a marker’s probe location separately from its basename. For the existing Claude default-directory fallback, the descriptor designates the specific home sibling and the existing regular-file predicate. In v6 serialize its basename .claude.json in place of the v5 display label ~/.claude.json. The reader never interprets a marker as a path. Probe by name without following links or reading marker contents, including the fallback when directory listing is unavailable. Preserve canonical directory deduplication, unsafe-directory refusal and locked detect --apply recheck through the same registration path as add.

In provider-models v6 replace the catalog row’s adapter-specific source enum with a full-match bounded printable ASCII string `^[ -~]{1,128}$`. Rust requires exact equality with the source declared by the resolved descriptor. Preserve the separate closed freshness and outcome vocabularies, model page bounds, SDK catalog evidence and native-versus-static validation policy. A plausible source from a CLI, cache or different descriptor fails. The generalized metadata fields permit new reviewed install hints, marker names and catalog sources without extending the schema.

## Version map and reference ownership

Ship one coordinated cutover. The following arrows specify old and new versions for writers, readers and inventory. Registry TOML version 5 → 6 and provider-registry schema v5 → v6. Provider public output tags and their matching schemas advance together: provider-status 7 → 8, provider-models 5 → 6, provider-detect 5 → 6, and CLI provider-setup 3 → 4. Registry CLI and SDK shapes remain disjoint and deny unknown fields. Descriptor validation requires the correct shape for the resolved kind. The dedicated pi-provider-setup v4 keeps its SDK-specific payload. provider-auth v1 keeps its closed private handoff authority. A newly authorized handoff flow requires a separate provider-auth version decision.

Retire urn:af:schema:task-contracts:5. Its successor is the following split, with each new owner at v1 and no forwarding monolith. For every former reference ending in #/$defs/X, substitute urn:af:schema:OWNER:1#/$defs/X according to this exhaustive ownership map, including local and fully qualified references inside moved definitions. Keep each unaffected definition’s accepted instance set identical.

task-primitives owns name, github_destination, package, digest, artifactType, text, cardinality and fact.
task-revision-contracts owns artifactInput, authority, reserve, limits, requiredOutput, obligation, provenance, choice and taskRevision.
task-pipeline-contracts owns affinity, port, inputPort, outputPort, contract, valueRef, slot, operator, condition, node and applicability.
task-provider-contracts owns piAuthority, workerExecution, binding and independence, plus the new Provider kind and authority definitions. The five Provider-facing schemas reference the common kind definition.
task-plan-contracts owns dependency, origin, executionPlan and planDecision.
task-result-contracts owns taskPhase, taskResult and resultOutput.
task-review-contracts owns reviewHistory, continuation, claimVerification and repairAssessment.

Persisted model bindings move to the tagged execution shape. `af/ExecutionPlan@5` → `@6` and execution-plan v5 → v6 use the split executionPlan definition. `af/TaskProviderAdmission@5` → `@6` and task-provider-admission v5 → v6 use the new model execution proof. The readiness context embeds this receipt, so `af/TaskProviderContext@3` → `@4` and task-provider-context v3 → v4. Change the readiness writer and validator together. Keep the exact plan ID, selected bindings, invocation policy and fixed capability-probe lineage checks.

`af/CompiledTask@4` → `@5,` the graph payload af.compiled-task/6 → /7 and compiled-task schema v6 → v7. Emit `af/TaskProviderAdmission@6` as the required, single, unbound result of every ProviderAdmission node. Enforce the operator-specific result signature during typed graph validation, including when a syntactically valid artifact-type string names the retired `@5.` Capture and load the new CAS artifact type. Trusted recompilation must reproduce the payload, producer, Task revision and engine input lineage and subject rule. Refuse a current plan referencing an old graph, a relabeled graph with the retired port, or a graph with substituted inputs, even if its digest verifies.

The CAS Task Engine descriptor advances af.task-engine/4 → /5 and task-engine v4 → v5. Its graph constant advances af.compiled-task/6 → /7. Update the engine writer, binary-digest and version identity checks, graph lineage, Execution Plan engine_id, scripts/contract-inventory.json and captured_engine_names_the_current_graph_and_matches_its_schema. Refuse retired af.task-engine/4 both directly and through an otherwise current graph or plan. Changing the graph string inside an old engine descriptor is also invalid.

Public `af/task-inspection@23` → `@24` and task-inspection v23 → v24 embed the new plan and compiled-task v7 graph. Public `af/task-plan-inspection@7` → `@8` and task-plan-inspection v7 → v8 embed those changed plan and graph projections. For reference-only consumers retarget the exact fragment: experiment-execution-plan v3 uses the compiled node and allowance definitions, preflight-report v2 uses owned_children, token_scopes and experimental_slots, and task-list-entry v5 uses the inspection deliveryReceipt definition. Keep those fragments’ structural contracts stable. Enforce the ProviderAdmission signature on actual admission graphs. The experiment child definition and allowance stay structurally identical. Task list, attention and GC consumers of task-list-entry retain their current versions. The collected-inspection tombstone only describes the full inspection in prose. Update its reference in that description.

Explicitly exclude two projections from wire-grammar narrowing. In task-report v4, provider_kind uses $defs/name. Retarget that reference to the identical primitive name definition. In implementation-startup-scope v2, provider_kind remains a string with minLength 1 and maxLength 4096. Retain their wire versions and enforce compiled-kind membership in Rust when materializing or admitting a Provider identity. All other consumers of moved, shape-identical fragments, including task-diff and task-cancel-request, receive the mechanical reference substitution only. Follow references by fragment to their transitive leaves. An embedded changed instance set requires a containing version bump. A digest-only link requires validation of its target’s current type and lineage. Neither a filename-only dependency analysis nor a blanket version increment satisfies this rule.

## Operator cutover and rejected alternatives

Finish or abandon active Tasks using the exact pinned release that wrote their Store and v5 registry. If historical access is required, retain that release with its isolated historical Store and registry. Start the new release with fresh state and deliberately register Providers through the current v6 writer. The new release must refuse retired artifacts, engine descriptors, graphs, plans, contexts and registries. Refusal must preserve unreadable registry bytes. Every current-release write must replay identically, including accounting, evidence and approvals. ADR-0145 and ADR-0113 rule out in-place migration, aliases, old readers and fallback replay.

Reject another global Provider enum because each compatible driver would again change unrelated wire versions. Reject accepting any well-spelled kind because an identifier alone supplies no execution authority. Reject untyped authority or an optional bag of SDK fields because either permits fabricated independence or incomplete proof. Reject carrying the old graph or engine identity across a changed result signature because the persisted compiler input and the admission contract would disagree. Reject importing adapters into contracts, telemetry or planning because those layers would acquire a second registration site and create dependency cycles.

## Acceptance tests

Use reviewed functional and e2e entry points. Exercise registry, compile/plan, Store replay and dispatch independently with a known kind, a well-spelled unregistered kind, malformed IDs, a mismatched descriptor and wrong-kind SDK settings. Cover every authority branch, a missing tag, unknown fields, missing or false principal evidence, aliases, same-principal refusal and unavailable identity under distinct_principals. Verify Pi SDK/model recheck, prompt withholding and granted readable roots. Preserve confinement, invocation compatibility, model-switch refusal, retry classification, exact charges and explicitly unknown usage. Dropping or disabling the bounded telemetry Tap must leave settlement and cleanup identical.

Capture, inspect, resume and replay current CLI and SDK Tasks through their normal entry points. Validate the actual serialized engine, graph, admission port, context, plan and both inspection documents against their current schemas. Exercise retired types and mixed generations independently, including a v7 graph with an `@5` admission result, an `@6` plan naming an `@4` compiled graph, a v5 engine declaring graph /6, and a current graph bound to engine /4. Require refusal before dispatch and verify that current evidence replays byte-for-byte. Resolve every reference from the release inventory, including embedded fragments. Test broader report and startup-scope wire grammars separately from the stricter Rust allowlist.

Link a fifth test driver that fits an existing CLI authority shape through ALL_PROVIDERS. Give it a distinct safe marker basename, catalog source, display command and docs URL. With isolated profiles exercise four found CLI binaries, then four absent CLI install suggestions. Assert exact kind/command/docs tuples, name-only marker discovery and catalog source through the public JSON outputs. Refuse traversal, symlinks, undeclared marker names, crossed descriptor metadata, controls and oversized values. Exercise the existing Claude default sibling positive and its unsafe-file negatives. Cover read-only detect, unreadable registry, stale rows, conflicting IDs and detect/add parity. Confirm terminal-only and unsupported handoff cases keep their current authority.

Exercise --kind parsing, help and unknown-kind refusal, valid strict-output preflight, malformed projection refusal before charge, and explicit kernel-only operation for an unsupported transport. Plan, confirm, run and read output through normal Task commands. Compare the fifth-driver addition against the post-cutover baseline. It may add the adapter, explicit Cargo and lockfile linkage, reviewed test-class ownership, a guarded harness digest when applicable, one registration entry and ADR/docs/changelog. Require zero edits to unrelated Task schemas, existing non-Provider tests or fixtures, shared discovery/compatibility/models/Task dispatch, telemetry stream parsing or pipeline configuration. A new proof or private handoff flow is a separately versioned contract change.

## Recommendation

Land the decision as docs/adr/2026-11-28-isolate-provider-kinds-and-version-task-authority.md under the date-based ADR guide. Scope the ADR Task to that decision file. Implement the version map in one coordinated release after the descriptor/catalog interface is available. Use one reviewed machine-readable version inventory to supply Rust constants and Python helpers for scripts and fixtures. Keep explicit retired literals in refusal tests so a current-version helper cannot accidentally turn a negative fixture into a positive one.

Keep the other issue phases separately reviewable. The binary owns registry locking, publication, probe scheduling and private handoff. The shared runner owns CLI supervision on af-process, refusal precedence, accounting and cleanup decisions. Each adapter owns exact argv, staging, environment, confinement, native diagnostics and its lossless field decoder. Telemetry consumes that decoder only for its lossy projection. Keep reviewed test-class ownership explicit. The ignored live harness first performs token-free detect, status and models on a dedicated preauthenticated profile. A separate explicit paid opt-in may plan and confirm a bounded trusted fixture in an isolated Store and verify output, usage and cleanup. This read-only design report establishes the decision and the tests required for acceptance. Implementation, replay, fifth-driver isolation and live smoke results remain unverified.

## Repository citations

- `crates/af-contracts/src/task/plan.rs:115`

- `crates/af-contracts/src/task/plan.rs:212`

- `crates/af-graph/src/task.rs:642`

- `crates/af-pipeline-config/src/task/catalog.rs:1457`

- `crates/af-runtime/src/task/provider.rs:475`

- `crates/af/src/providers/detect.rs:635`

- `crates/af/src/providers/detect.rs:734`

- `crates/af/src/providers/detect.rs:2224`

- `crates/af/src/task_commands.rs:558`

- `crates/af/src/task_commands.rs:6253`

- `docs/adr/0113-ga-reads-only-what-ga-writes.md:1`

- `docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md:51`

- `docs/adr/README.md:31`

- `docs/design/provider-isolation.md:1`

- `schemas/compiled-task-v6.json:180`

- `schemas/compiled-task-v6.json:222`

- `schemas/execution-plan-v5.json:5`

- `schemas/experiment-execution-plan-v3.json:37`

- `schemas/implementation-startup-scope-v2.json:135`

- `schemas/pi-provider-setup-v4.json:1`

- `schemas/preflight-report-v2.json:216`

- `schemas/provider-auth-v1.json:1`

- `schemas/provider-detect-v5.json:38`

- `schemas/provider-detect-v5.json:183`

- `schemas/provider-detect-v5.json:212`

- `schemas/provider-detect-v5.json:223`

- `schemas/provider-detect-v5.json:561`

- `schemas/provider-models-v5.json:89`

- `schemas/provider-registry-v5.json:11`

- `schemas/provider-setup-v3.json:65`

- `schemas/provider-status-v7.json:82`

- `schemas/task-contracts-v5.json:1506`

- `schemas/task-engine-v4.json:14`

- `schemas/task-inspection-v23.json:805`

- `schemas/task-list-entry-v5.json:66`

- `schemas/task-plan-inspection-v7.json:47`

- `schemas/task-provider-admission-v5.json:39`

- `schemas/task-provider-context-v3.json:29`

- `schemas/task-report-v4.json:588`

- `scripts/contract-inventory.json:745`
