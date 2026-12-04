"""The protected harness of guarded kernel experiments (p7, ADR-0185; design section 13).

A kernel experiment measures a candidate Snapshot with a command its captured code policy
declares (ADR-0132). The command here is the literal isolated Python bootstrap `BOOTSTRAP`,
captured in that policy with the exact protected-harness digest it expects as its first
argument. Before anything of the candidate is imported or built, it walks the measured
Snapshot, refuses every symbolic link, special file and undecodable name anywhere in it, and
hashes the exact protected closure:

- the laboratory driver `scripts/performance`, the registry, golden entries and every fixture
  of `fixtures/performance`, the native probe and its adapters, the supervisor example, and the
  default-off trace and calibration helpers of `af-contracts`;
- the complete build closure wherever it appears, additions included: every `Cargo.toml`,
  `Cargo.lock`, `build.rs`, `rust-toolchain` or `rust-toolchain.toml`, and every file below any
  `.cargo` directory.

A missing required file, an extra protected file (a Python bytecode file in the driver, a new
manifest or Cargo configuration), a changed byte or a digest other than the captured one
refuses the measurement with exit 2 and no report. Only then does it run the verified driver's
`measure` command. The only exclusion is the staged policy subtree
`fixtures/performance/kernel-measure`, which holds the expected digest itself; it may hold only
nonexecuted `.md`, `.toml` and `.json` data, never a build input.

`BOOTSTRAP` is the one definition of these rules: the staged policy embeds it verbatim, and the
digest and re-pin tooling (`digest`, `check_staged`, `render_staged`) execute the same text. The
expected digest is never read from the measured tree: a candidate cannot change the bootstrap or
the digest the captured authority holds. A protected harness does not make arbitrary product
code trustworthy; golden oracles and code review remain necessary.
"""
import fnmatch
import hashlib
import json
import os
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
import re

from .values import ContractError, require

STAGED_DIR = "fixtures/performance/kernel-measure"
STAGED_POLICY = STAGED_DIR + "/code-policy-measures.toml"
STAGED_INVENTORY = STAGED_DIR + "/inventory.json"
RELEASE_BINDING = STAGED_DIR + "/release-binding.json"
RELEASE_CONTRACT = "scripts/release-contract.json"
STAGED_FILES = (STAGED_POLICY, STAGED_INVENTORY)
RELEASE_FILES = (*STAGED_FILES, RELEASE_BINDING)
RELEASE_METADATA = frozenset({"Cargo.toml", "Cargo.lock", "CHANGELOG.md",
                              RELEASE_CONTRACT, *RELEASE_FILES})
INVENTORY_SCHEMA = "af.perf-kernel-inventory/1"
DEVREC_ADOPTION_BASE = "7fe9aafe4347607cc00ad76f41a2e36a29e9079f"
DEVREC_ADOPTION_TREE = "461ac16cf9371ec3a2089ca34eacc1e223a5341f"
DEVREC_ADOPTION_BLOB = "5fbc21ab0a570ef0bdb68585b8ed9ba0611209c1"
DEVREC_ADOPTION_CONTRACT = "sha256:83ea4e31a347d6c04ece71fe51353f4d47c4b21ca68a5f05485562fca94968e9"
# The version in the pinned adoption contract above remains an integration
# projection for its lifetime. Release preparation must advance the version.
DEVREC_ADOPTION_VERSION = "0.15.3-rc.9"

# The literal bootstrap. It is executed by `python3 -I -S -B -c BOOTSTRAP DIGEST measure ...`
# from the measured Snapshot's root; its own imports are standard-library modules only, and the
# current directory is removed from the path before any of them.
BOOTSTRAP = r'''import sys
sys.path[:] = [entry for entry in sys.path if entry not in ("", ".")]
sys.dont_write_bytecode = True
import hashlib
import os
import stat
import unicodedata

SCHEMA = "af.perf-kernel-harness/1"
EXCLUDED = "fixtures/performance/kernel-measure"
STAGED_SUFFIXES = (".md", ".toml", ".json")
TREES = ("scripts/performance", "fixtures/performance", ".config/devrec", "scripts/vendor/devrec",
         "crates/af-runtime/examples/perf-probe",
         "crates/af-process/examples/perf-supervisor")
FILES = ("scripts/devrec_records.py", "crates/af-runtime/examples/perf-probe.rs",
         "crates/af-process/examples/perf-supervisor.rs",
         "crates/af-contracts/src/perf_calibration.rs",
         "crates/af-contracts/src/perf_trace.rs")
NAMES = ("Cargo.toml", "Cargo.lock", "build.rs", "rust-toolchain", "rust-toolchain.toml")
REQUIRED = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "scripts/performance/cli.py",
            "fixtures/performance/suite.toml", "fixtures/performance/golden/native.json",
            "crates/af-runtime/Cargo.toml") + FILES
FILES_MAX = 8192
ENTRIES_MAX = 200000
BYTES_MAX = 64 * 1024 * 1024


class Refused(Exception):
    pass


def fold(path):
    """`path` caselessly: a case-insensitive filesystem opens BUILD.RS for build.rs and
    .CaRgO/config.toml for .cargo/config.toml, so classification never depends on case or on
    canonically equivalent spellings."""
    return unicodedata.normalize("NFD", unicodedata.normalize("NFD", path).casefold())


FOLDED_FILES = tuple(fold(path) for path in FILES)
FOLDED_NAMES = tuple(fold(name) for name in NAMES)
FOLDED_TREES = tuple(fold(tree) + "/" for tree in TREES)


def protected(path):
    folded = fold(path)
    parts = folded.split("/")
    return (folded in FOLDED_FILES or parts[-1] in FOLDED_NAMES or ".cargo" in parts[:-1]
            or folded.startswith(FOLDED_TREES))


def staged(path):
    return path == EXCLUDED or path.startswith(EXCLUDED + "/")


def name_of(raw, where):
    try:
        name = os.fsencode(raw).decode("utf-8")
    except UnicodeError:
        raise Refused("%s holds a name that is not UTF-8" % (where or "the root"))
    if not name or "\n" in name or "\\" in name or name in (".", ".."):
        raise Refused("%s holds the name %r" % (where or "the root", name))
    return name


def walk(root):
    """Every regular file below `root`, relative; a link or special file anywhere refuses."""
    out, pending, seen = [], [""], 0
    while pending:
        relative = pending.pop()
        with os.scandir(os.path.join(root, relative) if relative else root) as listing:
            for entry in listing:
                seen += 1
                if seen > ENTRIES_MAX:
                    raise Refused("the measured tree holds more than %d entries" % ENTRIES_MAX)
                name = name_of(entry.name, relative)
                path = relative + "/" + name if relative else name
                mode = entry.stat(follow_symlinks=False).st_mode
                if stat.S_ISLNK(mode):
                    raise Refused("%s is a symbolic link; a measured tree holds none" % path)
                if stat.S_ISDIR(mode):
                    pending.append(path)
                elif stat.S_ISREG(mode):
                    out.append(path)
                else:
                    raise Refused("%s is not a regular file or directory" % path)
    return out


def listed_files(root, paths):
    """The given relative files, each a regular file reached through no link."""
    out = []
    for path in paths:
        parts = path.split("/")
        for index in range(1, len(parts) + 1):
            current = os.path.join(root, *parts[:index])
            mode = os.lstat(current).st_mode
            if stat.S_ISLNK(mode):
                raise Refused("%s is a symbolic link; a measured tree holds none"
                              % "/".join(parts[:index]))
            if index < len(parts) and not stat.S_ISDIR(mode):
                raise Refused("%s is not a directory" % "/".join(parts[:index]))
            if index == len(parts) and not stat.S_ISREG(mode):
                raise Refused("%s is not a regular file" % path)
        out.append(path)
    return out


def file_digest(root, path):
    descriptor = os.open(os.path.join(root, *path.split("/")),
                         os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    try:
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode):
            raise Refused("%s is not a regular file" % path)
        if info.st_size > BYTES_MAX:
            raise Refused("%s holds %d bytes, over %d" % (path, info.st_size, BYTES_MAX))
        digest, size = hashlib.sha256(), 0
        while True:
            chunk = os.read(descriptor, 1024 * 1024)
            if not chunk:
                break
            size += len(chunk)
            if size > BYTES_MAX:
                raise Refused("%s grew past %d bytes while it was read" % (path, BYTES_MAX))
            digest.update(chunk)
        return size, "sha256:" + digest.hexdigest()
    finally:
        os.close(descriptor)


def inventory(root, paths=None, hash_file=file_digest):
    """(digest, entries): the protected closure of `root`, each entry (path, size, sha256)."""
    files = walk(root) if paths is None else listed_files(root, paths)
    entries = []
    for path in sorted(files, key=lambda item: item.encode("utf-8")):
        if staged(path):
            parts = fold(path).split("/")
            if parts[-1] in FOLDED_NAMES or ".cargo" in parts[:-1] or "__pycache__" in parts \
                    or not path.endswith(STAGED_SUFFIXES):
                raise Refused("%s: the staged policy subtree holds only nonexecuted .md, .toml "
                              "and .json data" % path)
            continue
        if protected(path):
            entries.append((path,) + hash_file(root, path))
            if len(entries) > FILES_MAX:
                raise Refused("more than %d protected files" % FILES_MAX)
    present = set(entry[0] for entry in entries)
    missing = [path for path in REQUIRED if path not in present]
    if missing:
        raise Refused("required protected files are missing: %s" % ", ".join(missing[:8]))
    digest = hashlib.sha256((SCHEMA + "\n").encode("utf-8"))
    for path, size, sha in entries:
        digest.update(("%s\0%d\0%s\n" % (path, size, sha)).encode("utf-8"))
    return "sha256:" + digest.hexdigest(), entries


if __name__ == "__main__":
    root = os.getcwd()
    if len(sys.argv) < 3 or not sys.argv[1].startswith("sha256:"):
        sys.stderr.write("kernel-measure guard: expected DIGEST COMMAND...\n")
        sys.exit(2)
    try:
        found, entries = inventory(root)
    except (Refused, OSError) as error:
        sys.stderr.write("kernel-measure guard: refused before any candidate import or build: "
                         "%s\n" % error)
        sys.exit(2)
    if found != sys.argv[1]:
        sys.stderr.write("kernel-measure guard: refused before any candidate import or build: "
                         "the protected harness of %d files has digest %s, not the captured "
                         "%s\n" % (len(entries), found, sys.argv[1]))
        sys.exit(2)
    sys.stderr.write("kernel-measure guard: %d protected files match %s\n"
                     % (len(entries), found))
    import runpy
    driver = os.path.join(root, "scripts", "performance", "cli.py")
    sys.argv = [driver] + sys.argv[2:]
    runpy.run_path(driver, run_name="__main__")
'''

# The arguments every staged measure command starts with: isolated mode (no environment
# variables, no user site, no script directory on the path), no site module, no bytecode.
PYTHON = "python3"
PYTHON_FLAGS = ("-I", "-S", "-B", "-c")


def _rules():
    namespace = {"__name__": "perflab.kernel_guard.bootstrap"}
    exec(compile(BOOTSTRAP, "<kernel-measure bootstrap>", "exec"), namespace)
    return namespace


RULES = _rules()


def tracked_paths(root):
    """The files of a Git checkout that a Snapshot of it would capture: tracked files and
    untracked ones that are not ignored, so an incidental ignored cache (a local `__pycache__`)
    is not part of the inventory while committed bytecode is. None outside a work tree."""
    git = Path(root) / ".git"
    if not git.exists() or (git.is_dir() and not any(git.iterdir())):
        return None
    result = subprocess.run(["git", "-C", root, "ls-files", "-z", "--cached", "--others",
                             "--exclude-standard"], stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, timeout=60,
                            env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                                 "GIT_CONFIG_NOSYSTEM": "1", "LC_ALL": "C"})
    require(result.returncode == 0, "git ls-files failed in %s: %s"
            % (root, result.stderr.decode("utf-8", "replace")[-1024:]))
    paths = set()
    for raw in result.stdout.split(b"\0"):
        if not raw:
            continue
        path = raw.decode("utf-8")
        # A deleted but still-indexed file is not in the tree a Snapshot would capture.
        if os.path.lexists(os.path.join(root, *path.split("/"))):
            paths.add(path)
    return sorted(paths)


def digest(root, paths=None, *, record_bytes=None):
    """(digest, entries) of `root` under exactly the bootstrap's rules; `paths`, when given, is
    the file list to judge, else the whole tree is walked. Captured record bytes can supply
    the hashes for the files that will also be projected into policy."""
    def hash_file(root, path):
        if path in record_bytes:
            body = record_bytes[path]
            return len(body), "sha256:" + hashlib.sha256(body).hexdigest()
        return RULES["file_digest"](root, path)

    try:
        if record_bytes is None:
            return RULES["inventory"](root, paths)
        return RULES["inventory"](root, paths, hash_file)
    except (RULES["Refused"], OSError) as error:
        raise ContractError("the protected harness of %s is refused: %s" % (root, error))


# What Cargo keeps in its home besides configuration: package caches, locks, registries, Git
# checkouts and installed binaries. None is a build input of the checkout.
CARGO_HOME_STATE = (".package-cache", ".package-cache-mutate", ".global-cache", ".crates.toml",
                    ".crates2.json", "registry", "git", "bin")


def _inside(path, root):
    """`path` relative to `root` when it lies strictly below it, else None."""
    try:
        relative = os.path.relpath(os.path.realpath(path), os.path.realpath(root))
    except ValueError:
        return None
    if relative in (".", "") or relative == os.pardir or relative.startswith(os.pardir + os.sep):
        return None
    return relative.replace(os.sep, "/")


def author_state(root, environ=None):
    """(home, cargo homes): the author's own machine state below `root`, which no checkout
    holds, so no pin may depend on it. A Worker sandbox may set `HOME` inside the tree it works
    on (or to the tree itself), and Cargo then writes `$HOME/.cargo/.package-cache` and
    `$HOME/.cargo/registry/CACHEDIR.TAG` there; a developer machine has neither. `home` is the
    author's `HOME` when it lies strictly below `root`, else None: everything below it is
    ignored. Each Cargo home below or at `root` (`CARGO_HOME`, `$HOME/.cargo`) loses only
    Cargo's own state (`CARGO_HOME_STATE`); its configuration stays a protected build input."""
    environ = os.environ if environ is None else environ
    home = environ.get("HOME")
    cargo_homes = set()
    for candidate in (environ.get("CARGO_HOME"), home and os.path.join(home, ".cargo")):
        if candidate:
            relative = _inside(candidate, root)
            if relative is not None:
                cargo_homes.add(relative)
    return (_inside(home, root) if home else None), sorted(cargo_homes)


def _author_owned(path, home, cargo_homes):
    if home is not None and (path == home or path.startswith(home + "/")):
        return True
    for cargo in cargo_homes:
        if path.startswith(cargo + "/") and path[len(cargo) + 1:].split("/")[0] in \
                CARGO_HOME_STATE:
            return True
    return False


def _walk_outside(root, home, cargo_homes, rules=()):
    """Every regular file below `root` but the author's state and what `rules` ignore,
    refusing a link or special file anywhere else exactly as the bootstrap's walk does."""
    out, pending = [], [""]
    while pending:
        relative = pending.pop()
        with os.scandir(os.path.join(root, relative) if relative else root) as listing:
            for entry in listing:
                path = relative + "/" + entry.name if relative else entry.name
                if _author_owned(path, home, cargo_homes) or _ignored(path, rules):
                    continue
                mode = entry.stat(follow_symlinks=False).st_mode
                if stat.S_ISLNK(mode):
                    raise ContractError("the protected harness of %s is refused: %s is a "
                                        "symbolic link; a measured tree holds none" % (root, path))
                if stat.S_ISDIR(mode):
                    pending.append(path)
                elif stat.S_ISREG(mode):
                    out.append(path)
                else:
                    raise ContractError("the protected harness of %s is refused: %s is not a "
                                        "regular file or directory" % (root, path))
    return out


def ignore_rules(root):
    """The root `.gitignore`'s plain rules, for a tree outside a Git work tree (a Worker
    sandbox holds the checkout's files and no `.git`): `/name` ignores that root entry,
    `name` or `name/` any entry so named, and a pattern with `*`, `?` or `[` any basename it
    matches. Negations and nested paths are not plain rules; a tree that needs them is pinned
    from its checkout."""
    try:
        with open(os.path.join(root, ".gitignore"), encoding="utf-8") as stream:
            lines = stream.read().splitlines()
    except (FileNotFoundError, UnicodeDecodeError):
        return []
    rules = []
    for line in lines:
        rule = line.strip()
        if not rule or rule.startswith(("#", "!")):
            continue
        anchored = rule.startswith("/")
        name = rule.strip("/")
        if not name or "/" in name:
            continue
        rules.append((anchored, name))
    return rules


def _ignored(path, rules):
    parts = path.split("/")
    for anchored, name in rules:
        candidates = parts[:1] if anchored else parts
        if any(fnmatch.fnmatchcase(part, name) for part in candidates):
            return True
    return False


def checkout_digest(root, environ=None):
    """The digest of what a Snapshot of `root` captures: its tracked and unignored files (the
    whole tree but what its root `.gitignore` ignores, outside a Git work tree), without the
    author's own `HOME` and Cargo state, so a pin made inside a Worker sandbox, after a build
    there, equals one made on a developer machine."""
    return digest(root, _checkout_paths(root, environ))


def _checkout_paths(root, environ=None):
    home, cargo_homes = author_state(root, environ)
    paths = tracked_paths(root)
    if paths is None:
        rules = ignore_rules(root)
        if home is None and not cargo_homes and not rules:
            return None
        paths = _walk_outside(root, home, cargo_homes, rules)
    return [path for path in paths if not _author_owned(path, home, cargo_homes)]


def inventory_document(found, entries):
    return {"schema": INVENTORY_SCHEMA, "harness_digest": found,
            "files": [{"path": path, "size": size, "sha256": sha}
                      for path, size, sha in entries]}


def toml_basic(text):
    """`text` as one TOML basic string."""
    out = ['"']
    for char in text:
        if char == "\\":
            out.append("\\\\")
        elif char == '"':
            out.append('\\"')
        elif char == "\n":
            out.append("\\n")
        elif char == "\t":
            out.append("\\t")
        elif ord(char) < 0x20 or ord(char) == 0x7f:
            out.append("\\u%04x" % ord(char))
        else:
            out.append(char)
    out.append('"')
    return "".join(out)


def command_args(found, instance, metric):
    """The literal argument list of one staged measure."""
    return list(PYTHON_FLAGS) + [BOOTSTRAP, found, "measure", "--case", instance,
                                 "--metric", metric]


# The staged policy ---------------------------------------------------------------------------

def staged_projection(root):
    """Bind the DevRec projection to the protected paths and bytes of one capture."""
    from . import kernel_measure, suite, toml_file

    # The measured bootstrap above is standalone. Only the policy renderer opens DevRec.
    scripts = str(Path(__file__).resolve().parents[2])
    if scripts not in sys.path:
        sys.path.insert(0, scripts)
    import devrec_records
    root = Path(root)
    captured = devrec_records.capture(root)
    baseline, fragments = captured
    baseline_path = devrec_records.BASELINE.as_posix()
    fragment_prefix = devrec_records.RECORDS.as_posix() + "/"
    record_bytes = {fragment_prefix + name: body for name, body in fragments}
    if baseline is not None:
        record_bytes[baseline_path] = baseline
    found, entries = digest(root, _checkout_paths(root), record_bytes=record_bytes)
    inventoried = {path for path, _, _ in entries
                   if path == baseline_path or path.startswith(fragment_prefix)}
    require(inventoried == record_bytes.keys(),
            "DevRec record paths differ from the protected inventory: "
            + ", ".join(sorted(inventoried ^ record_bytes.keys())[:8]))
    suite_path = kernel_measure.SUITE
    with (root / suite_path).open("rb") as stream:
        suite_bytes = stream.read(toml_file.MAX_TOML_BYTES + 1)
    suite_sha = "sha256:" + hashlib.sha256(suite_bytes).hexdigest()
    require((suite_path, len(suite_bytes), suite_sha) in entries,
            "the suite bytes differ from the protected inventory: " + suite_path)
    doc = suite.load_bytes(suite_bytes, suite_path).doc
    values = devrec_records.bodies(
        devrec_records.project(root, ["performance-measure"], captured=captured),
        "performance-measure")
    require(values, "no guarded measure records")
    rows = []
    for name, value in sorted(values.items()):
        require(isinstance(value, dict) and set(value) == {"instance", "metric", "provenance"}
                and re.fullmatch(r"[a-z0-9_]+", name)
                and isinstance(value["instance"], str)
                and isinstance(value["metric"], str)
                and isinstance(value["provenance"], str)
                and value["provenance"].strip(),
                "invalid guarded measure record: " + name)
        instance, metric = value["instance"], value["metric"]
        try:
            item, case = kernel_measure.resolve_instance(doc, instance)
            unit = kernel_measure.metric_unit(doc, item, case, metric)
        except (kernel_measure.Failed, ContractError) as error:
            raise ContractError("invalid guarded measure record %s: %s" % (name, error)) from error
        rows.append((name, instance, metric, unit))
    return found, entries, rows


STAGED_REPETITIONS = 3
STAGED_WALL_MS = 1200000
STAGED_THRESHOLD = "0.1"
# Until the guard's kernel integration and tampering tests are accepted on a sealed source and
# a human installs this policy, objectives compare only the kernel's own elapsed time.
OBJECTIVE_METRIC = "elapsed_ms"
INNER_METRIC_STATUS = "pending"
INNER_METRIC_REASON = ("the selected inner metric is recorded in every Measurement but no staged "
                       "objective selects it until the guard's real kernel integration and "
                       "tampered-candidate tests are accepted on the sealed source and a reviewed "
                       "human change installs and selects it")

HEADER = """\
# Generated by `python3 scripts/performance/cli.py harness-digest --write`; never edit it by hand.
# Guarded kernel experiments (ADR-0185): append these tables to `.af/code-policy.toml` in a
# reviewed human change, as README.md describes. Each measure runs the literal isolated bootstrap
# of scripts/performance/perflab/kernel_guard.py, which verifies the protected harness of the
# measured Snapshot against the digest below before any candidate import or build, then supplies
# one judged probe-region sample per kernel repetition. `[warm]` must bind `cargo_target` (and a
# Cargo home or Cache Snapshot holding the locked dependencies): the build is offline.
# Protected harness digest: %s (%d files).
# The objectives compare the kernel's elapsed_ms. Inner metric: %s, because %s.
"""


def _arg(name, value):
    return "[[measures.%s.command.args]]\nvalue = %s\nprovenance = \"literal\"\n" % (
        name, toml_basic(value))


def render_staged(found, count, measures):
    """The staged policy's exact bytes for protected-harness digest `found`."""
    parts = [HEADER % (found, count, INNER_METRIC_STATUS, INNER_METRIC_REASON)]
    for name, instance, metric, unit in measures:
        parts.append("\n[measures.%s]\nrepetitions = %d\nwarm = true\nwall_ms = %d\n"
                     % (name, STAGED_REPETITIONS, STAGED_WALL_MS))
        parts.append("\n[measures.%s.command]\nprogram = %s\n" % (name, toml_basic(PYTHON)))
        for value in command_args(found, instance, metric):
            parts.append("\n" + _arg(name, value))
        parts.append("\n[[measures.%s.metrics]]\nkey = %s\nunit = %s\n"
                     % (name, toml_basic(metric), toml_basic(unit)))
    for name, _, _, _ in measures:
        parts.append("\n[objectives.%s_elapsed]\nmeasure = %s\nmetric = %s\ndirection = "
                     "\"lower\"\nmin_improvement_ratio = %s\nmin_repetitions = %d\n"
                     % (name, toml_basic(name), toml_basic(OBJECTIVE_METRIC),
                        toml_basic(STAGED_THRESHOLD), STAGED_REPETITIONS))
    return "".join(parts).encode("utf-8")


def staged_documents(root):
    """The harness digest, staged files and measure rows from the same capture."""
    found, entries, measures = staged_projection(root)
    inventory = inventory_document(found, entries)
    inventory.update(objective_metric=OBJECTIVE_METRIC, inner_metric=INNER_METRIC_STATUS,
                     inner_metric_reason=INNER_METRIC_REASON)
    from . import contracts
    contracts.validate_kernel_inventory(inventory, STAGED_INVENTORY)
    # One file per line, so a re-pin's review diff names exactly what changed.
    listing = json.dumps(inventory, indent=1, sort_keys=True, ensure_ascii=False) + "\n"
    return found, {STAGED_POLICY: render_staged(found, len(entries), measures),
                   STAGED_INVENTORY: listing.encode("utf-8")}, measures


def _read(path):
    try:
        with open(path, "rb") as stream:
            return stream.read()
    except FileNotFoundError:
        return None


def installed_measures(root, names=()):
    """Every guarded kernel measure table installed in `.af/`."""
    from . import toml_file
    raw = _read(os.path.join(root, ".af", "code-policy.toml"))
    if raw is None:
        return {}
    policy = toml_file.loads(raw, ".af/code-policy.toml")
    out = {}
    for name, measure in sorted(policy.get("measures", {}).items()):
        args = [arg.get("value") for arg in measure.get("command", {}).get("args", [])]
        if name in names or (len(args) > len(PYTHON_FLAGS)
                and isinstance(args[len(PYTHON_FLAGS)], str)
                and "af.perf-kernel-harness/" in args[len(PYTHON_FLAGS)]):
            out[name] = measure
    return out


def check_staged(root, *, pr_base=None, release_validation=False, release_authority=None):
    """Verify the reviewed binding and require the exact render in the checkout."""
    return check_preflight(root, pr_base=pr_base, exact=True, release_validation=release_validation,
                           release_authority=release_authority)


def _check_documents(root, found, expected, *, captured=None):
    problems = []
    for path, data in sorted(expected.items()):
        observed = _read(os.path.join(root, path)) if captured is None else captured[path]
        if observed is None:
            problems.append("%s is missing" % path)
        elif observed != data:
            problems.append("%s is not what the protected harness %s renders" % (path, found))
    return problems


def _check_installed(root, found, expected, previous=None):
    from . import toml_file

    problems = []
    staged = toml_file.loads(expected[STAGED_POLICY], STAGED_POLICY)["measures"]
    prior = toml_file.loads(previous, STAGED_POLICY)["measures"] if previous else {}
    installed = installed_measures(root, staged.keys() | prior.keys())
    for name, measure in installed.items():
        if staged.get(name) != measure:
            problems.append(".af/code-policy.toml measure %s differs from the staged measure "
                            "with digest %s; a reviewed human re-pin installs it again" % (
                                name, found))
    return problems


def write_staged(root, output=None):
    found, expected, _ = staged_documents(root)
    _write_documents(output or root, expected)
    return found


def _write_documents(root, expected):
    for path, data in sorted(expected.items()):
        target = Path(root) / path
        target.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".harness-", dir=target.parent) as temporary:
            staged = Path(temporary) / target.name
            staged.write_bytes(data)
            staged.replace(target)


def _sha(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def _release_file(root, path):
    try:
        RULES["listed_files"](root, [path])
    except (RULES["Refused"], OSError) as error:
        raise ContractError("invalid release artifact %s: %s" % (path, error)) from error
    with open(root / path, "rb") as stream:
        data = stream.read(8 * 1024 * 1024 + 1)
    require(len(data) <= 8 * 1024 * 1024, "release artifact exceeds byte limit: " + path)
    return data


def _release_identity(contract):
    identity = json.loads(contract)
    fields = {"schema", "source", "version", "capabilities"}
    schema = "af.dev-release-contract/2"
    if isinstance(identity, dict) and identity.get("schema") == "af.dev-release-contract/1":
        require(_sha(contract) == DEVREC_ADOPTION_CONTRACT,
                "initial harness binding requires the exact DevRec migration base and contract")
        fields.update(("contract", "receipt"))
        schema = "af.dev-release-contract/1"
    require(isinstance(identity, dict) and set(identity) == fields and identity["schema"] == schema
        and all(isinstance(identity[key], str) and re.fullmatch(pattern, identity[key])
                for key, pattern in (("source", "[0-9a-f]{40}"),
                                     ("version", r"[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?"),
                                     ("capabilities", "sha256:[0-9a-f]{64}"))),
        "invalid release contract identity")
    require(identity["version"] != DEVREC_ADOPTION_VERSION or _sha(contract) == DEVREC_ADOPTION_CONTRACT,
            "initial harness binding requires the exact DevRec migration base and contract")
    return identity


def _binding_bytes(contract, documents, integration=None):
    binding = {"schema": "af.perf-kernel-release-binding/2",
               "release_contract": _sha(contract),
               "integration": integration,
               "artifacts": {path: _sha(documents[path]) for path in STAGED_FILES}}
    return (json.dumps(binding, indent=2, sort_keys=True) + "\n").encode()


def _verify_binding(contract, files):
    identity = _release_identity(contract)
    binding = json.loads(files[RELEASE_BINDING])
    require(isinstance(binding, dict) and binding.get("schema") == "af.perf-kernel-release-binding/2"
            and "integration" in binding, "invalid release harness binding")
    integration = binding["integration"]
    if integration is not None or identity["version"] == DEVREC_ADOPTION_VERSION:
        require(_sha(contract) == DEVREC_ADOPTION_CONTRACT
                and isinstance(integration, dict)
                and integration.get("base") == DEVREC_ADOPTION_BASE,
                "initial harness binding requires the exact DevRec migration base and contract")
    if integration is not None:
        require(isinstance(integration, dict) and set(integration) == {"base", "protected_digest"}
                and isinstance(integration["protected_digest"], str)
                and re.fullmatch("sha256:[0-9a-f]{64}", integration["protected_digest"]),
                "invalid integration harness identity")
    require(files[RELEASE_BINDING] == _binding_bytes(contract, files, integration),
            "tracked release harness artifacts differ from the reviewed release binding")
    if integration is not None:
        inventory = json.loads(files[STAGED_INVENTORY])
        require(isinstance(inventory, dict)
                and integration["protected_digest"] == inventory.get("harness_digest"),
                "integration harness digest differs from the bound inventory")
    return identity, integration


def _manifest_version(data):
    from . import toml_file
    return toml_file.loads(data, "Cargo.toml")["workspace"]["package"]["version"]


def _git(root, *args, git_dir=None):
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_NO_LAZY_FETCH="1")
    location = ["--git-dir", git_dir] if git_dir is not None else ["-C", root]
    result = subprocess.run(["git", "--no-replace-objects", *location, *args],
                            capture_output=True, timeout=60, env=env)
    require(result.returncode == 0,
            "release harness Git check failed: " + result.stderr.decode("utf-8", "replace").strip())
    return result.stdout


def _parents(root, commit, *, git_dir=None):
    # Read commit headers so the parent identity is available in a shallow store.
    headers = _git(root, "cat-file", "commit", commit, git_dir=git_dir).split(b"\n\n", 1)[0]
    return [line[7:].decode() for line in headers.splitlines() if line.startswith(b"parent ")]


def _first_parent(root, commit, *, git_dir=None):
    return next(iter(_parents(root, commit, git_dir=git_dir)), None)


def _git_paths(root, *args, git_dir=None):
    return {os.fsdecode(path) for path in _git(root, *args, git_dir=git_dir).split(b"\0") if path}


def _diff_paths(root, *args, git_dir=None):
    # List both sides of a rename as a deletion and addition, preserving mode-only changes.
    return _git_paths(root, "diff", "--no-renames", "--ignore-submodules=none",
                      "--name-only", "-z", *args, "--", git_dir=git_dir)


def _local_paths(root, commit):
    # Check the index and working tree separately, even when their changes cancel out.
    return (_diff_paths(root, "--cached", commit) | _diff_paths(root)
            | _git_paths(root, "ls-files", "-z", "--others", "--exclude-standard"))


HARNESS_RELEASE_PATH_ERROR = "release harness re-pin includes changes outside release metadata"


def _check_release_paths(paths, *, diagnostic=HARNESS_RELEASE_PATH_ERROR):
    require(all(path in RELEASE_METADATA or path.startswith("changelog.d/") for path in paths),
            diagnostic)


def _check_committed_release_paths(root, source, commit, *, git_dir=None,
                                   diagnostic=HARNESS_RELEASE_PATH_ERROR):
    _check_release_paths(_diff_paths(root, source, commit, git_dir=git_dir), diagnostic=diagnostic)


def check_tag_source(root, head, version):
    """Check the exact source and permissible committed changes before resolving a release tag."""
    contract = _release_file(root, RELEASE_CONTRACT)
    require(contract == _git(root, "show", head + ":" + RELEASE_CONTRACT),
            "release contract differs from the reviewed checkout")
    identity = _release_identity(contract)
    require(identity["version"] != DEVREC_ADOPTION_VERSION,
            "exact release validation requires a prepared release bound to its exact source")
    source = identity["source"]
    require(identity["version"] == version and _first_parent(root, head) == source,
            "release source differs from the approved first parent; prepare a new reviewed plan")
    _check_committed_release_paths(
        root, source, head, diagnostic="release candidate changed paths outside approved metadata")


def _check_offline_release(root, release_authority, artifacts, source):
    git_dir, commit = release_authority
    git_dir = Path(git_dir).resolve(strict=True)
    require(git_dir.is_dir() and git_dir != root and root not in git_dir.parents,
            "release authority requires a Git object store outside the checked tree")
    require(re.fullmatch("[0-9a-f]{40}", commit),
            "release authority requires the exact reviewed prepared release commit")
    resolved = _git(root, "rev-parse", "--verify", commit + "^{commit}", git_dir=git_dir)
    require(resolved.decode().strip() == commit,
            "release authority requires the exact reviewed prepared release commit")
    require(all(_git(root, "cat-file", "blob", commit + ":" + path, git_dir=git_dir) == data
                for path, data in artifacts.items()),
            "release artifacts differ from the trusted prepared release commit")
    require(_first_parent(root, commit, git_dir=git_dir) == source,
            "release source differs from the trusted prepared release commit's parent")
    return git_dir


def _check_release_capabilities(root, identity):
    from . import telemetry_lab

    script = Path(__file__).resolve().parents[2] / "release-contract.py"
    found = telemetry_lab.script_module(str(script)).capabilities(root)
    require(identity["capabilities"] == found,
            "release contract capabilities differ from exact committed fixtures")


def _check_pr_binding(root, base, head, contract, files, integration):
    require(re.fullmatch("[0-9a-f]{40}", base)
            and _git(root, "rev-parse", head + "^1").decode().strip() == base,
            "release harness requires the exact PR merge base")
    _git(root, "rev-parse", "--verify", head + "^2")
    has_pin = _git(root, "ls-tree", base, "--", RELEASE_BINDING)
    if base == DEVREC_ADOPTION_BASE:
        # The one-time adoption is an integration projection of this migration. The
        # published release's artifacts retain their own identity at the published tag.
        require(not has_pin and integration is not None
                and _git(root, "rev-parse", base + "^{tree}").decode().strip() == DEVREC_ADOPTION_TREE
                and _git(root, "rev-parse", base + ":" + RELEASE_CONTRACT).decode().strip()
                == DEVREC_ADOPTION_BLOB
                and _git(root, "show", base + ":" + RELEASE_CONTRACT) == contract,
                "initial harness binding requires the exact DevRec migration base and contract")
        previous_manifest = _git(root, "show", base + ":Cargo.toml")
        require(_release_identity(contract)["version"] == _manifest_version(previous_manifest),
                "initial harness binding must preserve the reviewed workspace version")
        return "adoption PR"
    require(has_pin,
            "initial harness binding requires the exact DevRec migration base and contract")
    previous = _git(root, "show", base + ":" + RELEASE_CONTRACT)
    previous_files = {path: _git(root, "show", base + ":" + path) for path in RELEASE_FILES}
    old, _ = _verify_binding(previous, previous_files)
    if contract == previous:
        require(files == previous_files, "feature changes must carry the reviewed release harness unchanged")
        return "development"
    new = _release_identity(contract)
    require(integration is None and new["version"] != old["version"] and new["source"] == base,
            "release harness re-pin requires a new version bound to the exact PR base")
    return "release PR"


def _check_selected_git_release(root, head, commit, source, pr_base, contract, files, integration):
    parents = _parents(root, head)
    if pr_base is None and head == commit and parents == [source]:
        return
    require(parents == [source, commit],
            "Git checkout does not identify the trusted prepared release commit")
    require(_git(root, "rev-parse", head + "^{tree}")
            == _git(root, "rev-parse", commit + "^{tree}"),
            "Git checkout tree differs from the trusted prepared release commit")
    if pr_base is None:
        require(_check_pr_binding(root, source, head, contract, files, integration) == "release PR",
                "Git checkout requires an authorized release merge")


def check_preflight(root, *, pr_base=None, exact=False, development=False, release_validation=False,
                    release_authority=None):
    """Verify reviewed release artifacts, then check a scratch projection of current inputs."""
    root = Path(root).resolve()
    contract = _release_file(root, RELEASE_CONTRACT)
    files = {path: _release_file(root, path) for path in RELEASE_FILES}
    identity, integration = _verify_binding(contract, files)
    require(identity["version"] == _manifest_version(_release_file(root, "Cargo.toml")),
            "tracked release harness is pinned to the wrong workspace version")
    artifacts = {RELEASE_CONTRACT: contract, **files}
    selected_release = release_authority is not None and any(release_authority)
    require(not development or not (exact or release_validation or selected_release),
            "development preflight cannot perform exact release validation")
    if selected_release:
        require(all(release_authority),
                "release selection requires both AF_HARNESS_RELEASE_GIT_DIR and AF_HARNESS_RELEASE_COMMIT")
        require(integration is None,
                "a prepared release selection is incompatible with the DevRec integration binding")
        authority_dir = _check_offline_release(root, release_authority, artifacts, identity["source"])

    git_checkout = tracked_paths(root) is not None
    if not git_checkout:
        require(pr_base is None, "release harness PR base requires a Git checkout")
        require(development or integration is not None or selected_release,
                "sealed release requires AF_HARNESS_RELEASE_GIT_DIR and AF_HARNESS_RELEASE_COMMIT "
                "from the trusted caller's reviewed prepared release")
        if development:
            state = "development"
        else:
            state = "sealed adoption" if integration is not None else "sealed release"
    else:
        head = _git(root, "rev-parse", "--verify", "HEAD").decode().strip()
        if pr_base is not None:
            state = _check_pr_binding(root, pr_base, head, contract, files, integration)
        elif integration is not None:
            state = "adoption"
        elif _first_parent(root, head) == identity["source"]:
            # Both the prepared commit and its integrated release have the captured
            # source as first parent, including after a squash merge.
            state = "prepared or integrated release"
        else:
            state = "development"
        require(all(_git(root, "show", head + ":" + path) == data
                    for path, data in artifacts.items()),
                "release artifacts differ from the reviewed checkout")

    release_boundary = state in {"prepared or integrated release", "release PR", "sealed release"}
    require(not development or not release_boundary,
            "development preflight cannot perform exact release validation")
    if release_validation or selected_release:
        require(release_boundary,
                "exact release validation requires a prepared release bound to its exact source; "
                "observed " + state)
    if selected_release and git_checkout:
        _check_selected_git_release(root, head, release_authority[1], identity["source"], pr_base,
                                    contract, files, integration)
    if release_boundary:
        source = identity["source"]
        if selected_release:
            _check_committed_release_paths(root, source, release_authority[1], git_dir=authority_dir)
        if git_checkout:
            _check_committed_release_paths(root, source, head)
            _check_release_paths(_local_paths(root, head))
        _check_release_capabilities(root, identity)
    found, expected, _ = staged_documents(root)
    problems = _check_installed(root, found, expected, files[STAGED_POLICY])
    if exact or release_boundary or state in {"adoption PR", "sealed adoption"}:
        if integration is not None and integration["protected_digest"] != found:
            problems.append("integration harness digest differs from the current protected source")
        return found, problems + _check_documents(root, found, expected, captured=files)
    scratch = Path(tempfile.gettempdir()).resolve()
    require(scratch != root and root not in scratch.parents,
            "release harness preflight scratch must be outside the checkout")
    with tempfile.TemporaryDirectory(prefix="af-harness-preflight-", dir=scratch) as temporary:
        _write_documents(temporary, expected)
        return found, problems + _check_documents(temporary, found, expected)


def prepare_release(root, source):
    """Re-pin only after the release controller prepares the exact source and new version."""
    root = Path(root).resolve()
    require(re.fullmatch("[0-9a-f]{40}", source)
            and _git(root, "rev-parse", "HEAD").decode().strip() == source,
            "harness preparation requires the exact checked-out release source")
    previous = _git(root, "show", source + ":" + RELEASE_CONTRACT)
    previous_files = {path: _git(root, "show", source + ":" + path) for path in RELEASE_FILES}
    old, _ = _verify_binding(previous, previous_files)
    contract = _release_file(root, RELEASE_CONTRACT)
    new = _release_identity(contract)
    original = _git(root, "show", source + ":Cargo.toml")
    current = _release_file(root, "Cargo.toml")
    require(old["version"] == _manifest_version(original)
            and new["source"] == source and new["version"] == _manifest_version(current)
            and new["version"] != old["version"],
            "harness preparation requires a new version bound to the exact release source")
    manifest = re.sub(rb'^version = "[^"]+"', b'version = "' + new["version"].encode() + b'"',
                      original, count=1, flags=re.M)
    require(manifest == current,
            "harness preparation permits only the release version change in Cargo.toml")
    changed = _local_paths(root, source)
    metadata = {"Cargo.toml", "Cargo.lock", *RELEASE_FILES}
    require(all(not RULES["protected"](path) or path in metadata for path in changed),
            "protected harness inputs differ from the exact release source")
    _check_release_paths(changed)
    _check_release_capabilities(root, new)
    observed = {path: _release_file(root, path) for path in RELEASE_FILES}
    found, expected, _ = staged_documents(root)
    problems = _check_installed(root, found, expected, previous_files[STAGED_POLICY])
    require(not problems, "\n".join(problems))
    expected[RELEASE_BINDING] = _binding_bytes(contract, expected)
    _verify_binding(contract, expected)
    if observed != expected:
        require(observed == previous_files,
                "tracked release harness was tampered with or partially replaced")
        _write_documents(root, expected)
    require(not _check_documents(root, found, expected), "prepared release harness differs on disk")
    return found
