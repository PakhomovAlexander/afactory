#!/usr/bin/env python3
"""This repository's own `.af/af.lock` pins the newest af release (ADR-0138).

    scripts/af-pin.py --check                   fail when the pin is not the newest release in
                                                CHANGELOG.md (or the one before it, while that
                                                release is in flight), or lacks the digest of a
                                                released target (run by `make check`)
    scripts/af-pin.py --check --no-build        reuse release metadata and byte-identical DevRec
                                                inputs from the reviewed AF_PIN_TARGET_BASE commit
                                                for an unchanged release pin
    scripts/af-pin.py --check --pin-fast-path [--published-repo OWNER/REPO]
                                                validate a proven pin-only change without Rust
                                                builds, including mandatory signed checksum and
                                                published GitHub Release asset reconciliation
    scripts/af-pin.py --check --reconcile-published [--published-repo OWNER/REPO]
                                                ordinary validation plus mandatory published-release
                                                asset reconciliation on every changed pin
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

Whenever a pull request or merge group changes the release pin, published-release asset
reconciliation against the GitHub Release is an unconditional invariant (independent of
`AF_ENABLE_PIN_FAST_PATH`, which controls only whether extra workspace build steps are skipped
for proven pin-only diffs).

A release that was tagged but never published (its workflow failed after the tag) keeps its
section, marked `[YANKED]` after the date as Keep a Changelog does; it has no signed digests to
pin, so the check skips it and the next release is judged against the one before it.
"""
import hashlib
import json
import os
import re
import selectors
import subprocess
import sys
import tempfile
import time
from pathlib import Path

LOCK = Path(".af/af.lock")
CHANGELOG = Path("CHANGELOG.md")
RELEASE_KEY = Path("crates/af/keys/release.pub")
EVIDENCE = Path(".af/release-checksums")
CHECKSUM_FILES = ("SHA256SUMS", "SHA256SUMS.minisig")
CHECKSUM_LIMIT = 64 * 1024
PUBLISHED_API_LIMIT = 128 * 1024
PUBLISHED_API_TIMEOUT = 60
GITHUB_REPO_RE = re.compile(r"^[A-Za-z0-9-]+/[A-Za-z0-9_.-]+$")
TRUSTED_CLASSIFIER_PATHS = (
    "scripts/af-pin.py",
    "scripts/pin-classify.py",
    "scripts/publish-gate-verdict.py",
    "scripts/release_policy.py",
    "scripts/devrec_records.py",
    "scripts/performance/perflab/__init__.py",
    "scripts/performance/perflab/_vendor",
    "scripts/vendor/devrec",
    ".github/workflows/ci.yml",
    ".github/workflows/validate.yml",
    ".github/workflows/pin-gate.yml",
    ".github/workflows/gate-verdict.yml",
    ".github/workflows/pr-report.yml",
)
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


def env_flag(name, default=False):
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    lowered = raw.strip().lower()
    if lowered in ("1", "true", "yes", "on"):
        return True
    if lowered in ("0", "false", "no", "off"):
        return False
    raise ValueError(f"invalid boolean environment value for {name}: {raw!r}")


def version_order(version):
    if not isinstance(version, str):
        raise ValueError("invalid pinned release version")
    match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:-rc\.([1-9]\d*))?", version)
    if not match:
        raise ValueError(f"invalid pinned release version: {version!r}")
    major, minor, patch, rc = match.groups()
    return (int(major), int(minor), int(patch), rc is None, int(rc or 0))


def _bounded_gh_command(argv, *, cwd=None, limit=PUBLISHED_API_LIMIT, timeout=PUBLISHED_API_TIMEOUT):
    """Bound transport time/output and discard potentially credential-bearing diagnostics."""
    env = {**os.environ, "GH_HOST": "github.com"}
    with subprocess.Popen(
        argv,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
    ) as process:
        try:
            data = bytearray()
            deadline = time.monotonic() + timeout
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                while True:
                    seconds = deadline - time.monotonic()
                    if seconds <= 0 or not selector.select(seconds):
                        raise ValueError("published release API command timed out")
                    chunk = os.read(process.stdout.fileno(), min(8192, limit + 1 - len(data)))
                    if not chunk:
                        break
                    data.extend(chunk)
                    if len(data) > limit:
                        raise ValueError("published release API response exceeds byte budget")
            if process.wait(timeout=max(0.01, deadline - time.monotonic())):
                raise ValueError("published release API command failed")
            return bytes(data)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()


def reconcile_published_release(
    repo,
    version,
    required_targets,
    digests,
    evidence,
    key,
    *,
    cwd=None,
    gh_runner=None,
):
    """Unconditionally verify a changed pin against the actual published GitHub Release."""
    if not isinstance(repo, str) or not GITHUB_REPO_RE.fullmatch(repo):
        raise ValueError("published-release reconciliation requires a valid GitHub OWNER/REPO")
    if not isinstance(version, str) or not re.fullmatch(release_policy.RELEASE_VERSION, version):
        raise ValueError("invalid pinned release version")
    runner = gh_runner or (lambda argv, limit=PUBLISHED_API_LIMIT: _bounded_gh_command(argv, cwd=cwd, limit=limit))
    tag = f"v{version}"
    archives = release_archives(version, required_targets)
    try:
        raw_release = runner(["gh", "api", f"repos/{repo}/releases/tags/{tag}"], PUBLISHED_API_LIMIT)
        release = json.loads(raw_release.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError("published release metadata is not valid JSON") from error
    if not isinstance(release, dict):
        raise ValueError("published release metadata must be a JSON object")
    expected_url = f"https://github.com/{repo}/releases/tag/{tag}"
    if (
        release.get("tag_name") != tag
        or release.get("draft") is not False
        or release.get("html_url") != expected_url
    ):
        raise ValueError(f"published release repository, tag, or draft state differs for {tag}")
    assets = release.get("assets")
    if not isinstance(assets, list):
        raise ValueError("published release assets must be a list")
    names = []
    asset_ids = set()
    by_name = {}
    for asset in assets:
        if not isinstance(asset, dict):
            raise ValueError("published release asset entry is malformed")
        name = asset.get("name")
        asset_id = asset.get("id")
        if not isinstance(name, str) or type(asset_id) is not int or asset_id <= 0:
            raise ValueError("published release asset name or id is invalid")
        if name in by_name or asset_id in asset_ids:
            raise ValueError("published release asset inventory has duplicate name or id")
        names.append(name)
        asset_ids.add(asset_id)
        by_name[name] = asset_id
    expected = set(archives)
    if "release-provenance.json" in by_name:
        expected.add("release-provenance.json")
    expected_assets = expected | {"SHA256SUMS", "SHA256SUMS.minisig", "install.sh"}
    if set(names) != expected_assets:
        raise ValueError("published release asset inventory differs from required release targets")

    fetched = {}
    for name in (*CHECKSUM_FILES, *sorted(expected - set(archives))):
        asset_id = by_name[name]
        fetched[name] = runner(
            [
                "gh",
                "api",
                f"repos/{repo}/releases/assets/{asset_id}",
                "-H",
                "Accept: application/octet-stream",
            ],
            CHECKSUM_LIMIT,
        )
    published_evidence = tuple(fetched[name] for name in CHECKSUM_FILES)
    published_sums = signed_checksums(version, archives, published_evidence, key)
    if set(published_sums) != expected:
        raise ValueError("published signed checksum inventory differs from release assets")
    if evidence is not None and published_evidence != evidence:
        raise ValueError("PR checksum evidence differs from the published GitHub Release assets")
    if "release-provenance.json" in expected:
        provenance_bytes = fetched["release-provenance.json"]
        if hashlib.sha256(provenance_bytes).hexdigest() != published_sums["release-provenance.json"]:
            raise ValueError("published release provenance digest differs from signed SHA256SUMS")
        try:
            provenance = json.loads(provenance_bytes.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise ValueError("published release provenance is not valid JSON") from error
        if (
            not isinstance(provenance, dict)
            or set(provenance) != {"schema", "version", "source", "repository", "run_id"}
            or provenance.get("schema") != "af.release-provenance/1"
            or provenance.get("version") != version
            or provenance.get("repository") != repo
            or not isinstance(provenance.get("source"), str)
            or not re.fullmatch(r"[0-9a-f]{40}", provenance["source"])
            or not isinstance(provenance.get("run_id"), str)
            or not re.fullmatch(r"[0-9]+", provenance["run_id"])
        ):
            raise ValueError("published release provenance identity differs")
    published_digests = {target: published_sums[name] for name, target in archives.items()}
    if digests != published_digests:
        raise ValueError(f"{LOCK} differs from the published GitHub Release digests for {version}")
    return {
        "repository": repo,
        "tag": tag,
        "html_url": expected_url,
        "targets": sorted(published_digests),
        "has_provenance": "release-provenance.json" in expected,
    }


def _git_blob_from_rev(root, rev, rel_path, *, max_bytes=1024 * 1024):
    """Read a regular blob from a Git commit while verifying no symlink ancestors exist."""
    path_obj = Path(rel_path)
    parts = path_obj.parts
    for depth in range(1, len(parts)):
        ancestor = "/".join(parts[:depth])
        entry = release_policy.reviewed_git(root, "ls-tree", "-z", rev, "--", ancestor)
        if not entry:
            raise ValueError(f"missing ancestor path {ancestor} at {rev}")
        meta = entry.split(b"\0", 1)[0].split(b"\t", 1)[0].split()
        if len(meta) != 3 or meta[0] != b"040000" or meta[1] != b"tree":
            raise ValueError(f"non-directory ancestor {ancestor} at {rev}")
    leaf = release_policy.reviewed_git(root, "ls-tree", "-z", rev, "--", rel_path)
    if not leaf:
        raise ValueError(f"missing regular file {rel_path} at {rev}")
    meta = leaf.split(b"\0", 1)[0].split(b"\t", 1)[0].split()
    if len(meta) != 3 or meta[0] != b"100644" or meta[1] != b"blob":
        raise ValueError(f"expected regular 100644 blob for {rel_path} at {rev}")
    oid = meta[2].decode("ascii")
    size_raw = release_policy.reviewed_git(root, "cat-file", "-s", oid).decode("ascii").strip()
    if int(size_raw) > max_bytes:
        raise ValueError(f"Git blob {rel_path} at {rev} exceeds byte budget")
    return release_policy.reviewed_git(root, "cat-file", "blob", oid)


def raw_git_diff(root, base, head=None):
    """Return raw Git diff records with exact file modes, OIDs, statuses, and paths."""
    release_policy.require_base_sha(base)
    args = ["diff", "--raw", "--no-renames", "--no-ext-diff", "--no-textconv", "-z", base]
    if head is not None:
        release_policy.require_base_sha(head)
        args.append(head)
    raw = release_policy.reviewed_git(root, *args)
    entries = []
    if not raw:
        return entries
    tokens = raw.split(b"\0")
    idx = 0
    while idx < len(tokens):
        header = tokens[idx]
        if not header:
            idx += 1
            continue
        if not header.startswith(b":"):
            raise ValueError("malformed raw git diff header")
        fields = header[1:].decode("ascii").split(" ")
        if len(fields) != 5:
            raise ValueError("malformed raw git diff metadata")
        old_mode, new_mode, old_oid, new_oid, status = fields
        if idx + 1 >= len(tokens):
            raise ValueError("truncated raw git diff path")
        path = os.fsdecode(tokens[idx + 1])
        idx += 2
        if status.startswith(("R", "C")):
            if idx >= len(tokens):
                raise ValueError("truncated raw git diff rename path")
            path = os.fsdecode(tokens[idx])
            idx += 1
        entries.append({
            "path": path,
            "old_mode": old_mode,
            "new_mode": new_mode,
            "old_oid": old_oid,
            "new_oid": new_oid,
            "status": status,
        })
    return entries


def _is_classifier_or_policy_path(path):
    for prefix in TRUSTED_CLASSIFIER_PATHS:
        if path == prefix or path.startswith(prefix + "/"):
            return True
    return False


def _unique_merge_base(root, base, head):
    try:
        raw = release_policy.reviewed_git(root, "merge-base", "--all", base, head)
    except (OSError, ValueError, subprocess.SubprocessError):
        return None
    bases = [line.decode("ascii").strip() for line in raw.splitlines() if line.strip()]
    if len(bases) == 1:
        return bases[0]
    return None


def classify_pin_diff(root, base, head=None, *, fast_path_enabled=False, labels=()):
    """Classify a base..head diff using raw Git file modes and object identities."""
    release_policy.require_base_sha(base)
    if head is not None:
        release_policy.require_base_sha(head)
    entries = raw_git_diff(root, base, head)
    untracked = []
    if head is None:
        raw_untracked = release_policy.reviewed_git(
            root, "ls-files", "--others", "--exclude-standard", "-z"
        )
        untracked = [os.fsdecode(item) for item in raw_untracked.split(b"\0") if item]
    base_lock_text = _git_blob_from_rev(root, base, str(LOCK)).decode("utf-8")
    base_af_table = tomli.loads(base_lock_text).get("af")
    base_version, base_digests = pin(base_lock_text)
    head_lock_valid = True
    head_lock_text = None
    head_af_table = None
    try:
        if head is not None:
            head_lock_text = _git_blob_from_rev(root, head, str(LOCK)).decode("utf-8")
        else:
            lock_path = Path(root) / LOCK
            if lock_path.is_symlink():
                raise ValueError("symlink .af/af.lock refused")
            head_lock_text = lock_path.read_bytes().decode("utf-8")
        head_af_table = tomli.loads(head_lock_text).get("af")
        table_spans(head_lock_text)
        head_version, head_digests = pin(head_lock_text)
    except (OSError, ValueError, UnicodeDecodeError):
        head_lock_valid = False
        head_version, head_digests = None, {}

    diff_paths = [entry["path"] for entry in entries]
    all_touched = set(diff_paths) | set(untracked)
    evidence_touched = any(
        path == str(EVIDENCE) or path.startswith(str(EVIDENCE) + "/")
        for path in all_touched
    )
    lock_unsafe_mode = any(
        entry["path"] == str(LOCK)
        and (entry["status"] != "M" or entry["old_mode"] != "100644" or entry["new_mode"] != "100644")
        for entry in entries
    )
    af_table_changed = (
        (not head_lock_valid)
        or (head_af_table != base_af_table)
        or (head_version != base_version)
        or (head_digests != base_digests)
    )
    pin_changed = evidence_touched or lock_unsafe_mode or af_table_changed
    if pin_changed and head is not None and head_lock_valid:
        # When main advanced with a release pin bump after an ordinary PR branched off,
        # the 2-dot diff `base..head` sees the reverse of main's pin update even though
        # the PR itself (`merge-base..head`) did not touch the release pin or evidence.
        merge_base = _unique_merge_base(root, base, head)
        if merge_base is not None and merge_base != base:
            try:
                mb_entries = raw_git_diff(root, merge_base, head)
                mb_lock_text = _git_blob_from_rev(root, merge_base, str(LOCK)).decode("utf-8")
                mb_af_table = tomli.loads(mb_lock_text).get("af")
                mb_version, mb_digests = pin(mb_lock_text)
                mb_paths = {entry["path"] for entry in mb_entries}
                mb_evidence_touched = any(
                    path == str(EVIDENCE) or path.startswith(str(EVIDENCE) + "/")
                    for path in mb_paths
                )
                mb_lock_unsafe_mode = any(
                    entry["path"] == str(LOCK)
                    and (entry["status"] != "M" or entry["old_mode"] != "100644" or entry["new_mode"] != "100644")
                    for entry in mb_entries
                )
                mb_af_changed = (
                    (head_af_table != mb_af_table)
                    or (head_version != mb_version)
                    or (head_digests != mb_digests)
                )
                if not (mb_evidence_touched or mb_lock_unsafe_mode or mb_af_changed):
                    pin_changed = False
            except (OSError, ValueError, UnicodeDecodeError):
                pass
    classifier_modified = any(_is_classifier_or_policy_path(path) for path in all_touched)
    label_set = set(labels or ())
    nobuild_requested = "nobuild" in label_set

    reasons = []
    is_pin_only = False
    if not pin_changed:
        classification = "non_pin"
        reasons.append("diff does not modify the release pin")
    else:
        if not head_lock_valid or not isinstance(head_version, str) or not re.fullmatch(
            release_policy.RELEASE_VERSION, head_version
        ):
            reasons.append("candidate .af/af.lock has an invalid release version")
        elif head_version == base_version:
            reasons.append("pin files changed without moving the pinned release version")
        else:
            expected_entries = {
                str(LOCK): ("M", "100644", "100644"),
            }
            if head_version not in release_policy.PUBLISHED_DIGESTS:
                ev_dir = evidence_path(head_version).as_posix()
                for name in CHECKSUM_FILES:
                    expected_entries[f"{ev_dir}/{name}"] = ("A", "000000", "100644")
            if untracked:
                reasons.append("untracked files present in working tree")
            if classifier_modified:
                reasons.append("classifier, workflow, or release policy paths modified")
            if head_lock_text is None or non_pin_content(base_lock_text) != non_pin_content(head_lock_text):
                reasons.append("candidate .af/af.lock modified content outside the [af] tables")
            if len(entries) != len(expected_entries):
                reasons.append("diff touches files outside the exact pin-only file set")
            else:
                mode_or_path_mismatch = False
                seen = set()
                for entry in entries:
                    path = entry["path"]
                    spec = expected_entries.get(path)
                    if spec is None or path in seen:
                        mode_or_path_mismatch = True
                        reasons.append(f"unexpected path in pin diff: {path}")
                        break
                    seen.add(path)
                    exp_status, exp_old_mode, exp_new_mode = spec
                    if (
                        entry["status"] != exp_status
                        or entry["old_mode"] != exp_old_mode
                        or entry["new_mode"] != exp_new_mode
                    ):
                        mode_or_path_mismatch = True
                        reasons.append(
                            f"unsafe mode or status on {path}: "
                            f"{entry['status']} {entry['old_mode']}->{entry['new_mode']}"
                        )
                        break
                if (
                    not mode_or_path_mismatch
                    and seen == set(expected_entries)
                    and not untracked
                    and not classifier_modified
                    and head_lock_text is not None
                    and non_pin_content(base_lock_text) == non_pin_content(head_lock_text)
                ):
                    is_pin_only = True
        classification = "pin_only" if is_pin_only else "mixed_pin"

    nobuild_disallowed = bool(pin_changed and nobuild_requested)
    if nobuild_disallowed:
        reasons.append("nobuild exemption is refused for changed release pins")

    # AF_ENABLE_PIN_FAST_PATH controls ONLY whether extra workspace build workload is skipped
    # for proven pin-only diffs. Mandatory changed-pin + published-asset verification is unconditional.
    skip_extra_build = bool(is_pin_only and fast_path_enabled and not nobuild_disallowed)
    raw_digest = hashlib.sha256(
        json.dumps(entries, sort_keys=True, separators=(",", ":")).encode("utf-8")
    ).hexdigest()
    return {
        "schema": "af.pin-classification/1",
        "base_sha": base,
        "head_sha": head,
        "classification": classification,
        "pin_changed": pin_changed,
        "is_pin_only": is_pin_only,
        "base_version": base_version,
        "head_version": head_version,
        "fast_path_flag_enabled": bool(fast_path_enabled),
        "skip_extra_build": skip_extra_build,
        "requires_pin_verification": pin_changed,
        "requires_published_reconciliation": pin_changed,
        "classifier_or_policy_modified": classifier_modified,
        "nobuild_requested": nobuild_requested,
        "nobuild_disallowed": nobuild_disallowed,
        "changed_paths": sorted(all_touched),
        "raw_diff_digest": f"sha256:{raw_digest}",
        "reasons": reasons,
    }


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


def check_evidence_changes_rev(root, base, head, version, unchanged):
    """Object-level append-only release evidence check between base and head commits."""
    changed = set(release_policy.reviewed_git(
        root, "diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", base, head, "--", EVIDENCE
    ).split(b"\0")[:-1])
    permitted = set()
    if not unchanged and version not in release_policy.PUBLISHED_DIGESTS:
        directory = evidence_path(version)
        if release_policy.reviewed_git(root, "ls-tree", "-r", base, "--", directory):
            raise ValueError("new pin evidence already exists at the reviewed PR base")
        permitted = {os.fsencode(directory / name) for name in CHECKSUM_FILES}
    if changed != permitted:
        raise ValueError("release evidence may only be added by the corresponding pin refresh")


def read_evidence_from_rev(root, rev, version):
    """Read signed release checksum evidence strictly from Git objects at rev."""
    directory = evidence_path(version).as_posix()
    raw = release_policy.reviewed_git(root, "ls-tree", "-rz", "--full-tree", rev, "--", directory)
    if not raw:
        raise ValueError(f"missing or unexpected signed release checksum evidence for {version}")
    names = set()
    for entry in raw.split(b"\0")[:-1]:
        meta, path_bytes = entry.split(b"\t", 1)
        mode, kind, _ = meta.split()
        if mode != b"100644" or kind != b"blob":
            raise ValueError(f"expected regular 100644 release evidence file for {version}")
        rel = os.fsdecode(path_bytes)
        prefix = directory + "/"
        if not rel.startswith(prefix) or "/" in rel[len(prefix):]:
            raise ValueError(f"missing or unexpected signed release checksum evidence for {version}")
        names.add(rel[len(prefix):])
    if names != set(CHECKSUM_FILES):
        raise ValueError(f"missing or unexpected signed release checksum evidence for {version}")
    return tuple(
        _git_blob_from_rev(root, rev, f"{directory}/{name}", max_bytes=CHECKSUM_LIMIT)
        for name in CHECKSUM_FILES
    )


def digest_problems(
    version,
    digests,
    sections,
    *,
    root,
    base="",
    unchanged=False,
    no_build=False,
    reconcile_published=False,
    published_repo="",
    gh_runner=None,
):
    required = release_policy.release_targets(sections, version)
    missing = [target for target in required if not digests.get(target)]
    if missing:
        return [f"{LOCK} has no digest for {', '.join(missing)}"]
    if set(digests) != set(required):
        return [f"{LOCK} has digests outside the published target inventory for {version}"]
    known = release_policy.PUBLISHED_DIGESTS.get(version)
    evidence = None
    key = None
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
    if reconcile_published and not unchanged:
        if key is None:
            key = release_key(root)
            if base and key != release_policy.reviewed_git(root, "show", f"{base}:{RELEASE_KEY}"):
                raise ValueError("release verification key differs from the reviewed PR base")
        reconcile_published_release(
            published_repo,
            version,
            required,
            digests,
            evidence,
            key,
            cwd=root,
            gh_runner=gh_runner,
        )
    return []


def check_rev(
    root,
    base,
    head,
    *,
    published_repo="",
    reconcile_published=True,
    pin_fast_path=False,
    fast_path_enabled=False,
    labels=(),
    gh_runner=None,
):
    """Verify a candidate Git commit (base..head) using Git objects only — never checking out head.

    Whenever the pin changed between base and head, published-release asset reconciliation
    against the GitHub Release is performed unconditionally (independent of AF_ENABLE_PIN_FAST_PATH).
    """
    root = Path(root)
    release_policy.require_base_sha(base)
    release_policy.require_base_sha(head)
    classification = classify_pin_diff(
        root, base, head, fast_path_enabled=fast_path_enabled, labels=labels
    )
    if classification["nobuild_disallowed"]:
        raise ValueError("nobuild exemption is refused for a changed release pin")
    if pin_fast_path and not classification["is_pin_only"]:
        detail = "; ".join(classification["reasons"]) or "diff is not strictly pin-only"
        raise ValueError(f"pin fast path refused: {detail}")

    base_sections = release_policy.release_sections(
        _git_blob_from_rev(root, base, str(CHANGELOG)).decode("utf-8")
    )
    head_sections = release_policy.release_sections(
        _git_blob_from_rev(root, head, str(CHANGELOG)).decode("utf-8")
    )
    release_policy.verify_release_history(base_sections, head_sections)
    base_lock = _git_blob_from_rev(root, base, str(LOCK)).decode("utf-8")
    head_lock = _git_blob_from_rev(root, head, str(LOCK)).decode("utf-8")
    base_version, base_digests = pin(base_lock)
    version, digests = pin(head_lock)
    unchanged = version == base_version

    if not unchanged:
        if version not in base_sections:
            raise ValueError("the pin must select a release already recorded at the reviewed PR base")
        if version_order(version) <= version_order(base_version):
            raise ValueError(f"refusing release pin downgrade from {base_version} to {version}")
        newest_base = next((item for item, (yanked, _) in base_sections.items() if not yanked), None)
        if version != newest_base:
            raise ValueError("a pin refresh must select the newest non-yanked release at the reviewed PR base")

    recent = [item for item, (yanked, _) in head_sections.items() if not yanked][:2]
    if not recent:
        raise ValueError(f"{CHANGELOG} has no release section")
    if version not in recent:
        allowed = recent[0] + (
            f" (or {recent[1]} while {recent[0]} awaits its pin PR merge)" if len(recent) > 1 else ""
        )
        raise ValueError(f"{LOCK} pins af {version}; it must pin the newest release, {allowed}")

    required = release_policy.release_targets(base_sections if not unchanged else head_sections, version)
    missing = [target for target in required if not digests.get(target)]
    if missing:
        raise ValueError(f"{LOCK} has no digest for {', '.join(missing)}")
    if set(digests) != set(required):
        raise ValueError(f"{LOCK} has digests outside the published target inventory for {version}")

    if unchanged:
        if digests != base_digests:
            raise ValueError(f"{LOCK} changed published digests without moving the release version")
        if classification["pin_changed"]:
            raise ValueError("pin files changed without moving the pinned release version")
        check_evidence_changes_rev(root, base, head, version, unchanged=True)
        return {
            "classification": classification,
            "version": version,
            "unchanged": True,
            "published_release": None,
        }

    # Changed pin: enforce strict TOML/table edit boundaries, append-only evidence,
    # unchanged release key, minisign verification, and UNCONDITIONAL published-asset reconciliation.
    validate_pin_edit(
        base_lock,
        head_lock,
        version,
        {target: "sha256:" + digest for target, digest in digests.items()},
    )
    check_evidence_changes_rev(root, base, head, version, unchanged=False)
    base_key = _git_blob_from_rev(root, base, str(RELEASE_KEY), max_bytes=CHECKSUM_LIMIT)
    head_key = _git_blob_from_rev(root, head, str(RELEASE_KEY), max_bytes=CHECKSUM_LIMIT)
    if head_key != base_key:
        raise ValueError("release verification key differs from the reviewed PR base")
    known = release_policy.PUBLISHED_DIGESTS.get(version)
    evidence = None
    if known is None:
        evidence = read_evidence_from_rev(root, head, version)
        archives = release_archives(version, required)
        sums = signed_checksums(version, archives, evidence, base_key)
        known = {target: sums[name] for name, target in archives.items()}
    if digests != known:
        raise ValueError(f"{LOCK} differs from the published digests for {version}")

    published_info = None
    if reconcile_published or pin_fast_path:
        repo = published_repo or os.environ.get("AF_PIN_PUBLISHED_REPO", "") or os.environ.get("GH_REPO", "")
        published_info = reconcile_published_release(
            repo,
            version,
            required,
            digests,
            evidence,
            base_key,
            cwd=root,
            gh_runner=gh_runner,
        )
    return {
        "classification": classification,
        "version": version,
        "unchanged": False,
        "published_release": published_info,
    }


def check(
    next_version=None,
    previous=None,
    *,
    no_build=False,
    pin_fast_path=False,
    reconcile_published=False,
    published_repo="",
    base_override="",
    gh_runner=None,
):
    root = Path.cwd()
    base = base_override or os.environ.get("AF_PIN_TARGET_BASE", "")
    if pin_fast_path:
        release_policy.require_base_sha(base)
        classified = classify_pin_diff(root, base, head=None, fast_path_enabled=True)
        if not classified["is_pin_only"]:
            detail = "; ".join(classified["reasons"]) or "diff is not strictly pin-only"
            raise ValueError(f"pin fast path refused: {detail}")
    projected = release_policy.reviewed_pin_projection(root, base) if (no_build or pin_fast_path) else None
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
            release_policy.reviewed_git(root, "show", f"{base}:{CHANGELOG}").decode())
        release_policy.verify_release_history(base_sections, sections)
        if no_build or pin_fast_path:
            pin_sections = base_sections
        base_lock = release_policy.reviewed_git(root, "show", f"{base}:{LOCK}").decode()
        base_version, base_digests = pin(base_lock)
        unchanged = version == base_version
        if not unchanged and version not in base_sections:
            raise ValueError("the pin must select a release already recorded at the reviewed PR base")
        if no_build and not unchanged:
            raise ValueError("a changed release pin requires ordinary signed validation")
        if not unchanged and version_order(version) <= version_order(base_version):
            raise ValueError(f"refusing release pin downgrade from {base_version} to {version}")
        if not unchanged and version != next(
                (item for item, (yanked, _) in base_sections.items() if not yanked), None):
            raise ValueError("a pin refresh must select the newest non-yanked release at the reviewed PR base")
        selected = sorted(row["target"] for row in matrix["include"])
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
    effective_repo = published_repo or os.environ.get("AF_PIN_PUBLISHED_REPO", "")
    if not effective_repo and (pin_fast_path or reconcile_published):
        effective_repo = os.environ.get("GH_REPO", "")
    must_reconcile = bool(
        base
        and not unchanged
        and (
            pin_fast_path
            or reconcile_published
            or effective_repo
            or env_flag("AF_PIN_REQUIRE_PUBLISHED", default=False)
            or env_flag("GITHUB_ACTIONS", default=False)
        )
    )
    if must_reconcile and not effective_repo:
        effective_repo = os.environ.get("GH_REPO", "") or os.environ.get("GITHUB_REPOSITORY", "")
    if not problems:
        problems += digest_problems(
            version,
            digests,
            pin_sections,
            root=root,
            base=base,
            unchanged=unchanged,
            no_build=no_build,
            reconcile_published=must_reconcile,
            published_repo=effective_repo,
            gh_runner=gh_runner,
        )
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
    reconciled_note = f" (published release v{version} verified on {effective_repo})" if must_reconcile else ""
    print(f"{LOCK} pins af {version}{note}{reconciled_note}")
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
    if argv[:1] == ["--check"] and len(argv) > 1:
        no_build = False
        pin_fast_path = False
        reconcile_published = False
        published_repo = ""
        base_rev = ""
        head_rev = ""
        idx = 1
        while idx < len(argv):
            arg = argv[idx]
            if arg == "--no-build":
                no_build = True
            elif arg == "--pin-fast-path":
                pin_fast_path = True
            elif arg == "--reconcile-published":
                reconcile_published = True
            elif arg == "--published-repo" and idx + 1 < len(argv):
                published_repo = argv[idx + 1]
                idx += 1
            elif arg == "--base" and idx + 1 < len(argv):
                base_rev = argv[idx + 1]
                idx += 1
            elif arg == "--head" and idx + 1 < len(argv):
                head_rev = argv[idx + 1]
                idx += 1
            else:
                print(__doc__, file=sys.stderr)
                return 2
            idx += 1
        if no_build and pin_fast_path:
            print("af-pin: --no-build and --pin-fast-path are mutually exclusive", file=sys.stderr)
            return 2
        if head_rev:
            base_sha = base_rev or os.environ.get("AF_PIN_TARGET_BASE", "")
            result = check_rev(
                Path.cwd(),
                base_sha,
                head_rev,
                published_repo=published_repo,
                reconcile_published=True,
                pin_fast_path=pin_fast_path,
                fast_path_enabled=env_flag("AF_ENABLE_PIN_FAST_PATH", default=False),
            )
            note = f" (published release v{result['version']} verified)" if result["published_release"] else ""
            print(f"{LOCK} pins af {result['version']}{note}")
            return 0
        return check(
            no_build=no_build,
            pin_fast_path=pin_fast_path,
            reconcile_published=reconcile_published,
            published_repo=published_repo,
            base_override=base_rev,
        )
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
