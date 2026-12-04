# DevRec schema revisions through the public CLI

On 2026-12-01 the functional DevRec suite passed on Linux as UID 1000 with the pinned Rust
1.88.0 toolchain and the provisioned offline Cargo registry. The Task gate and hosted validation
select `PublicCli.test_help_tracks_revised_shipped_schemas_in_rebuilt_af` through the functional
class assignment for [the DevRec test script](../../scripts/test-devrec-records.py).

Run from the repository root with a populated Cargo cache available to the pinned toolchain.

```sh
CARGO_NET_OFFLINE=true python3 -I scripts/test-devrec-records.py -v
```

The test copies the source into writable scratch, writes three fixture-only schema files, and
uses the pinned DevRec CLI to admit a successor for each active shipped-schema declaration.
The transcript records the offline build and the public commands run against its absolute
executable path. The test required the revised IDs in the listing, the exact fixture bytes
from each schema lookup, and matching text and JSON help bodies for all three topics.

```text
DevRec revise shipped-schema-task-attention-5c458aa8dea2: af/task-attention@2 -> af/task-attention@3
DevRec revise shipped-schema-task-inspection-f23e2435ea1c: af/task-inspection@24 -> af/task-inspection@25
DevRec revise shipped-schema-result-document-2e812f350795: af/result-document@1 -> af/result-document@2
{'records': 690, 'schema': 'devrec/check@1'}
$ cargo -vV
$ cargo build --offline --locked --bin af --config profile.dev.debug=0 --target x86_64-unknown-linux-gnu --target-dir /tmp/af-revised-help-74b564v8/source/target
    Finished `dev` profile [unoptimized] target(s) in 3m 27s
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af schema show
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af schema show af/task-attention@3
  af/task-attention@3 (exact schema bytes)
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af schema show af/task-inspection@25
  af/task-inspection@25 (exact schema bytes)
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af schema show af/result-document@2
  af/result-document@2 (exact schema bytes)
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af help task-states
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af help task-states --json
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af help json
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af help json --json
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af help scenarios
$ /tmp/af-revised-help-74b564v8/source/target/x86_64-unknown-linux-gnu/debug/af help scenarios --json
```

Selected lines from the help output and the unittest result follow. The indented command examples
and concrete JSON example retained their formatting. An old ID hardcoded into any of the checked
current reference positions fails the corresponding revised-ID assertion.

```text
need nothing are counted. Under --json, `af/task-attention@3` holds all seven groups.
`phase/outcome/cause`, for example `finished/gate_failed/check_failed`; `outcome` is present once
  af review inspect TASK_ID --json    af/task-inspection@25
  af task list --attention --json      af/task-attention@3: seven groups by what each Task
`af/result-document@2` JSON document. It specifies `observed_unix_ms`, `stale_after_ms` and an
  "schema": "af/result-document@1",
`snapshot` with type `af/SourceTree@1`. Both `authority.task_templates` and machine policy
Ran 11 tests in 231.010s

OK
```
