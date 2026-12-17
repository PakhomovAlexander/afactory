#!/usr/bin/env python3
"""This repository's own `.af/af.lock` pins the newest af release (ADR-0138).

    scripts/af-pin.py --check                   fail when the pin is not the newest release in
                                                CHANGELOG.md (or the one before it, while that
                                                release is in flight), or lacks the digest of a
                                                released target (run by `make check`)
    scripts/af-pin.py --check --no-build        reuse release metadata and byte-identical DevRec
                                                inputs from the reviewed AF_PIN_TARGET_BASE commit
                                                for an unchanged release pin
    scripts/af-pin.py --check-next VERSION [--from RC]
                                                check the prospective release before planning
                                                and require the RC pin when promoting
    scripts/af-pin.py --only-pin-moved REV VER  fail unless .af/af.lock differs from REV only in
                                                its [af] tables and now pins VER, with every
                                                target's digest (run by scripts/pin-release.sh)

The release pull request cannot pin its own version: the lock binds archive digests copied from
the signed SHA256SUMS, which exist only once the release is published. The release workflow pins
it through a CI-reviewed PR after publishing (scripts/pin-release.sh --pr); until a human
merges that PR the previous release is accepted. Publication alone does not move the pin.

A release that was tagged but never published (its workflow failed after the tag) keeps its
section, marked `[YANKED]` after the date as Keep a Changelog does; it has no signed digests to
pin, so the check skips it and the next release is judged against the one before it.
"""
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

LOCK = Path(".af/af.lock")
CHANGELOG = Path("CHANGELOG.md")
RELEASE_KEY = Path("crates/af/keys/release.pub")
EVIDENCE = Path(".af/release-checksums")
CHECKSUM_FILES = ("SHA256SUMS", "SHA256SUMS.minisig")
CHECKSUM_LIMIT = 64 * 1024
# Use the same vendored grammar for value skipping and full-document validation.
# No host TOML package (or installed af binary) participates in pin authority.
sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent / "performance"))
from perflab._vendor import tomli
from perflab._vendor.tomli import _parser as grammar
sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_policy

PIN_TABLES = {("af",), ("af", "digests")}
FIX = "fix: prepare a separate reviewed published-release pin PR with scripts/pin-release.sh VERSION; merge it after CI before planning the next release"


def table_spans(text):
    """Validated table spans in original text offsets, including header indentation.

    Skip entire TOML values, never interpreting header-like text inside strings or
    arrays. The vendored parser normalizes CRLF; map only statement line starts back
    to the original text so the caller can retain every non-pin byte.
    """
    tomli.loads(text)
    src = text.replace("\r\n", "\n")
    line_offsets = {}
    original = normalized = 0
    for line in text.split("\n"):
        line_offsets[normalized] = original
        original += len(line) + 1
        normalized += len(line.removesuffix("\r")) + 1
    headers = [((), 0)]
    pos = 0
    while pos < len(src):
        line_start = pos
        pos = grammar.skip_chars(src, pos, grammar.TOML_WS)
        if pos == len(src):
            break
        char = src[pos]
        if char == "\n":
            pos += 1
            continue
        if char == "[":
            array = src.startswith("[[", pos)
            pos = grammar.skip_chars(src, pos + (2 if array else 1), grammar.TOML_WS)
            pos, name = grammar.parse_key(src, pos)
            if array and name in PIN_TABLES:
                raise ValueError("array pin table refused")
            headers.append((name, line_offsets[line_start]))
            pos += 2 if array else 1
        elif char in grammar.KEY_INITIAL_CHARS:
            pos, _, _ = grammar.parse_key_value_pair(src, pos, float, nest_lvl=0)
        pos = grammar.skip_chars(src, pos, grammar.TOML_WS)
        pos = grammar.skip_comment(src, pos)
        if pos < len(src) and src[pos] != "\n":
            raise ValueError("unsafe TOML statement boundary")
        pos += 1
    return [(name, start, headers[index + 1][1] if index + 1 < len(headers) else len(text))
            for index, (name, start) in enumerate(headers)]


def non_pin_content(text):
    """Keep section order, exact non-pin text, and markers for the two editable spans."""
    return [(name, "" if name in PIN_TABLES else text[start:end])
            for name, start, end in table_spans(text)]


def validate_pin_edit(before, after, version, digests):
    """Shared semantic and byte invariants for preparation and the standalone guard."""
    old = tomli.loads(before)
    new = tomli.loads(after)
    if new.get("af") != {"version": version, "digests": digests}:
        raise ValueError("prepared pin differs from signed release")
    if ({key: value for key, value in old.items() if key != "af"}
            != {key: value for key, value in new.items() if key != "af"}
            or non_pin_content(before) != non_pin_content(after)):
        raise ValueError("prepared lock changed non-pin content")
    # Unknown af fields cannot be silently discarded even within a pin table.
    if set(old.get("af", {})) != {"version", "digests"}:
        raise ValueError("unsupported af pin shape")


def pin(text):
    """The pinned af version and its digest per target, using actual TOML values."""
    af = tomli.loads(text).get("af", {})
    digests = af.get("digests", {})
    return af.get("version"), {
        target: (value.removeprefix("sha256:")
                 if isinstance(value, str) and re.fullmatch(r"sha256:[0-9a-f]{64}", value)
                 else None)
        for target, value in digests.items()
    }


def evidence_path(version):
    if not isinstance(version, str) or not re.fullmatch(release_policy.RELEASE_VERSION, version):
        raise ValueError("invalid pinned release version")
    return EVIDENCE / f"v{version}"


def read_evidence(root, version):
    directory = root / evidence_path(version)
    if any(path.is_symlink() for path in (directory.parent.parent, directory.parent, directory)):
        raise ValueError("symlink in release checksum evidence path")
    if not directory.is_dir() or {path.name for path in directory.iterdir()} != set(CHECKSUM_FILES):
        raise ValueError(f"missing or unexpected signed release checksum evidence for {version}")
    return tuple(read_release_file(directory / name) for name in CHECKSUM_FILES)


def read_release_file(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected regular release evidence file: {path}")
    with path.open("rb") as stream:
        body = stream.read(CHECKSUM_LIMIT + 1)
    if len(body) > CHECKSUM_LIMIT:
        raise ValueError(f"release evidence exceeds byte budget: {path}")
    return body


def release_key(root):
    path = root
    for component in RELEASE_KEY.parts:
        path /= component
        if path.is_symlink():
            raise ValueError("symlink in release verification key path")
    return read_release_file(path)


def minisign_ed25519_flags(binary="minisign"):
    """Minisign 2.x defaults to SLH-DSA (.minisig2) and requires -E for Ed25519 keygen (-G)."""
    result = subprocess.run([binary, "-v"], capture_output=True, text=True, timeout=10)
    match = re.search(r"minisign\s+(\d+)\.", (result.stdout + result.stderr).strip())
    return ["-E"] if match and int(match.group(1)) >= 2 else []


def signed_checksums(version, archives, evidence, key):
    """Verify the original publication bytes, then admit only this tag's complete inventory."""
    checksums, signature = evidence
    with tempfile.TemporaryDirectory(prefix="af-pin-verify-") as temporary:
        directory = Path(temporary)
        for name, body in zip((*CHECKSUM_FILES, "release.pub"), (*evidence, key)):
            (directory / name).write_bytes(body)
        result = subprocess.run(
            ["minisign", "-V", "-q", "-m", CHECKSUM_FILES[0],
             "-x", CHECKSUM_FILES[1], "-p", "release.pub"],
            cwd=directory, capture_output=True, timeout=30)
    if result.returncode:
        raise ValueError("release checksum signature does not verify against the release key")
    lines = signature.decode("ascii").splitlines()
    if len(lines) != 4 or lines[2] != f"trusted comment: af v{version}":
        raise ValueError("signed release version comment differs")
    sums = {}
    for line in checksums.decode("ascii").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  (?:\./)?([A-Za-z0-9_.-]+)", line)
        if not match or match[2] in sums:
            raise ValueError("malformed or duplicate signed checksum")
        sums[match[2]] = match[1]
    if set(sums) - {"release-provenance.json"} != set(archives):
        raise ValueError("signed complete target inventory differs")
    return sums


def release_archives(version, targets):
    return {f"af-v{version}-{target}.tar.gz": target for target in targets}


def check_evidence_changes(root, base, version, unchanged):
    """Release evidence is append-only, and only the newly selected release can add files."""
    changed = set(release_policy.reviewed_git(
        root, "diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", base, "--", EVIDENCE
    ).split(b"\0")[:-1])
    changed.update(release_policy.reviewed_git(
        root, "ls-files", "--others", "-z", "--", EVIDENCE
    ).split(b"\0")[:-1])
    permitted = set()
    if not unchanged and version not in release_policy.PUBLISHED_DIGESTS:
        directory = evidence_path(version)
        if release_policy.reviewed_git(root, "ls-tree", "-r", base, "--", directory):
            raise ValueError("new pin evidence already exists at the reviewed PR base")
        permitted = {os.fsencode(directory / name) for name in CHECKSUM_FILES}
    if changed != permitted:
        raise ValueError("release evidence may only be added by the corresponding pin refresh")


def digest_problems(version, digests, sections, *, root, base="", unchanged=False, no_build=False):
    required = release_policy.release_targets(sections, version)
    missing = [target for target in required if not digests.get(target)]
    if missing:
        return [f"{LOCK} has no digest for {', '.join(missing)}"]
    if set(digests) != set(required):
        return [f"{LOCK} has digests outside the published target inventory for {version}"]
    known = release_policy.PUBLISHED_DIGESTS.get(version)
    if known is None:
        evidence = read_evidence(root, version)
        key = release_key(root)
        if base and key != release_policy.reviewed_git(root, "show", f"{base}:{RELEASE_KEY}"):
            raise ValueError("release verification key differs from the reviewed PR base")
        if not no_build:
            archives = release_archives(version, required)
            sums = signed_checksums(version, archives, evidence, key)
            known = {target: sums[name] for name, target in archives.items()}
        if unchanged:
            # Cold validation reuses the reviewed authentication of these exact bytes.
            for name, body in zip(CHECKSUM_FILES, evidence):
                path = evidence_path(version) / name
                if body != release_policy.reviewed_git(root, "show", f"{base}:{path}"):
                    raise ValueError("signed release checksum evidence differs from the reviewed PR base")
    if known is not None and digests != known:
        return [f"{LOCK} differs from the published digests for {version}"]
    return []


def check(next_version=None, previous=None, *, no_build=False):
    root = Path.cwd()
    base = os.environ.get('AF_PIN_TARGET_BASE', '')
    projected = release_policy.reviewed_pin_projection(root, base) if no_build else None
    # Always admit and validate the proposed release policy independently of the current pin.
    matrix = release_policy.build_matrix(root, projected=projected)
    sections = release_policy.release_sections(CHANGELOG.read_text())
    lock_text = LOCK.read_bytes().decode()
    version, digests = pin(lock_text)
    pin_sections = sections
    unchanged = False
    if base:
        release_policy.require_base_sha(base)
        base_sections = release_policy.release_sections(
            release_policy.reviewed_git(root, 'show', f'{base}:{CHANGELOG}').decode())
        release_policy.verify_release_history(base_sections, sections)
        if no_build:
            pin_sections = base_sections
        base_lock = release_policy.reviewed_git(root, 'show', f'{base}:{LOCK}').decode()
        base_version, base_digests = pin(base_lock)
        unchanged = version == base_version
        if not unchanged and version not in base_sections:
            raise ValueError('the pin must select a release already recorded at the reviewed PR base')
        if no_build and not unchanged:
            raise ValueError('a changed release pin requires ordinary signed validation')
        if not unchanged and version != next(
                (item for item, (yanked, _) in base_sections.items() if not yanked), None):
            raise ValueError('a pin refresh must select the newest non-yanked release at the reviewed PR base')
        selected = sorted(row['target'] for row in matrix['include'])
        for candidate in sorted(sections.keys() - base_sections.keys()):
            release_policy.verify_release_targets(sections, candidate, selected)
    recent = (([next_version] if next_version else []) +
              [item for item, (yanked, _) in sections.items() if not yanked])[:2]
    if not recent:
        print(f"{CHANGELOG} has no release section", file=sys.stderr)
        return 1
    problems = []
    if previous is not None:
        if recent[1:2] != [previous]:
            problems.append(f"{CHANGELOG} must list {previous} as the newest non-yanked release")
        if version != previous:
            problems.append(f"{LOCK} must pin {previous} before promoting it")
    elif version not in recent:
        allowed = recent[0] + (f" (or {recent[1]} while {recent[0]} awaits its pin PR merge)" if len(recent) > 1 else "")
        problems.append(f"{LOCK} pins af {version}; it must pin the newest release, {allowed}")
    if not problems:
        problems += digest_problems(version, digests, pin_sections, root=root, base=base,
                                    unchanged=unchanged, no_build=no_build)
        if unchanged and digests != base_digests and not problems:
            problems.append(f"{LOCK} changed published digests without moving the release version")
        if base and not problems:
            if not unchanged:
                validate_pin_edit(base_lock, lock_text, version,
                                  {target: "sha256:" + digest for target, digest in digests.items()})
            check_evidence_changes(root, base, version, unchanged)
    if problems:
        for problem in problems:
            print(problem, file=sys.stderr)
        print(FIX, file=sys.stderr)
        return 1
    note = "" if version == recent[0] else f"; {recent[0]} awaits its pin PR merge after publication"
    print(f"{LOCK} pins af {version}{note}")
    return 0


def only_pin_moved(rev, version):
    root = Path.cwd()
    base = release_policy.reviewed_git(
        root, "rev-parse", "--verify", "--end-of-options", f"{rev}^{{commit}}"
    ).decode().strip()
    release_policy.require_base_sha(base)
    before = release_policy.reviewed_git(root, "show", f"{base}:{LOCK}").decode()
    after = LOCK.read_bytes().decode("utf-8")

    problems = []
    pinned, digests = pin(after)
    try:
        validate_pin_edit(before, after, version,
                          {target: 'sha256:' + digest for target, digest in digests.items() if digest})
    except ValueError:
        problems.append(f"the refresh changed {LOCK} beyond its [af] tables or has an invalid pin; review that in a pull request")
    if pinned != version:
        problems.append(f"{LOCK} pins af {pinned} after the refresh, not {version}")
    if not problems:
        sections = release_policy.release_sections(CHANGELOG.read_text())
        unchanged = pin(before)[0] == version
        problems += digest_problems(version, digests, sections, root=root, base=base, unchanged=unchanged)
        if not problems:
            check_evidence_changes(root, base, version, unchanged)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


def main(argv):
    if argv == ["--check"]:
        return check()
    if argv == ["--check", "--no-build"]:
        try:
            return check(no_build=True)
        except (OSError, ValueError, TypeError, KeyError, AttributeError,
                subprocess.SubprocessError) as error:
            print(f"af-pin: {error}. Use ordinary validation for pin or DevRec changes.", file=sys.stderr)
            return 1
    base = r"[0-9]+\.[0-9]+\.[0-9]+"
    rc = r"-rc\.[1-9][0-9]*"
    if argv[:1] == ["--check-next"]:
        if len(argv) == 2 and re.fullmatch(base + "(?:" + rc + ")?", argv[1]):
            return check(argv[1])
        if (len(argv) == 4 and argv[2] == "--from" and re.fullmatch(base, argv[1])
                and re.fullmatch(re.escape(argv[1]) + rc, argv[3])):
            return check(argv[1], argv[3])
    if len(argv) == 3 and argv[0] == "--only-pin-moved":
        return only_pin_moved(argv[1], argv[2])
    if len(argv) == 2 and argv[0] == "--evidence-path":
        path = evidence_path(argv[1])
        if argv[1] not in release_policy.PUBLISHED_DIGESTS:
            print(path)
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError) as error:
        print(f"af-pin: {error}; {FIX}", file=sys.stderr)
        sys.exit(1)
