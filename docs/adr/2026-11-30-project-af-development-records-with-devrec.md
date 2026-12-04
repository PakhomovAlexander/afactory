# ADR-2026-11-30-project-af-development-records-with-devrec: Project AF development records with DevRec

Status: accepted on reviewed merge (binding only when merged). Date: 2026-11-30.

Independent feature changes currently edit shared catalogs and re-pin shared
fingerprints. A conflict-free merge can leave either a stale fingerprint or
an incomplete policy. AF will keep reviewed selections in independent
DevRec records, compose them from the same source, and derive the projections
through AF's existing checks and generators.

DevRec is vendored at an exact upstream revision and uses locked
dependencies. Its CLI validates composition and exports the admitted records.
The Rust build uses the same upstream record reader to generate the embedded
schema and topic tables. An incompatible revision needs a common successor
record. Accepted record names and public schema IDs remain stable.

The staged performance policy and inventory remain a checked pair under
[ADR-0185](0185-measure-guarded-kernel-experiments-through-a-literal-bootstrap-over-a-protected-harness.md).
The measure records compose independently. This decision supersedes the
`make check` invocation in ADR-0185 clause 3. Development checks validate
the reviewed binding and a scratch projection of the combined source.
Release preparation regenerates the tracked pair after the version bump.
Prepared and integrated release validation still requires the exact staged
pair. The policy uses each selected metric's unit from the protected suite.
Installed measures still hold the pinned bootstrap and digest. The
bootstrap closure includes the DevRec build and projection inputs. Existing
measurement receipts retain the identity of the instrument that ran them.

The release binding records the approved source, workspace version and
capability digest. Release preparation writes it from the combined source.
The release resolver verifies it before tag creation and on retry. Workflow,
target, capability and test authority stays under review, and the release
controller still binds the fetched source and its exact CI evidence.
The hosted `nobuild` pin check reuses DevRec admission at the reviewed PR
base. It runs the base's pin-check code and requires byte-identical baseline
and pending record inputs. The cold check and ordinary
validation share the AF logical record and release matrix projection.
Changes to the pin-check code, the vendored DevRec CLI or the DevRec inputs
require ordinary validation with the pinned CLI.

Release preparation records the combined target inventory in the changelog
for that version. After publication, the signed pin refresh adds the original
`SHA256SUMS` and `SHA256SUMS.minisig` under `.af/release-checksums/vVERSION/`
in the same pin PR as the lock update. This extends the pin-only file boundary
in [the release and pin review decision](2026-11-09-review-release-contracts-and-pins-before-merge.md).
Ordinary validation verifies the signature with the maintained release key
and checks the trusted tag and every digest against the frozen inventory.
The existing RC3 and RC4 pins use their reviewed publication digests.
The cold path requires the same pin, key and checksum evidence as the
reviewed base for a signed pin. Pin advances require ordinary validation.

Editing shared rendered catalogs by hand would retain the source of
concurrent changes to aggregates. Implementing a second record validator
would require AF to maintain DevRec's revision and conflict semantics. The
chosen design leaves those rules to DevRec.
