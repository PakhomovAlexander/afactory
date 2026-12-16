# Stage 4C product validation receipt

This receipt retains two runs of the same sealed Linux x86_64 `af` executable on 2026-12-12.
The runs close the Stage 4C product-execution evidence gap tracked in
[issue #1373](https://github.com/PakhomovAlexander/afactory/issues/1373). The run evidence is
recorded in the [issue comment](https://github.com/PakhomovAlexander/afactory/issues/1373#issuecomment-7646126346).
Both prior gates passed. The independent bugs and correctness reviews each recorded a major
finding on the missing product run, and the evaluator failed the candidate. Those verdicts
remain the historical record. This receipt records the execution evidence collected afterward.

| Sealed identity | Value |
| --- | --- |
| Source commit | `a0af685eff7e07b03b4b9bcbe9eba5793957dbbe` |
| Source tree | `c020961d2b7fb3d2c7db8381e68c3a57c6eb2b20` |
| AF snapshot | `sha256:cef31b3aa5759178dbb857079ed4c14a1ab121b4edb85368eb908fb340b84ebc` |
| Executable SHA-256 | `d6f2c59afb535fec3818168815178b041efe3ba0e395bdbe3f80bdbb393c9ae4` |

## Read-only placed operation

The confinement probe passed. An unprivileged process obtained the worker identity with
`af lang worker --print-identity`. The same product executable served the admitted worker and
ran the placed workflow with `af lang start` over a Unix socket under normal nested confinement.
The read-only fixture connector ran in an isolated network namespace under root-controlled
admission policy, with no unsafe local trust or external network access. The connector returned
synthetic issue data. At 05:48:08–09 UTC, the driver exited 0 with one pass and zero failures.
The run succeeded for `@af/github@2.fetch_issue@2` and recorded exactly one worker response.

| Run evidence | Value |
| --- | --- |
| Workflow pin | `sha256:67865d799587f6e2fac09b0e30cff43ecda9da8f26f788e684e439b74a5b0abd` |
| Run ID | `run-exec-aaace66e0cff889645ccc33ad331efe98c99897dea436c67c472606f78cc9730` |
| Admitted connector digest | `sha256:f9639875f212028456b04d9765c4dcb82da3dbdbdcf74085e4fe356f499a7e46` |
| Adapter digest | `sha256:7fcbcbb625c042cf7c9e295f0bb604401a0c834b959f2848c86ca01d0e42448b` |
| Idempotency identifier SHA-256 | `87d4d150b713c5c845d07cbe655b57cb87a2abd0420dfdee425454d034485071` |
| Canonical result digest | `sha256:9fa73bb59fc7f55d29abaf4bbb6fc29a228a37ed9f22b44ad3bc169adea2acad` |
| Canonical signed proof SHA-256 | `76701e9cf66cb02a1a2b86cb9b9ed2003c2bc6deae33605871e90f641b501a08` |
| Admitted public key SHA-256 | `7ef5a541ae6202a2415dd5bcb983c49a618cf1df89fe7b92f660922bd9c7c43e` |
| Command driver SHA-256 | `3ad87ea45d49b16abe57a04444553037caecfddfec8b4d6b7e4558bff42227e4` |
| Log SHA-256 | `389a1c41a65759171bbef2ee147b2e8fb2a4498a6b3bc7a81fed59b0b2e29ea6` |

An independent check confirmed the canonical result digest and verified the Ed25519 signature
against the admitted public key. The signed message comprised the response schema, a NUL byte,
and canonical JSON containing the worker fingerprint, adapter digest, idempotency key, result
digest, and usage. This run covers one placed connector read. Remote provider dispatch and
release-wide GA are outside its scope.

## Autoresearch fault simulation

```sh
af lang test docs/design/afl-v1/scenarios/autoresearch.afl.sim.json --faults --seed 1..100 --json
```

The executable exited 0 at Unix time `1797056137`–`1797056138` (06:15:37–38 UTC). All five
cases ran exactly once at each seed from 1 through 100 with faults enabled, for 500 case-seed
passes and zero failures. The simulation ran without launching a worker or an adapter.

| Simulation evidence | Value |
| --- | --- |
| IR digest | `sha256:25048ae2fcc33df006c8a307ce525c383fff796c49107de624598b9baeffe4bf` |
| JSON report SHA-256 | `8c22e60cb551cdd13adcbe7f7f5812474e0760189c04633d3224330a9bf0983b` |

The final integrated 500-seed release matrix remains pending.
