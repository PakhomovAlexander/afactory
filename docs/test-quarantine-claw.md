# Confirming quarantined tests on Claw

How the owner settles the entries of `.config/test-quarantine.json`
([ADR-0268](adr/0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md),
[`test-classes.md`](test-classes.md), "Quarantine"): `scripts/test-quarantine.py confirm` runs
the quarantined tests 50 times under load on the Claw VM and writes a report, and
`scripts/test-quarantine.py apply` turns that report into the file change and the issue bodies on
the owner's machine. Nothing here runs in a gate or in CI.

## What `confirm` does

```sh
python3 scripts/test-quarantine.py confirm --report FILE [--runs N] [--only IDENTITY ...] \
    [--test-threads N] [--load functional|none] [--cargo PATH] [--inventory FILE]
```

`--cargo` selects the nextest runner. Catalog validation builds the pinned DevRec host
CLI with Cargo from `PATH`, or the real Cargo's absolute path in `CARGO` when the
runner uses a separate tool environment.

- It confirms every entry of the file, or only the `--only` identities (repeatable).
- Each of the N runs (`--runs`, default 50) is one whole
  `cargo nextest run --workspace --locked --profile ci --no-fail-fast --retries 0` of an exact
  filter that selects just those identities, at `--test-threads` (default: the CPU count), with
  its own JUnit, through `scripts/nextest-gate.py`'s run. Every run runs: a failure stops
  nothing and is never rerun alone.
- With `--load functional`, the default, the functional class's own selection (the filter
  `scripts/test-classes.py` generates for the gate, which leaves every quarantined identity out)
  runs in a loop beside the runs until they end. A load run counts when its supervisor confirms
  that it spawned the command in the same session. Test failures in that command do not affect
  confirmation. A load launch or cleanup failure stops confirmation without a report. Shutdown
  revokes pending launch authorization and briefly waits for the supervisor to report its
  decision. Only an explicit cancellation acknowledgement after authorization EOF makes a
  cancelled launch successful. Missing or invalid status prevents a report. A spawn confirmation
  received during shutdown still counts once. Shutdown signals the owned group before reaping its
  leader and waits for the group to disappear. On macOS, signal retries use a short part of the
  cleanup budget, leaving time to reap the supervisor and wait for remaining members to disappear.
  `--load none` turns the load off. The default inventory is
  `cargo nextest list --workspace --locked --message-format json`, which builds every
  default-feature test binary before the first run.
- Each identity is `flaky` when it failed in some runs but not all, `always_fails` when it failed
  in every run, and `clean` when it never failed. A run that ends without a JUnit, or whose JUnit
  has no result for an identity, stops `confirm`: it names the run and writes no report,
  because a missing result is not a pass.
- `--report FILE` must not exist; it is never overwritten. The report is one
  `af.test-quarantine-confirm/1` document (`schemas/test-quarantine-confirm-v1.json`). It holds
  the git commit, today, the host (`platform.system()`, machine, CPU count, thread count), the
  load and the number of load runs, N, and per identity its failure count, the runs that failed,
  its classification and the first failure's JUnit output, bounded at 64 KiB.

One run takes about as long as the slowest selected test and nextest's start, so 50 runs take
the selected tests' time × 50, with the load running beside them the whole time. The first
build of the test binaries comes before that.

## Run it on Claw

Claw is `ssh claw-3`: Linux x86_64, 12 vCPU, Docker 29, and no Rust toolchain on the host, so
the run happens in a container. The image is built once on Claw from the Rust image of
`rust-toolchain.toml`'s version, `rust:1.88.0`. It adds Python, git and the prebuilt
cargo-nextest 0.9.132 release binary: `cargo install cargo-nextest` does not work there, because
current cargo-nextest releases require a newer rustc than 1.88.0. It also adds the unprivileged
user `tester` (uid 1000), and the clone and the confirmation run as that user, never as root:
tests run as root behave differently, for example root ignores the read-only fixtures. Build it
once, tagged `af-quarantine-confirm:1.88.0`:

```sh
ssh claw-3 bash -s <<'CLAW'
set -e
docker build -t af-quarantine-confirm:1.88.0 - <<'DOCKERFILE'
FROM rust:1.88.0
RUN apt-get update && apt-get install -y --no-install-recommends python3 git curl ca-certificates && rm -rf /var/lib/apt/lists/*
RUN curl -LsSf https://get.nexte.st/0.9.132/linux | tar zxf - -C /usr/local/cargo/bin && cargo-nextest nextest --version
RUN useradd -m -u 1000 tester
USER tester
DOCKERFILE
CLAW
```

The source is a fresh clone of the commit to confirm, mounted in, so the report's commit is that
commit. On the owner's machine, pick the commit (the `main` commit whose
`.config/test-quarantine.json` holds the entries):

```sh
COMMIT=$(git rev-parse origin/main)
```

First prepare the checkout on Claw. The commit is passed to the remote shell, which reads the
commands from the quoted here-document, so nothing in it is expanded on the owner's machine. The
mounted directory `$WORK/run` must be owned by uid 1000: uid 1000 creates it directly, root can
change its owner directly, and any other SSH user needs `sudo chown` before the container clones:

```sh
ssh claw-3 COMMIT="$COMMIT" bash -s <<'CLAW'
set -e
WORK="$HOME/af-quarantine-$COMMIT"
mkdir -p "$WORK/run"
case "$(id -u)" in
  1000) ;;
  0) chown 1000:1000 "$WORK/run" ;;
  *) sudo chown 1000:1000 "$WORK/run" ;;
esac
docker run --rm -v "$WORK/run":/work -w /work af-quarantine-confirm:1.88.0 sh -c "
  git clone https://github.com/PakhomovAlexander/afactory.git src &&
  git -C src checkout --detach $COMMIT"
CLAW
```

Then run this launch block. The host's `git` needs `-c safe.directory='*'` to verify the checkout
another uid owns before the detached launch. Host Python materializes the whole production
`perflab` package fresh from the verified `COMMIT` object in a private host-only directory beside
`run`, outside every container bind mount. It refuses a dirty source (including staged, untracked
and ignored files), comparing package files and executable bits directly with the commit before
importing only the host-only copy. It never runs checkout filters or filesystem-monitor hooks to check
cleanliness. Archive links and paths outside the package refuse. Its temporary directory is
removed without following links on exit. Python
binds the installed root-owned anchor's exact identity to the checked `MachineLock`, held in the
parent through Docker execution and confirmed container removal. Docker's `--init` reaps
orphaned load descendants so the confirmation can verify that the process group disappeared.

```sh
ssh claw-3 COMMIT="$COMMIT" bash -s <<'CLAW'
set -e
WORK="$HOME/af-quarantine-$COMMIT"
test "$(git -c safe.directory='*' -C "$WORK/run/src" rev-parse HEAD)" = "$COMMIT"
nohup python3 -I -B - "$WORK" "$COMMIT" > "$WORK/confirm.log" 2>&1 <<'PYCODE' &
import io
import os
from pathlib import Path, PurePosixPath
import stat
import subprocess
import sys
import tarfile
import tempfile

work, commit = sys.argv[1:]
package = "scripts/performance/perflab"
git = ["git", "--no-replace-objects", "-c", "core.fsmonitor=false",
       "-c", "safe.directory=*", "-C",
       os.path.join(work, "run/src")]
if subprocess.check_output(git + ["rev-parse", "HEAD"], text=True).strip() != commit:
    sys.exit("Refusing confirmation: checkout HEAD differs from COMMIT")
def dirty_source():
    sys.exit("Refusing confirmation: dirty host authority source; restore the verified package")

if subprocess.check_output(git + ["diff-index", "--cached", "--no-ext-diff", "--no-textconv",
                                  "--name-only", commit, "--", package]):
    dirty_source()
archive = subprocess.check_output(git + ["archive", "--format=tar", commit, package])
with tempfile.TemporaryDirectory(prefix="host-authority-", dir=work) as authority:
    committed = {}
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:") as source:
        for member in source:
            path = PurePosixPath(member.name)
            if (path.is_absolute() or ".." in path.parts
                    or not (member.isdir() or member.isfile())
                    or (member.isfile() and not member.name.startswith(package + "/"))
                    or (member.isdir() and member.name.rstrip("/") not in
                        ("scripts", "scripts/performance", package)
                        and not member.name.startswith(package + "/"))):
                sys.exit("Refusing confirmation: unsafe host authority archive member")
            destination = Path(authority).joinpath(*path.parts)
            if member.isdir():
                destination.mkdir(parents=True, exist_ok=True)
            else:
                destination.parent.mkdir(parents=True, exist_ok=True)
                data = source.extractfile(member).read()
                committed[member.name] = (data, member.mode & 0o111)
                with destination.open("xb") as output:
                    output.write(data)
    if not {package + "/__init__.py", package + "/host_lock.py"} <= set(committed):
        sys.exit("Refusing confirmation: incomplete host authority archive")
    checkout = Path(work) / "run/src"
    actual = set()
    if any((checkout / part).is_symlink()
           for part in ("scripts", "scripts/performance", package)):
        dirty_source()
    for directory, dirs, files in os.walk(checkout / package, followlinks=False):
        if any((Path(directory) / name).is_symlink() for name in dirs + files):
            dirty_source()
        actual.update(str((Path(directory) / name).relative_to(checkout)) for name in files)
    if actual != set(committed):
        dirty_source()
    try:
        for name, (data, executable) in committed.items():
            fd = os.open(checkout / name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as current:
                mode = os.fstat(fd).st_mode
                if (not stat.S_ISREG(mode) or mode & 0o111 != executable
                        or current.read(len(data) + 1) != data):
                    dirty_source()
    except OSError:
        dirty_source()
    sys.path.insert(0, os.path.join(authority, "scripts/performance"))
    from perflab import host_lock

    try:
        identity = host_lock.read_anchor(required=True)
        with host_lock.MachineLock(expected_identity=identity) as lock:
            lock.guard()
            result = subprocess.run([
                "docker", "run", "--rm", "--init", "--name", "afq-confirm",
                "-v", os.path.join(work, "run") + ":/work", "-w", "/work/src",
                "af-quarantine-confirm:1.88.0", "python3", "scripts/test-quarantine.py",
                "confirm", "--report", "/work/confirm.json",
            ])
            # Docker reserves these exit codes for launch or command execution failures.
            if result.returncode < 0 or result.returncode in (125, 126, 127):
                sys.exit("Refusing confirmation: Docker failed; retaining machine fence; "
                         "operator recovery must confirm all owned resources stopped before fence cleanup")
            # A successful all-container inventory must confirm --rm finished, including
            # stopped containers. An inspect error alone cannot prove absence.
            remaining = subprocess.run([
                "docker", "container", "ls", "--all", "--filter", "name=^/afq-confirm$",
                "--format", "{{.ID}}",
            ], capture_output=True, text=True)
            if remaining.returncode or remaining.stdout.strip():
                sys.exit("Refusing confirmation: container absence is unconfirmed; retaining machine fence; "
                         "operator recovery must confirm all owned resources stopped before fence cleanup")
            lock.confirm_clean()
    except host_lock.Refused as refused:
        if refused.reason != "concurrent_shard":
            print("Refusing confirmation: %s. Missing or unsafe coordination state requires "
                  "operator provisioning/recovery; operator recovery must confirm all owned "
                  "resources stopped before fence cleanup." % refused, file=sys.stderr)
        sys.exit(1)
sys.exit(result.returncode)
PYCODE
CLAW
```

Claw also hosts the performance laboratory, whose experiments take a non-blocking exclusive
`flock` on `/tmp/af-perf-machine.lock` (`scripts/performance/perflab/host_lock.py`,
[`performance-local-executor.md`](performance-local-executor.md)). The confirmation holds that
lock for its whole run, so an experiment started meanwhile refuses to start rather than measure
under load, and the confirmation does not start while an experiment holds the lock: `MachineLock`
acquires non-blockingly and exits 1 at once when busy, no `afq-confirm` container appears and
`confirm.log` stays empty. Once the lock is free, repeat only the launch block above, with the
same `COMMIT`; do not repeat the
preparation block or `git clone`.

The required `/etc/af-perf-machine-lock.json` anchor must be root-owned and safe. Production
`MachineLock` opens the existing lock without creation or symlink following and checks its
regular-file type, single link, mode, named versus held inode and anchored device/inode. Missing,
unsafe or mismatched anchor/lock state refuses before Docker and needs operator provisioning or
recovery as described in the performance operator guide; never automatically create, repin,
remove or replace coordination state to get a confirmation started.

After acquiring the lock, its constructor also refuses if `/tmp/af-perf-machine.lock.fence` exists
(including a dangling symlink), recording the refusal in `confirm.log` before Docker starts.
This fence means an experiment's or confirmation's cleanup is uncertain
([ADR-0240](adr/0240-execute-performance-experiments-independently-on-a-locked-vm.md)). Operator
recovery must confirm all owned resources stopped before fence cleanup; the launch never removes
or bypasses an existing fence. Repeat only the launch block after operator recovery.

The launch creates its own durable fence after acquisition and before Docker. After Docker returns,
it checks `docker container ls --all` for the exact name `afq-confirm`: only a successful empty
listing confirms that no running or stopped container remains and `--rm` cleanup finished. Then
it removes its own fence and returns the confirmation's exit status, including a nonzero test
result. Parent death, a Docker or inspection error, or a remaining container retains the fence;
the released `flock` alone cannot admit the next launch. Do not retry until operator recovery
has confirmed cleanup.

`nohup` and the background job detach the confirmation, so an ssh disconnect does not kill it.
Wait until `docker ps --filter name=afq-confirm` no longer lists the container, then read the end
of the log:

```sh
ssh claw-3 'docker ps --filter name=afq-confirm'
ssh claw-3 "tail -n 20 af-quarantine-$COMMIT/confirm.log"
```

Back on the owner's machine, copy the report and the log:

```sh
scp "claw-3:af-quarantine-$COMMIT/run/confirm.json" "$TMPDIR/confirm.json"
scp "claw-3:af-quarantine-$COMMIT/confirm.log" "$TMPDIR/confirm.log"
```

`confirm` prints each identity's classification and `confirm: wrote /work/confirm.json`, which
is `run/confirm.json` on Claw. It exits 1, with no report, when the file fails a guard, a run
lacks a result, or the report file exists.

The first run on Claw (12 vCPU, 2026-10-30, `main` 10b6db0f) built the test binaries in 1 min
35 s. Its 50 runs of nine tests, with the functional class looping beside them for 6 load runs,
then finished within minutes, because the slowest of the nine took 6.6 s. All nine were clean on
Linux, so ADR-0268's platform rule kept every entry with macOS evidence `quarantined`.

## Recovery after expiry

`confirm` and `apply` accept expired input entries so fresh confirmation can recover the
catalog. Apply accepts reports at most 14 days old (inclusive) on the actual apply date,
including clean and always-failing results. Each reported identity must also have a report date
on or after its current `since` date; evidence from an earlier window is refused. These input
evidence checks also run before previewing actions without `--write`. All other guards still
apply. Expiry remains an error for gates, plans, audits and `scan`; do not change the clock or edit dates to bypass it.

Before `apply --write` writes the catalog or any issue body, the entire resulting catalog must
pass strict current-date validation. Confirm and resolve every expired entry: a fresh flaky
confirmation sets its window to the report date through report date + 14 days, and a clean
confirmation from its evidence platform removes it.
Reapplying the same report never moves its expiry forward. A clean report from another platform
retains its original dates, so an expired entry blocks writing, as does an unrelated expired
entry absent from the report. Preview with `apply` without
`--write` to see the proposed actions; it does not certify that the result passes the write guards.

## Apply the report

On the owner's machine, in a checkout of `main` at or after the confirmed commit:

```sh
python3 scripts/test-quarantine.py apply "$TMPDIR/confirm.json"     # print what it would do
git switch -c test-quarantine-confirm
python3 scripts/test-quarantine.py apply "$TMPDIR/confirm.json" --write \
    --issues "$TMPDIR/quarantine-issues"
```

- A `flaky` entry becomes `state: flaky`, `since` the confirmation report date, `expires` that
  date + 14 days, its `evidence` and `issue` kept, and gets the body of an issue titled `flaky: <identity>`.
- An `always_fails` entry is removed, so the test fails every gate again, and gets a P0 issue
  body: main is broken.
- A `clean` entry is removed only when the report's host platform is the evidence platform: the
  entries' evidence comes from macOS gates (`Darwin`), because this repository's af gates run
  locally on macOS and the list rows carry no platform. `--evidence-platform linux` says the
  evidence came from Linux gates. A clean Claw (`Linux`) report therefore keeps a macOS entry
  `quarantined` with its dates untouched, and `apply` prints why.

Each issue body holds the failing output, the failing runs out of N, the commit, the host and
the evidence Tasks. `apply` refuses, and writes nothing, a report from a later day than today, a
report naming an identity the file no longer holds, a body that already exists under `--issues`,
and a result any quarantine guard refuses, as `scan --write` does. Without `--write` it changes
nothing.

Apply stages the validated outputs on their destination filesystems, creates issue bodies
exclusively, then atomically replaces the catalog if it changed. If publishing a body or
replacing the catalog fails, the original catalog stays intact. Rollback moves each potentially
owned body into private staging and verifies the inode there before discarding it. If an
independent writer replaced the body during rollback, apply restores that entry at its public
name with an exclusive hard link. Applies that share an issue directory serialize publication
and rollback even when they use different catalogs. A concurrent apply or scan on the same
catalog waits for publication or rollback to finish before reading it.

The filesystem operations available on Linux and macOS cannot atomically unlink a name only
if it still refers to a specific inode. The public name can be briefly vacant during rollback.
If an independent writer claims it again before restoration, or the captured entry cannot be
hard-linked, apply leaves the public name as it is and reports the private staging path where
it retained the captured entry for recovery. It still removes its own staged issue bodies.

On success, apply prints one `gh issue create` line per body. A staging cleanup error after
publication appears as a warning on stderr and apply still succeeds. File each issue with the
printed command:

```sh
gh issue create --title 'flaky: <identity>' --label flaky \
    --body-file "$TMPDIR/quarantine-issues/flaky-<identity slug>.md"
gh issue create --title 'P0: <identity> fails in every run' --label P0 \
    --body-file "$TMPDIR/quarantine-issues/p0-<identity slug>.md"
```

Optionally write a flaky issue's number into its entry's `issue` field. Then check the file and
commit it; `make check` validates it again:

```sh
python3 scripts/test-classes.py audit
git commit -am 'test quarantine: apply the confirmation of <commit>'
```

Like every change to this repository, the pull request carries an `af task report` block
([ADR-0142](adr/0142-carry-the-af-task-report-in-every-pull-request.md)) and the lines-added block
([ADR-0195](adr/0195-state-the-lines-a-pull-request-adds-per-directory-and-check-them.md)), which the PR report
check requires, and the quarantine block when the commit adds an entry to
`.config/test-quarantine.json`. `apply` changes and removes entries but adds none, so for its
commit alone `scripts/pr-quarantine.py` says no block is needed; the body below adds the block
only when the script prints one. The commit is a hand-made candidate, so an af verification Task judges it
(`default-light/verification`,
[ADR-0262](adr/0262-offer-a-light-default-pipeline-for-small-changes.md)), with `../base` the commit before it and the
confirmation report as its evidence. Then build the body from that Task and open the pull request:

```sh
{
  echo '## What'; echo
  echo 'Apply the Claw confirmation of <commit> to .config/test-quarantine.json.'; echo
  echo '## af task report'; echo
  af task report <verification Task ID>
  echo; echo '## Lines added'; echo
  python3 scripts/pr-lines.py --base origin/main
  python3 scripts/pr-quarantine.py --base origin/main > "$TMPDIR/quarantine-block.md"
  if [ -s "$TMPDIR/quarantine-block.md" ]; then
    echo; echo '## Test quarantine'; echo
    cat "$TMPDIR/quarantine-block.md"
  fi
} > "$TMPDIR/quarantine-pr.md"
git push -u origin test-quarantine-confirm
gh pr create --title 'test quarantine: apply the confirmation of <commit>' \
    --body-file "$TMPDIR/quarantine-pr.md"
```

## A macOS-only entry

A clean Linux confirmation never releases an entry whose evidence comes from macOS gates. To
release one, run `confirm` locally on macOS, on a clean checkout of the commit to confirm, and
apply that report:

```sh
python3 scripts/test-quarantine.py confirm --report "$TMPDIR/confirm-macos.json" --only '<identity>'
python3 scripts/test-quarantine.py apply "$TMPDIR/confirm-macos.json" --write \
    --issues "$TMPDIR/quarantine-issues"
```

Otherwise the entry stays `quarantined` until a fix removes it or it expires.
