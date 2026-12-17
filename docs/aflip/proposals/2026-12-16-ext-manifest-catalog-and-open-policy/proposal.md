# AFLIP-2026-12-16-ext-manifest-catalog-and-open-policy — Manifest-driven @ext/* static catalog and workflow-declared policy allowlists

Kind: package
Requires: none
Supersedes: none

## Problem

On `afactory` `main` (`e15ee7988`, including merged Stages 4A, 4B, 5A, 5B, 5C, 5E, 7B, and 7D; excluding deferred Stage 5D), AFL cannot statically verify, pin, or execute workflows that import a user-authored `@ext/*` package or bind standalone domain policy allowlists without modifying Rust compiler and CLI source:

1. **Closed compiler catalog (`E0102` / `E0201`):** `crates/afl-ir/src/package.rs:462-568` resolves `packages/<name>/<ver>/afl-package.toml` (`afl-package/1`), verifies artifacts, and locks entries into `afl.lock`. At runtime, `crates/af/src/lang/lifecycle/execution.rs:2041-2046` looks up host-registered local connectors, whose registration path accepts only `Pure` and `ReadOnly` effect classes (`execution.rs:379-414`). Static verification, however, resolves executable operations, domain types, `agent.result_schema`, `defaults @pkg@v`, `effect_class`, and monitor watches strictly from hardcoded Rust tables (`crates/afl-ir/src/catalog.rs:26-87`, `compiler.rs:245`, `steps.rs:1563-1570`, `trust.rs:73-103`, `afl-ir/src/lib.rs:275-289`, `afl-engine/src/approval/trust.rs:367-376`, `afl-engine/src/reducer/effects.rs:1081-1092`). Even Stage 5E's `@ext/issue_sync_ref@1` had to be hardcoded in `catalog.rs`; `AFLIP-2026-12-09-research-claim-evidence` (`@ext/research@1`) explicitly records this closed-catalog boundary, and `AFLIP-2026-12-09-experiment-evidence-ledger` (`@ext/experiment-ledger@1`) is a prospective consumer.
2. **Closed standalone policy deserialization, live URI enforcement, and locator discharge:** Explicit workflow `policy { ... }` blocks already compile (`crates/afl-ir/src/compiler.rs:412-536`, with explicit declarations and typed `within` overloads exercised in `crates/afl-ir/tests/compiler.rs:242-276`), and declared policy fields take precedence over fallback policy types (`crates/afl-ir/src/expression.rs:59-76`). Four policy gaps remain outside workflow compilation:
   - `policy_value_type()` (`crates/afl-ir/src/lib.rs:179-188`) hardcodes implicit fallback types for five predefined allowlists (`allowed_repos`, `allowed_metrics`, `etl_sources`, `trusted_issue_authors`, `allowed_recipients`) plus one scalar organization namespace (`org_ns: Text`).
   - Standalone `afl/policy@9` (`crates/af/src/lang/config.rs:6-23`) hardcodes those five lists, optional scalar `org_ns: Option<String>`, and `#[serde(flatten)] integers: BTreeMap<String, i64>`, rejecting any custom allowlist key such as `allowed_telemetry_roots = [...]` during TOML parsing because `#[serde(flatten)]` attempts to parse it as `i64`.
   - URI prefix containment is inconsistent between simulation and live execution: `crates/afl-sim/src/values.rs:210-249` implements `within_uri_prefix` (validating queries and fragments on the prefix only), while `crates/afl-engine/src/reducer/mod.rs:474-479` checks exact list membership for refined inputs and `crates/afl-engine/src/reducer/expression.rs:183-188` lacks `within_uri_prefix`.
   - Observation locator discharge (`crates/afl-ir/src/steps.rs:604-625`) recognizes only hardcoded `policy.allowed_repos` and `policy.allowed_metrics`.

Three independent minimal baseline failures on `e15ee7988` (using the same locked local package descriptor for `@ext/af_anomaly_obs@1`):

```afl
// Fixture 1 — unknown defaults package (fails E0102):
afl 1
import "@ext/af_anomaly_obs@1" as obs
defaults @ext/af_anomaly_obs@1 { timeout: 15s, retries: 1 }

workflow defaults_probe {
  limits { max_active_wall: 1m, max_wall: 1m }
  outputs { ok: true }
}
```

```afl
// Fixture 2 — unknown @ext/* operation (policy declared so compilation reaches call; fails E0201: unknown RC1 operation or version):
afl 1
import "@ext/af_anomaly_obs@1" as obs

workflow op_probe {
  policy { allowed_telemetry_roots: List<Uri> }
  inputs { feed_root: Uri within policy.allowed_telemetry_roots }
  limits { max_active_wall: 5m, max_wall: 5m }
  step d = call obs.poll_digest@1(feed_root: in.feed_root, timeout: 15s)
  outputs { digest: d.state_digest }
}
```

```toml
# Fixture 3 — standalone afl/policy@9 rejects custom allowlist key during TOML deserialization (expected i64);
# omitting `policy { allowed_telemetry_roots: List<Uri> }` in AFL also fails E0201 on the implicit fallback boundary:
schema = "afl/policy@9"
org_ns = "org:afactory"
allowed_telemetry_roots = ["https://telemetry.example.invalid/ro/"]
```

## Proposed behavior

All new schema identifiers, manifest keys, and admission rules below are **proposed**. Persisted-shape changes follow [ADR-0145](https://github.com/PakhomovAlexander/afactory/blob/e15ee7988/docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md) strictly: every changed persisted shape receives a new version, current-release producers, readers, schemas, and fixtures upgrade together, and superseded persisted shapes fail closed.

### 1. Closure-bound `@ext/*` static signature catalog (`afl-package/2` + `afl-ext-sig/1`)

- **Package descriptor (`afl-package/2`):** Version local package descriptors to `schema = "afl-package/2"` (`#[serde(deny_unknown_fields)]`), adding an optional relative path `ext_signatures = "afl-ext-sig.toml"`. Existing runtime connector manifests (`afl-ext/1`, such as `docs/design/afl-v1/scenarios/ext/issue-sync-ref/afl-ext.toml` read by `scripts/issue-sync-ref.py:64-90`) remain separate host-deployment manifests; keeping static signatures in `afl-ext-sig/1` avoids breaking or overloading `afl-ext/1`. `afl-package/1` fails closed in the new release per ADR-0145.
- **Closure identity, collisions, reserved names, and aggregate budgets:**
  - Canonical catalog identity is `(package_selector, op_name, op_version)` where `package_selector` matches `@ext/<name>@<major_int>` (identical in `afl-package.toml` `package` and `afl-ext-sig.toml` `package`), `semver = "X.Y.Z"` has major `X == major_int`, and the versioned operation key `[ops."<op_name>@<op_version>"]` (positive integer `op_version >= 1`) is the sole source of `op_version`.
  - Every `op_name`, type name, schema name, and input/output field name must be a source-addressable ASCII identifier matching `[A-Za-z_][A-Za-z0-9_]*` and not an AFL keyword (`E0201` otherwise). Local `[types.*]` and `[schemas.*]` names must not collide with any built-in AFL core scalar, handle, constructor, or alias spelling (`Bool`, `Int`, `Text`, `Bytes`, `Duration`, `Timestamp`, `Size`, `Uri`, `Identifier`, `Principal`, `Digest`, `ArtifactRef`, `EntryHandle`, `ManifestRef`, `QuarantinedShard`, `Group`, `Provider`, `List`, `Optional`, `Maybe`, `Record`, `Tuple`, `Receipt`, `DecisionReceipt`, `Grant`, `KeyValue`, `EventLog` per `crates/afl-ir/src/compiler.rs:359-398`, `memory.rs:756-787`, and `LANGUAGE-SPEC.md:107,125`; rejected with `E0201`). Operation `inputs` must not use reserved AFL call-control names (`timeout`, `retries`, `retry_backoff`, `cancel_grace`, `reconcile_timeout`, `suspend_timeout`, `execution_mode`, `endorse_with`, `grant` per `crates/afl-ir/src/steps.rs:15-23,380-396` and `monitor.rs:398-410`; rejected with `E0201`).
  - Reject reserved-namespace shadowing (`@std/*`, `@af/*`), shadowing of bundled selectors, mismatched `package` selectors between `afl-package.toml` and `afl-ext-sig.toml`, duplicate `(op_name, op_version)`, duplicate type/schema names, and conflicting definitions across packages (`E0102` / `E0201`). Scope the resolved catalog strictly to the verified package closure.
  - Apply one shared **32 MiB aggregate byte budget** across all package loaders (both portable capture and directory verification in `crates/afl-ir/src/package.rs:230-237,579-644`), hashing `ext_signatures` and every package artifact in `afl.lock`.
  - **Checked type-expansion limits across every resolvable declaration:** Before materializing any expanded type tree, run a checked bottom-up DAG count on every declared type (`[types.*]`), agent schema (`[schemas.*]`), workflow-imported domain type, and operation `inputs`/`outputs`, rejecting cycles (`E0201`) and bounding every independently resolvable declaration to: max nesting depth `8`, max fields per record `64`, max expanded type-tree nodes `256`, max total types + schemas per package `128`, and max ops per package `64` (`E0201` on overflow, preventing exponential DAG blowup through repeated record aliases).
- **Authoritative AFL-native type declarations (`afl-ext-sig/1`):**
  - `afl-ext-sig/1` declares `[types.<TypeName>]`, `[schemas.<SchemaName>]`, and operation `inputs`/`outputs` directly in a closed, non-recursive AFL type grammar covering only bindable engine types (`crates/afl-engine/src/reducer/effects.rs:951-1033`):
    - Scalars: `Bool`, `Int` (signed 64-bit integer), `Text`, `Duration` (`i64` ms), `Timestamp` (`i64` epoch ms), `Uri`, `Identifier`, `Principal`, `Digest`, `ArtifactRef`. (`Bytes` is excluded until `afl-engine` bindable conversion supports it.)
    - Compounds: `List<T>`, `Optional<T>` (where `T` is **not** `Optional<...>` directly or transitively through any alias), and named local `Record` (`TypeName` in the same package, acyclic).
    - Forbidden: directly or transitively nested `Optional<Optional<T>>` (preventing canonical signing collision under `crates/afl-engine/src/approval/encoding.rs:87-88` and `approval/mod.rs:160-175`), authority handles (`Receipt`, `Grant`, `EntryHandle`), unions (`oneOf`/`anyOf`), open maps, and cross-package or remote type references (`E0201`).
  - **Canonical wire encoding & derived JSON Schema:** Wire values match `afl-engine` bindable encoding identically across compiler, `afl-sim` (aligning `crates/afl-sim/src/values.rs:63,160,289-290` with `effects.rs:1015-1033`), and live execution: records are closed JSON objects with **every** declared field present (no omitted fields and no extra keys); non-nested `Optional<T>` encodes strictly as JSON `null` (`None`) or a singleton wrapper `{"some": <T>}` (`Some`, adding a **proposed strengthening** over `effects.rs:1015-1016` that rejects extra sibling keys such as `{"some":"value","extra":true}`), while signed consumer preimages (`afl/signed-decision@3`) retain `approval/encoding.rs:87-88` without ambiguity because nested optionals are forbidden; integers accept signed `i64` JSON integers only. Any JSON Schema needed by a host runtime or `afl-ext/1` connector is deterministically derived from (or validated for exact equivalence against) `afl-ext-sig/1`.
- **Operation declarations (`[ops."<op>@<ver>"]`):**
  - Closed fields (`#[serde(deny_unknown_fields)]`): `inputs` (total field-to-type map), `outputs` (total field-to-type map), `effect_class` (`pure | read_only | sandbox_exec | idempotent_notify | cas_mutation | reconcilable_mutation`), `execution_mode` (`active | suspend_wait`, where manifest `active` maps directly to source-level `sync` at `crates/afl-ir/src/steps.rs:60-72`), `min_pc_trust`, `required_in_trust` (total map covering every input parameter; missing or extra parameter names fail `E0201`), `output_trust` (scalar `Trust` or total per-field map covering every output field; missing or extra field names fail `E0201`), `completion_trust` (explicit scalar `Trust`), `secrets`, `egress`, optional `target_locators` (list of authority-relevant input parameter names), optional `clock_contract`, and optional `monitor_watch = true`.
  - **Normative canonical `signature_digest` serialization and test vectors:** `signature_digest = "sha256:" + lowercase_hex(SHA256(JCS(canonical_op_signature)))` where `canonical_op_signature` is one closed 17-field JSON object with **all keys always materialized** (never omitted), keys sorted by RFC 8785 JCS (binary64 numeric serialization per `crates/afl-ir/src/binding.rs:258-292`), numeric fields restricted to the interoperable safe integer range (`1..=9_007_199_254_740_991` for `op_version` and `0..=9_007_199_254_740_991`, i.e., `< 2^53`, for `clock_contract` fields, matching the safe-integer check in `crates/afl-ir/src/trust.rs:867-869`, plus each clock field's existing non-negativity/positivity bounds; any value `>= 2^53` fails `E0201`), string lists (`target_locators`, `secrets`, `egress`) deduplicated and sorted ascending by UTF-8 bytes, optional fields materialized as defaults (`monitor_watch: false`, `target_locators: []`, `clock_contract: null`), scalar `output_trust` normalized into the complete per-field map `{"<field>":"<Trust>",...}`, and every type transitively expanded to `{"kind":"scalar","value":"<Scalar>"}`, `{"kind":"list","value":<T>}`, `{"kind":"optional","value":<T>}`, or `{"kind":"record","value":{"<field>":<T>,...}}`. When `clock_contract` is present, all five safe-integer fields (`max_clock_rate_error_ppm`, `max_skew_ms`, `min_retention_ms`, `timestamp_granularity_ms`, `worst_accept_delay_ms`) are materialized as JSON numbers.
    - Normative test vector 1 (`@ext/text_norm@1.normalize@1`, pure, optional fields omitted):
      - Canonical JCS preimage:
        `{"clock_contract":null,"completion_trust":"VerifiedOp","effect_class":"pure","egress":[],"execution_mode":"active","inputs":{"raw":{"kind":"scalar","value":"Text"}},"min_pc_trust":"Untrusted","monitor_watch":false,"op_name":"normalize","op_version":1,"output_trust":{"normalized":"VerifiedOp"},"outputs":{"normalized":{"kind":"scalar","value":"Text"}},"package_selector":"@ext/text_norm@1","required_in_trust":{"raw":"Untrusted"},"schema":"afl-ext-sig/1","secrets":[],"target_locators":[]}`
      - Expected `signature_digest`:
        `sha256:75b57bceff9303d26824245fe8c59f43391a12c4b66d0357145ac7148819024a`
    - Normative safe-integer boundary vector 2 (`@ext/boundary_ref@1.fetch@1`, `read_only`, `min_retention_ms = 9007199254740991`, i.e., `2^53 - 1`; `9007199254740992` fails `E0201`):
      - Canonical JCS preimage:
        `{"clock_contract":{"max_clock_rate_error_ppm":100,"max_skew_ms":5000,"min_retention_ms":9007199254740991,"timestamp_granularity_ms":1000,"worst_accept_delay_ms":10000},"completion_trust":"VerifiedOp","effect_class":"read_only","egress":[],"execution_mode":"active","inputs":{"id":{"kind":"scalar","value":"Identifier"}},"min_pc_trust":"Untrusted","monitor_watch":false,"op_name":"fetch","op_version":1,"output_trust":{"status":"VerifiedOp"},"outputs":{"status":{"kind":"scalar","value":"Text"}},"package_selector":"@ext/boundary_ref@1","required_in_trust":{"id":"Untrusted"},"schema":"afl-ext-sig/1","secrets":[],"target_locators":[]}`
      - Expected `signature_digest`:
        `sha256:8fbddb976a1f9d917b86559dee192f6a2da867e60826cbe013deb0b121332b1d`
  - **Execution mode, watch, recovery, and retention invariants (Gate 6 & §7.2–§7.3):**
    - `monitor_watch = true` requires `effect_class == "read_only"` **and** `execution_mode == "active"` (`E0401` otherwise; `suspend_wait` watches are statically forbidden).
    - `execution_mode` is an immutable invariant of the resolved operation: any workflow step annotation overriding or conflicting with the resolved op's `execution_mode` fails statically (`E0401`, closing `crates/afl-ir/src/steps.rs:125-145`).
    - Every `@ext/*` call and watch inherits both `LANGUAGE-SPEC.md` §7.2 recovery/retention rules (including watch-attempt unresolved recovery at `afl-engine/src/reducer/effects.rs:1155-1259`, the same proposed unresolved-attempt guarantee enforced on ordinary active `read_only` calls through their reservation/launch/reconciliation dispatch path at `effects.rs:446-489,540-623`, monitor retention checks at `afl-engine/src/reducer/monitor.rs:164-189`, and host clock-contract validation at `crates/af/src/lang/lifecycle/execution.rs:81-104,2292-2308`, extended by a proposed manifest-to-host `clock_contract` equality check before live dispatch) and §7.3 timeout, retry/backoff, reconciliation, suspension, cancellation-grace, and checked-arithmetic Gate 6 rules.
  - **Proposed extension effect floors and per-argument admission:**
    - While baseline `LANGUAGE-SPEC.md:167` permits credential-free no-net `sandbox_exec` and `@std/notify@1.send` at `Untrusted` PC, this proposal enforces stricter **proposed extension admission floors** in `afl-ext-sig/1` (`E0401` if a manifest declares a weaker floor):
      - `pure`: must declare `secrets = []` **and** `egress = []` (`E0401` otherwise); floor `min_pc_trust >= Untrusted`.
      - Non-credentialed `read_only` (`secrets = []`): floor `min_pc_trust >= Untrusted`.
      - Credentialed `read_only` (`secrets != []`): floor `min_pc_trust >= VerifiedOp` **and** must declare a non-empty `target_locators` list covering every authority-relevant resource selector parameter (`E0401` if empty or missing a selector).
      - **Signed observation locator completeness (including credential-free `secrets = []` observations, per `LANGUAGE-SPEC.md:176`):** Every operation granted a signed `[packages.<pkg>.ops.<op@v>.observation]` contract (whether `secrets = []` or `secrets != []`) must likewise declare a non-empty `target_locators` list covering every authority-relevant resource selector input (including every `Uri`-typed resource selector) bound to a signed `[workflows.<id>.policy_scopes.<policy_field>]` scope (`E0401` and **0 dispatches** if `target_locators` is empty or omits a resource selector, even when manifest and signed `target_locators` both agree on empty `{}`).
      - `sandbox_exec`, `idempotent_notify`, `cas_mutation`, `reconcilable_mutation` (statically checkable, refused at live dispatch in §4): floor `min_pc_trust >= VerifiedOp` and business arguments `>= VerifiedOp` unless satisfied by exact `endorse_with` receipt or scoped `grant` semantics.
    - **Three mandatory per-argument admission conjuncts and lattice-checked authority substitution (reconciling `crates/afl-ir/src/steps.rs:420-430,545-573`, `grant.rs:67-71`, and `model.rs:20-34`):** Let `pre_dispatch_containment_trust` be the meet of original `Trust(a)` for every `target_locator` argument `a` whose signed workflow scope containment relies on a fallible pre-dispatch runtime containment check (rather than static proof; `Top` if none), and let `dispatch_pc = pc_entry ⊓ pre_dispatch_containment_trust` (matching `control.rs:116-126` and `LANGUAGE-SPEC.md:171` so a fallible runtime containment check lowers control before evaluating the op's own floor, applied identically to calls and watches). Every extension `grant` scope binding must satisfy `Trust(scope_value) ⊓ pc_issue >= VerifiedOp` at grant issuance without a refinement-only exemption (`LANGUAGE-SPEC.md:284-286`, closing `grant.rs:67-71`). Define effective control authority `effective_pc` as `HumanSigned` under an exact `endorse_with` receipt, `VerifiedOp` under a valid scoped `grant`, or `dispatch_pc` otherwise; and define effective argument trust `effective_arg(a)` as `HumanSigned` for an endorsed argument, `VerifiedOp` for a grant-scoped argument (`a ∈ grant.scope_keys`), or `Trust(a) ⊓ dispatch_pc` otherwise. `effective_pc.satisfies(effective_min_pc)` is **always** enforced (`VerifiedOp` from a `grant` never satisfies `HumanSigned` or `PolicyLiteral`, and `HumanSigned` from `endorse_with` never satisfies incomparable `PolicyLiteral`!). In addition, **all three** conjuncts must hold (`E0401` otherwise):
      1. **Conjunct A (Declared argument floor):** For every argument `a`: if `a` is an authenticated `target_locator` **and** `required_in_trust[a]` is `<= VerifiedOp` (`Untrusted`, `TaskOutput`, or `VerifiedOp`), exact typed refinement `within policy.<signed_policy_field>` satisfies `required_in_trust[a]`; otherwise `effective_arg(a).satisfies(required_in_trust[a])` is strictly required (so neither locator refinement nor a `VerifiedOp` grant can bypass a stronger declared floor such as `HumanSigned`, and neither `grant` nor `endorse_with` can bypass `PolicyLiteral`).
      2. **Conjunct B (Proposed mutation/notify/exec business-argument floor):** For `effect_class` in `{sandbox_exec, idempotent_notify, cas_mutation, reconcilable_mutation}`, every business argument `a` must satisfy `effective_arg(a).satisfies(VerifiedOp)` (which is satisfied by `VerifiedOp` grant-scoped args and `HumanSigned` endorsed args as well as verified unendorsed args).
      3. **Conjunct C (Mandatory credentialed-locator & observation-locator eligibility):** Independently of Conjuncts A, B, and signed workflow containment, **every** `target_locator` argument of a credentialed operation (`secrets != []`) **or** of an operation with an active signed `observation` contract must satisfy `effective_arg(a).satisfies(VerifiedOp)` **OR** exact typed refinement `within policy.<signed_policy_field>` (matching `LANGUAGE-SPEC.md:167` and `steps.rs:420-430`). Missing this condition fails statically with `E0401` — never falling back to ordinary-operation trust equations. (In the positive fixture below, `feed_root: Uri within policy.allowed_telemetry_roots` satisfies Conjuncts A and C while `effect_class = "read_only"` avoids Conjunct B.)
- **Compiler resolution & `agent.result_schema` execution boundary:**
  - Imported `<alias>.<TypeName>` resolves to `types.<TypeName>`; `defaults @ext/<name>@<ver>` is admitted when `@ext/<name>@<ver>` is in the verified closure; `call <alias>.<op>@<v>(...)` and `monitor { watch: <alias>.<op>@<v>(...) }` resolve against the closure catalog.
  - `agent.result_schema: "@ext/<name>@<ver>/<SchemaName>"` separates three surfaces: (1) static compilation resolves `schemas.<SchemaName>` from locked `afl-ext-sig/1`; (2) strict simulation validates mocked agent outputs against the canonical AFL type; (3) live `start` verifies the pinned provider/harness supports structured-output validation for the resolved schema shape **before** dispatching any paid model work, failing closed with zero paid attempts if unsupported.

### 2. Signed authority, exact operation bindings, and lattice-meet trust equations (`afl-trust/2`)

A package signature file can never elevate its own trust, effect authority, or observation claims. Version signed trust to `schema = "afl-trust/2"` (`#[serde(deny_unknown_fields)]`, failing closed on `afl-trust/1` per ADR-0145):

- **Single authenticated admission path:** One shared closure-catalog and signed-trust admission pipeline runs across `check --trust`, `compile --trust` (`crates/af/src/lang.rs:33-40,432-470`), `validate`, `test` (strict sim), `pin` (replacing owner-only compilation in `crates/af/src/lang/lifecycle.rs:403-439`), `start`, `resume`, and detached identity-IR verification. Unsigned `check` and `compile` (without `--trust`) are strictly **non-authoritative diagnostics** running under the conservative default `TaskOutput` ceiling with zero observation privileges; detached-IR verification (`crates/af/src/lang.rs:446-470`) refuses whenever authenticated recompilation fails, produces different identity IR, or lacks required signed authority. Extend `check_program` (`crates/afl-ir/src/trust.rs:445-458`) so **every `monitor` watch operation** (including nested monitors) undergoes the exact same signed checks as `call`, and remove independent trust promotion in `crates/afl-ir/src/monitor.rs:449-468`.
- **Exact signed operation bindings (required for every authenticated `@ext/*` admission):**
  - Every authenticated admission (`check --trust`, `compile --trust`, `validate`, `test --trust`, `pin`, `start`, `resume`) of any `@ext/*` op requires signed package admission (`allowed_ops`, `allowed_effect_classes`), `[workflows.<id>].allowed_ops`, **and** an **exact** signed operation binding `[packages."@ext/<name>@<ver>".ops."<op>@<v>"]` (no wildcard fallback; missing exact binding fails authenticated admission `E0401`, leaving conservative default fallback exclusively for unsigned diagnostics) specifying:
    - `signature_digest`: exact SHA-256 of the canonicalized op signature in `afl-ext-sig/1`,
    - `impl_digest`: exact SHA-256 of the approved host connector / package artifact binding,
    - `max_output_trust` (scalar or total per-field cap, bounded above by package `max_output_trust`),
    - `max_completion_trust` (scalar cap, bounded above by package `max_output_trust`),
    - `target_locators`: map `{ <arg_name> = { scope = "<scope_class>", policy_field = "<policy_field>" } }` covering **every** parameter listed in the manifest's `target_locators` (missing or mismatched entries fail admission `E0401`),
    - optional `[...observation]` sub-table (admissible **only** when `"observation"` is present in `[packages."@ext/<name>@<ver>"].allowed_attestations` per `trust.rs:313-319`, `effect_class == "read_only"`, and `execution_mode == "active"`) specifying:
      - `verified_fields`: exact subset of output field names independently attested as authenticated observations,
      - `discharge_completion`: explicit boolean (`true | false`) authorizing whether discharged scope locators are excluded from the completion-trust argument meet.
- **Mandatory signed workflow resource containment & compatible scope operators (for ALL target locators, regardless of trust):**
  - Every `target_locator` bound to `{ scope, policy_field }` requires a matching signed workflow scope entry `[workflows.<id>.policy_scopes.<policy_field>]` (`scope = "<scope_class>"`, with either `allowed_prefixes` for URI-prefix containment or `allowed_values` for exact membership).
  - **Operator compatibility (`afl-sim/src/values.rs:229-247`):** Static URI-prefix discharge (`Uri within policy.<policy_field>`) is permitted **only** when the signed scope declares `allowed_prefixes` and every prefix in `policy.<policy_field>` is statically proven to be a path-segment subset of at least one prefix in signed `allowed_prefixes`. When a signed scope declares exact `allowed_values` instead of `allowed_prefixes`, static URI-prefix discharge is refused (`E0401`) — exact membership refinement or a pinned pre-dispatch runtime exact-membership check against `allowed_values` is required.
  - Signed workflow scope containment is enforced for **every** argument passed to a `target_locator` **regardless of value trust** (closing bypass via an upstream `VerifiedOp` URI pointing outside the workflow's signed scope, analogous to `crates/afl-ir/src/trust.rs:485-504`): verified statically when the argument is a literal or carries a compatible refinement above, OR enforced by a pinned pre-dispatch runtime containment check against the exact signed workflow scope (**0 dispatches** on violation). `within` itself never elevates value trust; child selectors not in `target_locators` remain ordinary non-discharged arguments.
- **Exact lattice-meet trust equations (`Trust::meet` / `⊓` per `crates/afl-ir/src/model.rs:9-35`, where `PolicyLiteral` and `HumanSigned` are incomparable and meet at `VerifiedOp`):**
  Let `pkg_ceiling = signed_pkg.max_output_trust.unwrap_or(Trust::TaskOutput)`, `op_field_cap[f] = signed_op.max_output_trust[f] ⊓ pkg_ceiling`, and `op_comp_cap = signed_op.max_completion_trust ⊓ pkg_ceiling` (for non-authoritative unsigned diagnostics, `op_field_cap[f] = op_comp_cap = TaskOutput` with no active observation). Use the **sole normative definitions** of `dispatch_pc`, `effective_pc` (`eff_pc`), and `effective_arg(a)` (`eff_arg(a)`) from §1 above (in particular, every unendorsed, unscoped argument `a` retains `eff_arg(a) = Trust(a) ⊓ dispatch_pc` even under a `grant`).
  - **All non-observation operations (covering every effect class — `pure`, ordinary `read_only`, `sandbox_exec`, `idempotent_notify`, `cas_mutation`, and `reconcilable_mutation` — without an active signed `observation` sub-table):**
    - `field[f] = output_trust[f] ⊓ op_field_cap[f] ⊓ eff_pc ⊓ ⊓_{a ∈ all_args} eff_arg(a)`
    - `completion = completion_trust ⊓ op_comp_cap ⊓ eff_pc ⊓ ⊓_{a ∈ all_args} eff_arg(a)`
  - **Signed observation operations (`"observation" ∈ allowed_attestations`, exact signed `observation` sub-table, `read_only` + `active`; Conjunct C guarantees every declared `target_locator` is discharged, else static `E0401` with no fallback to ordinary equations):**
    - For `f ∈ signed_obs.verified_fields`:
      `field[f] = output_trust[f] ⊓ op_field_cap[f] ⊓ eff_pc ⊓ ⊓_{a ∈ all_args \ discharged_locators} eff_arg(a)`
    - For unauthenticated observational payload fields `f ∉ signed_obs.verified_fields`:
      **strictly capped at `Untrusted`** (`field[f] = Untrusted`, per `LANGUAGE-SPEC.md:173-176`; unauthenticated upstream prose never elevates even if both manifest `output_trust[f]` and signed `max_output_trust[f]` specify `VerifiedOp`!).
    - `completion_args = (all_args \ discharged_locators)` if `signed_obs.discharge_completion == true`, else `all_args`.
    - `completion = completion_trust ⊓ op_comp_cap ⊓ eff_pc ⊓ ⊓_{a ∈ completion_args} eff_arg(a)`
  - **Sequential call continuation (preserving runtime-check control dependence per `LANGUAGE-SPEC.md:171-173`):**
    `pc_next = dispatch_pc ⊓ completion ⊓ runtime_check_trust`
    where `runtime_check_trust` is the lattice meet of:
    1. **both** equality operands' original trust (`Trust(scope_value) ⊓ Trust(call_arg)`) for every grant-scoped argument `a ∈ grant.scope_keys` whose equality against the bound grant scope value is checked dynamically at runtime (`crates/afl-engine/src/reducer/grant.rs:423-431`, `afl-ir/src/steps.rs:517-532`) rather than statically proven equal, **and**
    2. original `Trust(a)` for every `target_locator` argument `a` whose signed workflow scope containment relies on a fallible pre-dispatch runtime containment check rather than static proof (even when excluded from `completion_args` above).
    (Thus an `Untrusted` `in.resource` compared dynamically against an admissible grant bound `"A"` lowers `pc_next` to `Untrusted`, while the reversed case of binding a grant scope to an unverified `in.resource: Text within policy.resources` is already rejected at grant issuance under §1; preserving both operands' trust in `runtime_check_trust` remains sound for any admissible dynamically compared binding.)
  - **Monitor watch `poll_entry_pc` greatest fixed point and separate `monitor_exit_pc` (`afl-ir/src/monitor.rs:75-83,111-132,307-336,492-495`, `afl-engine/src/reducer/monitor.rs:73-109,192-263,345-383`):**
    - **Positive counter lower bound (`E0701`):** Statically require a proven lower bound `>= 1` for **every** supplied monitor counter (`max_events` and `max_polls` in both `on_diff` and `on_tick`, failing `E0701` on zero-inclusive ranges such as `Int<0..1>`, closing `monitor.rs:75-83,111-120` and `control.rs:866-887` so a zero-inclusive policy counter can never control whether the first watch executes).
    - Let `counter_trust = Trust(max_polls) ⊓ Trust(max_events)` where omitted counters and literal constants carry `Top` and bounded policy fields (e.g., `policy.n: Int<1..2>`) carry `PolicyLiteral` (`crates/afl-ir/src/control.rs:866-887`, `compiler.rs:435-441`).
    - Initialize `poll_entry_pc = monitor_entry_pc` and iterate descending meets to compute the **greatest fixed point below `monitor_entry_pc`** over the finite 6-element `Trust` lattice:
      1. Compute watch `dispatch_pc = poll_entry_pc ⊓ pre_dispatch_containment_trust`, `field[f]`, `completion`, and `watch_cont = completion ⊓ pre_dispatch_containment_trust ⊓ runtime_check_trust` under `pc_entry = poll_entry_pc`.
      2. Compute `watch_result_trust = ⊓_{f ∈ output_fields} field[f]` (covering full-record hashing in `on_diff`) and `until_trust = Trust(until_expr)` (or `Top` if omitted).
      3. `event_selection_trust = watch_cont ⊓ watch_result_trust` (for `on_diff`, and conservatively preserved on `on_tick` handler entry).
      4. Lower `on_event` handler under `handler_entry_pc = poll_entry_pc ⊓ event_selection_trust ⊓ until_trust`, yielding `handler_exit_pc`.
      5. **Mode-specific reachable back edges (incorporating dynamic counter trust):**
         - For `mode: on_diff` (`max_polls + 1` total watch invocations per `monitor.rs:492-495`, including baseline poll `0` → poll `1`): whenever **`max_polls >= 1`** (including `max_polls == 1, max_events == 1`), baseline poll `0` and quiet polls feed back `watch_cont ⊓ until_trust ⊓ watch_result_trust ⊓ counter_trust`; whenever **`max_polls >= 2 && max_events >= 2`** (since `max_events == 1` exhausts after the first completed event per `reducer/monitor.rs:347-383`), post-handler continuations additionally feed back `handler_exit_pc`. Update `poll_entry_pc` by meeting `monitor_entry_pc` with every reachable back-edge trust.
         - For `mode: on_tick` (`min(max_events, max_polls.unwrap_or(max_events))` watch invocations): whenever `min(max_events, max_polls.unwrap_or(max_events)) >= 2`, update `poll_entry_pc = monitor_entry_pc ⊓ watch_cont ⊓ until_trust ⊓ counter_trust ⊓ handler_exit_pc`.
    - After fixed-point convergence, **re-verify** watch `effective_pc.satisfies(effective_min_pc)` (using converged `dispatch_pc`), all three per-argument admission conjuncts (A, B, C), `field[f]`, and `completion` under the converged `poll_entry_pc` (`E0401` if any reachable poll violates its floor — e.g., a `HumanSigned` watch floor with `max_events: policy.n`, where `HumanSigned ⊓ PolicyLiteral = VerifiedOp` fails `HumanSigned`).
    - **Separate `monitor_exit_pc` (always computed even when zero back edges exist):** On this baseline, monitor exhaustion is terminal (`cancel`/`escalate` per `afl-ir/src/monitor.rs:134-158` and `reducer/monitor.rs:443-469`; clean exhaustion applies only if introduced by a separate language proposal). Compute `monitor_exit_pc` independently of back-edge reachability as the meet of every reachable `Control::Next` exit via `until:`:
      `monitor_exit_pc = poll_entry_pc ⊓ watch_cont ⊓ until_trust ⊓ counter_trust ⊓ (if mode == on_diff then watch_result_trust else Top) ⊓ handler_exit_pc_if_reachable`
      (so a single-event `on_tick` monitor with `max_events: 1` and `until: in.stop` (`Untrusted`) exits at `Untrusted`, rejecting a subsequent verified-only operation with `E0401` per `LANGUAGE-SPEC.md:171`).

### 3. Standalone typed policy admission (`afl/policy@10`) and shared URI containment

- **Explicit `[allowlists]` and `[bounds]` tables (`afl/policy@10`):** Version standalone policy files to `schema = "afl/policy@10"` (`#[serde(deny_unknown_fields)]`, failing closed on `afl/policy@9` per ADR-0145) with closed top-level fields:
  - `schema = "afl/policy@10"`
  - optional scalar `org_ns = "..."`
  - optional `[allowlists]` table (`<name> = [ ... ]`, typed elements matching workflow-declared `policy { <name>: List<T> }` where `T` is a bindable scalar or domain type: `Text`, `Identifier`, `Uri`, `Principal`, `@af/git@1.RepoSlug`, `@std/types@1.Slug`, `@std/types@1.Email`)
  - optional `[bounds]` table (`<name> = <i64>`, validated against workflow-declared `policy { <name>: Int<lo..hi> }`)
  - Cryptographic identities, principal public keys, `[owners.*]`, `[identity_directory]`, `[payee_directory]`, and `[packages.*]` remain strictly forbidden in `afl/policy@10` and live exclusively in signed `afl-trust/2`.
- **Canonical flat projection and source-compatibility rule:** Project `org_ns`, `[allowlists].<name>`, and `[bounds].<name>` into the flat runtime `policy.<name>` namespace (`crates/af/src/lang/config.rs:233-237`). To preserve unchanged AFL syntax and implicit-field usage for existing workflows (`docs/design/afl-v1/scenarios/af-dev-issue.afl:37-45`, `autoresearch.afl:13-22`), admission recognizes both explicit workflow `policy { ... }` declarations **and** the six compiler-defined implicit fallback fields (`allowed_repos`, `allowed_metrics`, `etl_sources`, `trusted_issue_authors`, `allowed_recipients` under `[allowlists]`, plus `org_ns` at top level) with their canonical types when referenced by the workflow. Admission fails closed (exit `3`) on: duplicate names across `org_ns`, `[allowlists]`, and `[bounds]`; reserved names (`schema`, `allowlists`, `bounds`, `owners`, `packages`, `identity_directory`, `payee_directory`); any other undeclared key not in `policy { ... }`; missing required policy fields without a declared default; domain validation or integer range violations; allowlist entries outside signed `[workflows.<id>.policy_scopes]` or `WorkflowPolicy.repositories`; and simulation policy overrides that conflict with signed workflow scopes or omit required fields.
- **Shared URI containment and deferral of `file:///` filesystem authority:**
  - Replace divergent containment logic (`afl-sim/src/values.rs:210-249`, `afl-engine/src/reducer/mod.rs:474-479`, `afl-engine/src/reducer/expression.rs:183-188`) with **one shared typed containment module** invoked identically by compiled input refinements, `within` / `within_uri_prefix` expressions, strict simulation, and live execution.
  - Accept RFC 3986 hierarchical schemes with non-empty authority (such as `https://`, `http://`, and `s3://`, preserving existing starter fixtures in `crates/af/src/lang/quickstart/afl-policy.example.toml:5` and `crates/af/tests/it/lang_cli.rs:1023-1036`). Intentionally tighten candidate URI validation relative to `afl-sim/src/values.rs:210-249` by validating **both** the allowlist prefix and the candidate URI operand before normalization: reject the `file` URI scheme **case-insensitively regardless of authority** (including `file:///...`, `file://localhost/...`, and `FILE://...`), reject empty-authority/non-hierarchical schemes, userinfo, queries (`?`), fragments (`#`), `.`, `..`, backslashes, and case-insensitive percent-encoded dots/separators (`%2e`, `%2f`, `%5c`) on **both** operands, and enforce exact scheme + host + port + path-segment boundary matching (`prefix` ending in `/` matches exact prefix or descendant segments).
  - **Defer `file` filesystem authority:** Lexical `file` URI containment cannot prevent symlink traversal on a host filesystem. This revision rejects the `file` scheme case-insensitively in `within_uri_prefix` and defers live local-filesystem observations to a separate host-confined root-handle capability (anchored host roots, symlink-safe confined resolution, explicit platform semantics, and pre-dispatch refusal on unsupported platforms) outside Layer 0.

### 4. Executable live scope, confinement, and explicit refusal boundary

- **Initial live availability:** Strictly **active `pure`** (with `secrets = []`, `egress = []`) and **active `read_only`** `@ext/*` operations (including admitted `read_only` + `active` + `monitor_watch = true` watches) whose host connector registration verifies exact `signature_digest`, `impl_digest`, and `clock_contract` against the locked `afl-ext-sig/1` and signed `afl-trust/2` closure. Retain mandatory host worker confinement and scoped broker authorization for networked/credentialed reads (`LANGUAGE-SPEC.md:311`). Replace bundled-only classification predicates (`afl-ir/src/lib.rs:275-289`, `afl-engine/src/approval/trust.rs:367-376`, `afl-engine/src/reducer/effects.rs:1081-1092`) with closure-catalog lookup for admitted operations.
- **Explicit refusal for unsupported live classes/modes:** Live execution (`start` / `resume`) of any `@ext/*` op with `effect_class` in `{sandbox_exec, idempotent_notify, cas_mutation, reconcilable_mutation}` or `execution_mode = "suspend_wait"` refuses before dispatch (**0 dispatches**) until separate runtime qualification specifies its reconciliation adapter, durable idempotency contract, clock/retention proofs, and crash recovery.

### Complete positive fixture (`afl-package/2` + `afl-ext-sig/1` + `afl/policy@10` + `afl-trust/2`)

```toml
# packages/af_anomaly_obs/1/afl-package.toml
schema = "afl-package/2"
package = "@ext/af_anomaly_obs@1"
ext_signatures = "afl-ext-sig.toml"
```

```toml
# packages/af_anomaly_obs/1/afl-ext-sig.toml
schema = "afl-ext-sig/1"
package = "@ext/af_anomaly_obs@1"
semver = "1.0.0"

[schemas.DiagnosisReport]
summary = "Text"
root_cause_id = "Identifier"
confidence_bps = "Int"

[ops."poll_digest@1"]
effect_class = "read_only"
execution_mode = "active"
monitor_watch = true
min_pc_trust = "VerifiedOp"
required_in_trust = { feed_root = "Untrusted" }
target_locators = ["feed_root"]
inputs = { feed_root = "Uri" }
outputs = { state_digest = "Digest", feed_note = "Text" }
output_trust = { state_digest = "VerifiedOp", feed_note = "Untrusted" }
completion_trust = "VerifiedOp"
secrets = []
egress = ["telemetry.example.invalid:443"]
clock_contract = { max_skew_ms = 5000, worst_accept_delay_ms = 10000, timestamp_granularity_ms = 1000, min_retention_ms = 86400000, max_clock_rate_error_ppm = 100 }
```

```toml
# afl-policy.toml
schema = "afl/policy@10"
org_ns = "org:afactory"

[allowlists]
allowed_telemetry_roots = ["https://telemetry.example.invalid/ro/"]

[bounds]
max_polls_per_epoch = 144
```

```toml
# Relevant signed sections of afl-trust.toml (schema = "afl-trust/2");
# live execution pairs this with a matching host connector registration for @ext/af_anomaly_obs@1.poll_digest@1.
[packages."@ext/af_anomaly_obs@1"]
allowed_ops = ["poll_digest"]
allowed_effect_classes = ["read_only"]
max_output_trust = "VerifiedOp"
allowed_attestations = ["observation"]

[packages."@ext/af_anomaly_obs@1".ops."poll_digest@1"]
signature_digest = "sha256:<canonical-op-signature-digest>"
impl_digest = "sha256:<verified-connector-artifact-digest>"
max_output_trust = { state_digest = "VerifiedOp", feed_note = "Untrusted" }
max_completion_trust = "VerifiedOp"
target_locators = { feed_root = { scope = "telemetry_feed", policy_field = "allowed_telemetry_roots" } }

[packages."@ext/af_anomaly_obs@1".ops."poll_digest@1".observation]
verified_fields = ["state_digest"]
discharge_completion = true

[workflows.observe_fleet]
repositories = ["PakhomovAlexander/afactory"]
allowed_ops = ["@ext/af_anomaly_obs@1.poll_digest@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.observe_fleet.policy_scopes.allowed_telemetry_roots]
scope = "telemetry_feed"
allowed_prefixes = ["https://telemetry.example.invalid/ro/"]
```

```afl
afl 1
import "@ext/af_anomaly_obs@1" as obs
defaults @ext/af_anomaly_obs@1 { timeout: 15s, retries: 1 }

workflow observe_fleet {
  policy {
    org_ns: Text
    allowed_telemetry_roots: List<Uri>
    max_polls_per_epoch: Int<1..144>
  }
  inputs {
    feed_root: Uri within policy.allowed_telemetry_roots
  }
  limits { max_active_wall: 5m, max_wall: 5m }
  step d = call obs.poll_digest@1(feed_root: in.feed_root)
  outputs { digest: d.state_digest }
}
```

## Examples and conformance

Run offline verification with `af lang pkg lock`, `af lang check|compile|validate|pin --policy ... --trust ... --env ... --json`, and `af lang test <suite.afl.sim.json> --trust ... --json`, plus live active `pure`/`read_only` host execution tests:

| Fixture | Required observation & first agent repair |
| --- | --- |
| Complete positive fixture above (`afl-package/2`, `afl-ext-sig/1`, `afl/policy@10`, `afl-trust/2`, matching host connector registration) | `pkg lock`, `check`, `compile --trust`, `validate`, `pin`, strict sim, and live active `read_only` execution succeed; `d.state_digest` carries `VerifiedOp`, `d.feed_note` stays `Untrusted`. |
| Separate minimal agent-schema fixture invoking an agent with `result_schema: "@ext/af_anomaly_obs@1/DiagnosisReport"` | Valid mocked `DiagnosisReport` passes sim; malformed output fails validation; live `start` against an unsupported provider refuses before paid work (**0 paid attempts**). |
| Ordinary `pure` op (`secrets = []`, `egress = []`) with exact signed `[packages.*.ops.*]` binding (matching test vector 1 `sha256:75b57bce...819024a`), safe-int boundary vector 2 (`min_retention_ms = 2^53 - 1`, `sha256:8fbddb97...1332b1d`) vs `min_retention_ms = 2^53`, and missing exact op binding under `--trust` | Test vectors 1 & 2 match exact digests; `2^53` fails `E0201`; missing binding fails authenticated admission (`E0401`, **0 dispatches**) while unsigned diagnostic `check` caps at `TaskOutput`. |
| `pure` op declaring non-empty `secrets`/`egress`; credentialed `read_only` (`secrets != []`) with unrefined untrusted locator; locator with explicit `required_in_trust = "HumanSigned"` passed a refined `Untrusted` URI or a `VerifiedOp` `grant` (`min_pc_trust = "HumanSigned"`); `endorse_with` attempting to satisfy `PolicyLiteral`; `idempotent_notify` with untrusted non-locator message; ordinary `read_only` (`secrets = []`, `min_pc_trust = "VerifiedOp"`, `required_in_trust.resource = "Untrusted"`) with runtime exact-membership `target_locator` passed untrusted `in.resource` under `Top`; runtime-compared untrusted grant-scoped arg (`in.resource` against grant `"A"`) AND reversed-operand grant bound to `in.resource: Text within policy.resources` invoked with literal `"A"`, each followed by verified-only op; mixed scoped/unscoped grant call under `Untrusted` control | Admission and pre-dispatch containment violations fail `E0401` (**0 dispatches**); both grant-equality directions fail `E0401` (unverified grant binding refused at issuance and both operands preserved in `runtime_check_trust`); mixed grant under `Untrusted` control keeps unscoped arg at `Untrusted`. |
| Active signed observation contract passed a `TaskOutput` URI lacking exact refinement (or cross-scope `within policy.public_docs`), credential-free signed observation (`poll_digest@1`, `secrets = []`) omitting `feed_root` from `target_locators` (with empty signed `target_locators = {}` and matching `signature_digest`) passed upstream `VerifiedOp` `/private/`, signed URI scope using exact `allowed_values` with `within` prefix refinement, or observation entry present while `allowed_attestations = []` | Statically refused (`E0401`, **0 dispatches**; never falls back to ordinary equations; signed observations require complete non-empty scoped locators; exact `allowed_values` refuses static prefix discharge). |
| Separately signed observation fixture setting **both** manifest `output_trust.feed_note = "VerifiedOp"` and signed `max_output_trust.feed_note = "VerifiedOp"` while omitting `feed_note` from `verified_fields` | `d.feed_note` is forced to `Untrusted` by the unauthenticated observational field cap. |
| Upstream `VerifiedOp` URI `https://telemetry.example.invalid/private/` passed to `feed_root` outside signed `policy_scopes.allowed_telemetry_roots` | Refused (`E0401` / pre-dispatch scope error, **0 dispatches**). |
| Monitor control-trust & counter fixtures: (a) `on_diff` with `max_polls: 1, max_events: 1`, verified-only watch under `Top`, `until: in.stop` (`Untrusted`); (b) single-event `on_tick` with `max_events: 1`, trusted watch, empty handler, `until: in.stop` (`Untrusted`), followed by verified-only op; (c) `on_tick` with `max_events: policy.n` (`n: Int<1..2>`), `min_pc_trust = "HumanSigned"`, `HumanSigned` ceilings, empty handler, no `until`; (d) zero-inclusive `policy.n: Int<0..1>` on `max_events` or `on_tick` `max_polls`; (e) `poll_digest@1` (`feed_note: Untrusted`) in `on_diff`; (f) unauthorized `@ext/*` op used exclusively in `monitor.watch` | (a), (b), (c), (e), and (f) refused statically with `E0401`; (d) refused statically with `E0701` (lower bound `< 1`). |
| Ordinary non-observation op (including `idempotent_notify` or `pure`) with `output_trust = "VerifiedOp"`, `completion_trust = "Untrusted"`, discarded result, followed by privileged op | Subsequent privileged op fails `E0401` (`pc_next == Untrusted`). |
| Stale-lock/Pin refusal (any byte edit to `afl-ext-sig.toml` without updating `afl.lock`/Pin) vs semantic `signature_digest` refusal (editing a `[types.*]` record referenced by an op and regenerating `afl.lock` without re-signing `afl-trust/2`) vs detached IR whose authenticated recompilation fails, differs, or lacks authority | Closure / `signature_digest` / authenticated identity-IR verification refuses (**0 dispatches**). |
| `monitor_watch = true` with `reconcilable_mutation` or `suspend_wait`, or step overriding op `execution_mode` | Static refusal (`E0401`). |
| Input named `timeout` or `endorse_with`, local type/schema colliding with built-in scalar/constructor/alias spellings (`[types.Text]`, `[types.Size]`, `[types.Maybe]`, `[schemas.DecisionReceipt]`, `[types.KeyValue]`), non-identifier op/field name, malformed optional `{"some":"value","extra":true}`, nested `Optional<Optional<Text>>` (direct or via alias), exponential DAG alias expansion `> 256` nodes (type, schema, or op), exact limits vs limit + 1, cycle, `Receipt`, `Bytes`, `> 32 MiB` closure | Exact limits pass; reserved input, built-in type/alias collision, bad identifier, extra optional wrapper key, nested optional, overflow, cycle, `Receipt`, `Bytes` fail `E0201`/validation; Gate 6 overflow fails `E0701`. |
| Host connector `signature_digest`, `impl_digest`, or `clock_contract` mismatch, or live call targeting unsupported class (`reconcilable_mutation` / `suspend_wait`) | Live admission refuses with **0 dispatches**. |
| Live crash-recovery windows for active `read_only` calls (`effects.rs:446-489,540-623` dispatch path) and watches (`effects.rs:1155-1259`): claimed dispatch before receipt, missing receipt (unresolved), recovered receipt, recorded observation replay, durable retry accounting | Matches `LANGUAGE-SPEC.md` §7.2 on both watch and ordinary-call dispatch paths; recorded observation replays without re-dispatching. |
| Shared URI containment across compiler, sim, and live (`https://telemetry.example.invalid/ro/run1/`, `s3://bucket/prefix/run1/` vs `.../ro/../etc/`, `.../ro/%2e%2e/`, `.../ro/run1/?q=1`, `.../ro/run1/#frag`, `file:///var/lib/telemetry/`, `file://localhost/var/lib/telemetry/`) | Identical decisions on every surface: valid hierarchical `https://` and `s3://` descendants pass; traversal, query, fragment, and any `file` scheme URI fail closed (`E0401`, **0 effects**). |
| Existing `af-dev-issue.afl` / `autoresearch.afl` upgraded to `afl/policy@10` using implicit `allowed_repos` / `allowed_metrics` vs superseded `afl-package/1` / `afl/policy@9` / `afl-trust/1` or `[owners]` in `afl/policy@10` | Implicit-field workflows pass under upgraded `afl/policy@10`; superseded shapes and illegal/undeclared keys fail closed per ADR-0145 / exit `3`. |

## Compatibility and delivery

- **Baseline & versioning (ADR-0145):** Preserves `afl 1` syntax and implicit-field usage for existing workflows (while intentionally tightening candidate URI query/fragment validation and rejecting `file:///` across compiler, sim, and live). Upgrades persisted local descriptors to `afl-package/2`, static signatures to `afl-ext-sig/1`, standalone policy files to `afl/policy@10`, and signed trust files to `afl-trust/2`. Updates current-release producers, readers, schemas, and fixtures together and requires superseded persisted shapes (`afl-package/1`, `afl/policy@9`, `afl-trust/1`) to fail closed; historical runs remain on their original pinned release. `afl-lock/1` (`artifacts[]` already carries path + digest entries) and `afl/ir@4` remain unchanged only if implementation persists no new lock or IR fields; any changed persisted IR, lock, simulation wire contract, or signed-encoding shape must bump its version and fail closed on the superseded version per ADR-0145.
- **Affected surfaces:** `crates/afl-ir` (`package.rs`, `compiler.rs`, `catalog.rs`, `steps.rs`, `monitor.rs`, `trust.rs`, `lib.rs`, shared URI containment module), `crates/afl-sim` (`values.rs`, `engine/`), `crates/afl-engine` (`approval/trust.rs`, `reducer/mod.rs`, `reducer/expression.rs`, `reducer/effects.rs`, `reducer/monitor.rs`), `crates/af/src/lang` (`config.rs`, `lang.rs`, `lifecycle.rs`, `lifecycle/execution.rs`), `LANGUAGE-SPEC.md` (§3.1, §4.1, §5.1, §6, §7.2–§7.3), and `afl/help@1`.
- **Cross-proposal impact:** Supplies the closure-bound `@ext/*` admission contract explicitly noted by `AFLIP-2026-12-09-research-claim-evidence`, with `AFLIP-2026-12-09-experiment-evidence-ledger` as a prospective consumer. Generic host connector lookup (`crates/af/src/lang/lifecycle/execution.rs:2041-2046`, restricted to `Pure`/`ReadOnly` at lines `379-414`) backs initial live execution; generalizing `afl-harness@1` (`codex.rs`/`implementer.rs`) remains separate work.
- **Availability criteria:** Record availability separately for (1) offline `pkg lock` / `check` / `compile --trust` / `validate` / strict `test` and (2) live `pin` / `start` / `resume` for active `pure` and active `read_only` operations (including `monitor_watch = true`) on Linux, macOS, and Windows once every conformance fixture above passes per platform.

## Alternatives, objections and open decisions

- **Keep `catalog.rs` and `afl/policy@9` closed (status quo):** Forces every domain extension (`@ext/af_anomaly_obs@1`, `@ext/research@1`, `@ext/experiment-ledger@1`) to patch and release `af` core, violating `LANGUAGE-SPEC.md` §3.1 Layer 0 minimalism.
- **Raw JSON Schema as authoritative static type input (rejected):** Raw JSON Schema cannot uniquely determine nominal AFL types (`Text` vs `Uri` vs `Digest` vs `Principal`), absent-vs-null vs `Optional<T>`, or bindable wire encoding. Making closed AFL-native `afl-ext-sig/1` authoritative and deriving/validating JSON Schema from it eliminates ambiguity and keeps `afl-ir` deterministic.
- **Strongest objection — maintaining parallel `afl-ext-sig/1` and `afl-ext/1` manifests:** Keeping static signatures in `afl-ext-sig/1` separate from host deployment metadata in `afl-ext/1` requires hosts to cross-check the two documents. Mitigation: host connector registration verifies exact `signature_digest`, `impl_digest`, and `clock_contract` against locked `afl-ext-sig/1` and signed `afl-trust/2`, refusing on mismatch with zero dispatches. Counterexample that would change the design: if deployment practice prefers one file per connector, merge `afl-ext-sig/1` into `afl-ext/2` and upgrade `docs/design/afl-v1/scenarios/ext/issue-sync-ref/afl-ext.toml` and `scripts/issue-sync-ref.py` together under ADR-0145.
- **Open decision 1 (Single `afl-ext/2` vs split `afl-ext-sig/1`):** Should Terra and Kimi keep static signatures in a standalone `afl-ext-sig/1` (cleanly separating compile-time contract from runtime pool/isolation metadata) or unify both into `afl-ext/2`?
- **Open decision 2 (Future live filesystem root capability):** Confirm whether a follow-up package AFLIP should introduce a dedicated host-confined filesystem root binding (`HostRoot` / `openat` no-follow semantics) for local telemetry directories such as `af_anomaly_guardian`'s read-only telemetry mount, keeping `file:///` permanently out of lexical `within_uri_prefix`.
