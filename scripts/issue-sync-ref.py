#!/usr/bin/env python3
"""Build, install and qualify the manifest-selected native reference extension offline."""

import argparse
from contextlib import contextmanager
import hashlib
import io
import json
import os
import platform
import re
import socket
import struct
import subprocess
import tempfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "docs/design/afl-v1/scenarios/ext/issue-sync-ref/afl-ext.toml"
TARGETS = {
    "x86_64-unknown-linux-gnu": ("linux", "x86_64", "gnu", "bubblewrap"),
    "x86_64-unknown-linux-musl": ("linux", "x86_64", "musl", "bubblewrap"),
    "aarch64-apple-darwin": ("macos", "aarch64", None, "seatbelt"),
    "x86_64-pc-windows-msvc": ("windows", "x86_64", None, "appcontainer-wfp"),
}
PACKAGE = "@ext/issue_sync_ref@1"
WINDOWS_PROBE = {"raw_socket_denied": True, "read_only_mapping": True, "job_kill": True}
DARWIN = "aarch64-apple-darwin"
DARWIN_TEST = "confinement::tests::worker_profile_allows_page_size_but_denies_argument_limit"
DARWIN_COMMAND = ["cargo", "test", "--locked", "-p", "af-extension", "--lib",
                  "--target", DARWIN, DARWIN_TEST, "--", "--exact", "--nocapture"]
MAX_FILE = 32 * 1024 * 1024
EVIDENCE_ERRORS = (OSError, ValueError, KeyError, TypeError, RuntimeError, zipfile.BadZipFile)


class ReferenceValidationError(ValueError):
    """A diagnostic whose text is controlled by the reference verifier."""


def require(condition, message):
    if not condition:
        raise ReferenceValidationError(message)


@contextmanager
def diagnose(category):
    """Report the failed check without displaying raw lock or artifact input."""
    try:
        yield
    except ReferenceValidationError as error:
        raise ReferenceValidationError(f"{category}: {error}") from None
    except FileNotFoundError:
        raise ReferenceValidationError(f"{category}: required file missing") from None
    except EVIDENCE_ERRORS:
        raise ReferenceValidationError(f"{category}: unreadable or malformed input") from None


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def encoded(value):
    return (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()


def unique_json(data):
    def fields(items):
        result = dict(items)
        require(len(items) == len(result), "duplicate JSON key")
        return result
    return json.loads(data, object_pairs_hook=fields)


def read_bounded(path):
    with path.open("rb") as stream:
        data = stream.read(MAX_FILE + 1)
    require(len(data) <= MAX_FILE, f"oversized file {path.name}")
    return data


def layout(target, manifest_path=MANIFEST):
    manifest_bytes = read_bounded(manifest_path)
    manifest = tomllib.loads(manifest_bytes.decode())
    os_name, _, _, _ = TARGETS[target]
    require(
        manifest["schema"] == "afl-ext/1"
        and manifest["id"] == "@ext/issue_sync_ref"
        and manifest["version"] == "1.0.0"
        and manifest["kind"] == "connector"
        and manifest["runtime"] == "rust"
        and set(manifest["os_support"]) == {item[0] for item in TARGETS.values()}
        and set(manifest["ops"]) == {"sync_issue", "fetch_status"},
        "unexpected reference manifest",
    )
    entry = manifest["entrypoint"]
    require(re.fullmatch(r"bin/[a-z][a-z0-9-]*", entry), "invalid entrypoint")
    if os_name == "windows":
        entry += ".exe"
    schemas = {}
    for op in manifest["ops"].values():
        require(not op["egress"] and not op["secrets"], "reference requests external authority")
        for key in ("input_schema", "output_schema"):
            name = op[key]
            require(re.fullmatch(r"schemas/[a-z_]+\.json", name), "invalid schema path")
            require(name not in schemas, "duplicate schema path")
            schemas[name] = read_bounded(manifest_path.parent / name)
    return entry, {"afl-ext.toml": manifest_bytes, **schemas}


def target_key(target):
    os_name, arch, libc, _ = TARGETS[target]
    key = {"kind": "rust", "os": os_name, "arch": arch}
    if libc:
        key["libc"] = libc
    return key


def index(target, entry, files):
    return {
        "schema": "afl-bundle/1",
        "package": PACKAGE,
        "target": {
            **target_key(target),
            "bin_cas_sha256": digest(files[entry]),
            "native_deps_cas": [],
        },
        "files": {name: digest(data) for name, data in files.items()},
    }


def bundle_bytes(files):
    stream = io.BytesIO()
    with zipfile.ZipFile(stream, "w") as archive:
        for name, data in sorted(files.items()):
            # The same approved contents always produce the same package bytes.
            member = zipfile.ZipInfo(name)
            member.create_system = 3
            archive.writestr(member, data)
    return stream.getvalue()


def export_bundle(target, binary_dir, bundle):
    entry, files = layout(target)
    files[entry] = read_bounded(binary_dir / Path(entry).name)
    files["bundle.json"] = encoded(index(target, entry, files))
    with bundle.open("xb") as stream:
        stream.write(bundle_bytes(files))


def verify_bundle(target, bundle, expected):
    data = read_bounded(bundle)
    require(digest(data) == expected, "bundle digest mismatch")
    return bundle_contents(target, data, *layout(target))


def bundle_contents(target, data, entry, pinned):
    names = set(pinned) | {entry, "bundle.json"}
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        members = archive.infolist()
        require(set(archive.namelist()) == names and len(members) == len(names),
                "unexpected, missing or duplicate bundle members")
        require(all(member.compress_type == zipfile.ZIP_STORED and member.file_size <= MAX_FILE
                    for member in members), "invalid bundle member encoding or size")
        files = {name: archive.read(name) for name in names}
    metadata = unique_json(files.pop("bundle.json"))
    require(all(files[name] == content for name, content in pinned.items()),
            "bundle manifest or schemas differ from this release")
    require(metadata == index(target, entry, files), "bundle target or content mismatch")
    return entry, files


def install(target, bundle, expected, destination):
    entry, files = verify_bundle(target, bundle, expected)
    destination.mkdir(mode=0o700)
    for name, data in files.items():
        path = destination / name
        path.parent.mkdir(exist_ok=True)
        with path.open("xb") as stream:
            stream.write(data)
    worker = destination / entry
    worker.chmod(0o500)
    return worker.resolve()


def frame(value):
    payload = encoded(value)
    return struct.pack(">I", len(payload)) + payload


def replies(data):
    stream = io.BytesIO(data)
    while header := stream.read(4):
        require(len(header) == 4, "truncated frame length")
        length, = struct.unpack(">I", header)
        require(0 < length <= 1024 * 1024, "invalid frame length")
        content = stream.read(length)
        require(len(content) == length, "truncated frame body")
        yield unique_json(content)


def rpc_requests():
    sync = {"issue_key": "AF-1", "title": "Offline issue", "state": "open"}
    external_id = "ext-" + hashlib.sha256(b"AF-1").hexdigest()[:12]
    requests = [
        ("sync_issue", sync, {"idempotency_key": "AF-1-qualification"}),
        ("sync_issue", sync, {"idempotency_key": "AF-1-qualification"}),
        ("fetch_status", {"external_id": external_id}, {}),
    ]
    request = b"".join(frame({"jsonrpc": "2.0", "protocol": "afl-ext/rpc@1", "id": i,
                              "method": f"{PACKAGE}.{method}@1", "params": params, **extra})
                       for i, (method, params, extra) in enumerate(requests))
    write = {"external_id": external_id, "synced": True, "revision": 1}
    expected = [{"jsonrpc": "2.0", "id": i, "protocol": "afl-ext/rpc@1",
                 "shm": False, "result": result}
                for i, result in enumerate([write, write, {"state": "open", "revision": 1}])]
    return request, expected


def matches_replies(data, expected):
    # Python's value equality equates booleans with 0 and 1. Compare the JSON types too.
    return encoded(list(replies(data))) == encoded(expected)


def rpc_restart_cases():
    batch, expected = rpc_requests()
    sync, _, status = replies(batch)
    conflict = {**sync, "params": {**sync["params"], "title": "conflicting title"}}
    second = {**sync, "idempotency_key": "AF-1-lost-reply",
              "params": {**sync["params"], "state": "closed"}}
    closed = {**expected[2], "result": {"state": "closed", "revision": 2}}
    replay = {**expected[0], "result": {**expected[0]["result"], "revision": 2}}
    unknown = {**expected[2], "result": {"state": "unknown", "revision": 0}}
    return {
        "rpc_status_after_restart": (status, expected[2:]),
        "rpc_retry_after_restart": (sync, expected[:1]),
        "rpc_conflicting_key": (conflict, None),
        "rpc_lost_reply": (second, None),
        "rpc_status_after_lost_reply": (status, [closed]),
        "rpc_retry_after_lost_reply": (second, [replay]),
        "rpc_old_key_after_new_revision": (sync, expected[:1]),
        "rpc_other_scope": (status, [unknown]),
    }


def restart_evidence(directory):
    evidence = {}
    for name, (_, expected) in rpc_restart_cases().items():
        stdout = read_bounded(directory / f"{name}.stdout")
        stderr = read_bounded(directory / f"{name}.stderr")
        if expected is None:
            diagnostic = (b"InvalidArguments" if name == "rpc_conflicting_key"
                          else b"issue-sync reply delivery failed")
            require(not stdout and diagnostic in stderr, f"missing failure evidence for {name}")
        else:
            require(matches_replies(stdout, expected), f"unexpected replies for {name}")
        evidence[name] = {"stdout": digest(stdout), "stderr": digest(stderr)}
    return evidence


def command_expectations(target):
    exits = {"rpc": 0, "network": 0}
    exits.update({name: int(expected is None)
                  for name, (_, expected) in rpc_restart_cases().items()})
    if target == DARWIN:
        exits["darwin_confinement"] = 0
    elif TARGETS[target][0] == "windows":
        exits["native_windows"] = 0
    return exits


def darwin_observation(stdout):
    lines = stdout.decode().splitlines()
    summaries = [line for line in lines if line.startswith("test result:")]
    require(lines.count("running 1 test") == 1
            and lines.count(f"test {DARWIN_TEST} ... ok") == 1
            and len(summaries) == 1
            and re.fullmatch(r"test result: ok\. 1 passed; 0 failed; 0 ignored; "
                             r"0 measured; \d+ filtered out; finished in \d+\.\d+s", summaries[0]),
            "Darwin confinement test did not select and pass exactly one test")
    observations = [line for line in lines if line.startswith("darwin_confinement ")]
    observation = re.fullmatch(
        r"darwin_confinement plain_page_size=([1-9]\d{0,9}) confined_page_size=\1 "
        r"arg_max_plain_exit=0 arg_max_confined_exit=71 arg_max_denied=true", observations[0]
    ) if len(observations) == 1 else None
    require(observation is not None, "missing or mismatched Darwin sysctl results")
    size = int(observation[1])
    require(size & (size - 1) == 0, "invalid Darwin page size")
    return {"selected": 1, "passed": 1, "ignored": 0, "plain_page_size": size,
            "confined_page_size": size, "arg_max_plain_exit": 0, "arg_max_confined_exit": 71,
            "arg_max_denied": True}


def darwin_receipt(revision, package_digest, exit_code, stdout):
    return {"schema": "afl/reference-darwin-confinement@1",
            "target": DARWIN, "revision": revision, "package_digest": package_digest,
            "command": DARWIN_COMMAND, "exit": exit_code, "stdout_digest": digest(stdout)}


def record_darwin_proof(directory, revision, test):
    (directory / "darwin_confinement.json").unlink(missing_ok=True)
    require(test == DARWIN_TEST, "unexpected Darwin confinement test")
    require(platform.system() == "Darwin" and platform.machine() == "arm64",
            "Darwin confinement proof requires a native Apple Silicon host")
    package_digest = digest(read_bounded(directory / "bundle.zip"))
    result = subprocess.run(DARWIN_COMMAND, cwd=ROOT, capture_output=True, check=False, timeout=600)
    (directory / "darwin_confinement.stdout").write_bytes(result.stdout)
    (directory / "darwin_confinement.stderr").write_bytes(result.stderr)
    proof = darwin_receipt(revision, package_digest, result.returncode, result.stdout)
    try:
        require(result.returncode == 0, f"Darwin confinement test exited with {result.returncode}")
        proof.update(darwin_observation(result.stdout))
    finally:
        (directory / "darwin_confinement.json").write_bytes(encoded(proof))


def check_darwin_proof(directory, revision, package_digest):
    stdout = read_bounded(directory / "darwin_confinement.stdout")
    proof = unique_json(read_bounded(directory / "darwin_confinement.json"))
    expected = darwin_receipt(revision, package_digest, 0, stdout)
    expected.update(darwin_observation(stdout))
    require(encoded(proof) == encoded(expected), "unqualified Darwin confinement proof")


def qualify(target, host, directory, revision):
    os_name, arch, _, _ = TARGETS[target]
    package = directory / "bundle.zip"
    package_digest = digest(read_bounded(package))
    entry, files = verify_bundle(target, package, package_digest)
    exits = {}
    expectations = command_expectations(target)
    restart_outputs = {}

    def run(name, arguments, *, stdin=b"", stdout=subprocess.PIPE):
        # A command that cannot launch or finish has no exit code.
        exits[name] = None
        result = subprocess.run([host.resolve(), *arguments], input=stdin, stdout=stdout,
                                stderr=subprocess.PIPE, check=False, timeout=30)
        exits[name] = result.returncode
        output = result.stdout or b""
        (directory / f"{name}.stdout").write_bytes(output)
        (directory / f"{name}.stderr").write_bytes(result.stderr)
        require(result.returncode == expectations[name],
                f"{name} exited with {result.returncode}; inspect its command evidence")
        return output

    qualified = False
    try:
        runner_os = {"Linux": "linux", "Darwin": "macos", "Windows": "windows"}.get(platform.system())
        runner_arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(
            platform.machine().lower(), platform.machine().lower())
        require((runner_os, runner_arch) == (os_name, arch), "runner is not the required native host")
        if target == DARWIN:
            check_darwin_proof(directory, revision, package_digest)
            exits["darwin_confinement"] = 0
        with tempfile.TemporaryDirectory() as scratch:
            worker = install(target, package, package_digest, Path(scratch) / "installed")
            request, expected = rpc_requests()
            scope = Path(scratch) / "scope"
            scope.mkdir(mode=0o700)
            require(matches_replies(run("rpc", [worker, "--approve-sync", "--state-dir", scope],
                                        stdin=request), expected),
                    "unexpected reference RPC replies")
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                with socket.create_connection(listener.getsockname(), timeout=2):
                    pass
                actual = list(replies(run("network", [worker, "--probe", str(listener.getsockname()[1])])))
                require(actual == [{"target": target}], "unexpected native worker target")
            if os_name == "windows":
                evidence = run("native_windows", [worker, "--native-probe"])
                require(matches_replies(evidence, [WINDOWS_PROBE]), "missing native Windows proof")
            other_scope = scope.with_name("other-scope")
            other_scope.mkdir(mode=0o700)
            for name, (rpc, _) in rpc_restart_cases().items():
                args = [worker]
                if "idempotency_key" in rpc:
                    args.append("--approve-sync")
                args.extend(["--state-dir", other_scope if name == "rpc_other_scope" else scope])
                if name == "rpc_lost_reply":
                    # Close the reader before launch. The host commits before writing stdout.
                    reader, writer = os.pipe()
                    os.close(reader)
                    try:
                        run(name, args, stdin=frame(rpc), stdout=writer)
                    finally:
                        os.close(writer)
                else:
                    run(name, args, stdin=frame(rpc))
            require(not any(other_scope.iterdir()), "fresh status changed its scope")
            restart_outputs = restart_evidence(directory)
        qualified = True
    finally:
        receipt = {
            "schema": "afl/reference-native-receipt@2",
            "revision": revision,
            "target": target,
            "package_digest": package_digest,
            "worker_digest": digest(files[entry]),
            "manifest_digest": digest(files["afl-ext.toml"]),
            "command_exits": exits,
            "restart_outputs": restart_outputs,
            "qualified": qualified,
        }
        (directory / "receipt.json").write_bytes(encoded(receipt))


def qualification_authority(manifest_path, lock_path):
    layouts = {target: layout(target, manifest_path) for target in TARGETS}
    manifest_digest = digest(layouts[next(iter(TARGETS))][1]["afl-ext.toml"])
    lock = unique_json(read_bounded(lock_path))
    require(lock["schema"] == "afl-lock/1", "expected approved afl-lock/1")
    closure = lock["closure"]
    # afl lock serializes the closure in its declared field order, with no whitespace.
    closure_bytes = json.dumps(closure, ensure_ascii=False, separators=(",", ":")).encode()
    require(lock["closure_digest"] == digest(b"afl-lock/1\n" + closure_bytes),
            "approved lock closure digest mismatch")
    packages = [package for package in closure["packages"] if package["selector"] == PACKAGE]
    require(len(packages) == 1, "approved lock must contain the reference package exactly once")
    package = packages[0]
    artifacts = [artifact["digest"] for artifact in package["artifacts"]
                 if artifact["path"] == "afl-ext.toml"]
    require(artifacts == [manifest_digest], "approved lock manifest digest mismatch")
    locked = {}
    for entry in package["targets"]:
        keys = ("kind", "os", "arch", "libc")
        key = {name: entry[name] for name in keys if name in entry}
        target = next((name for name in TARGETS if target_key(name) == key), None)
        require(target is not None, "unexpected locked target")
        require(target not in locked, f"repeated locked target {target}")
        artifact = entry["bin_cas_sha256"]
        require(set(entry) == set(key) | {"bin_cas_sha256", "native_deps_cas"}
                and entry["native_deps_cas"] == []
                and re.fullmatch(r"sha256:[0-9a-f]{64}", artifact),
                f"invalid locked artifact for {target}")
        locked[target] = artifact
    missing = TARGETS.keys() - locked.keys()
    require(not missing, "approved lock omits required targets: " + ", ".join(sorted(missing)))
    return layouts, manifest_digest, locked


def qualified_receipt(root, target, revision, layout, locked_digest):
    directory = root / f"stage5e-{target}"
    with diagnose("bundle"):
        data = read_bounded(directory / "bundle.zip")
        entry, files = bundle_contents(target, data, *layout)
    require(digest(files[entry]) == locked_digest, "bundle worker differs from locked artifact")
    canonical = bundle_bytes({**files, "bundle.json": encoded(index(target, entry, files))})
    require(data == canonical, "bundle digest mismatch with canonical locked package")
    package_digest = digest(canonical)
    with diagnose("restart evidence"):
        restart_outputs = restart_evidence(directory)
    expected_receipt = {
        "schema": "afl/reference-native-receipt@2",
        "revision": revision,
        "target": target,
        "package_digest": package_digest,
        "worker_digest": locked_digest,
        "manifest_digest": digest(files["afl-ext.toml"]),
        "command_exits": command_expectations(target),
        "restart_outputs": restart_outputs,
        "qualified": True,
    }
    with diagnose("native receipt"):
        receipt = unique_json(read_bounded(directory / "receipt.json"))
        require(isinstance(receipt, dict) and receipt.keys() == expected_receipt.keys(),
                "unexpected receipt fields")
        mismatched = [key for key, expected in expected_receipt.items()
                      if encoded(receipt[key]) != encoded(expected)]
        require(not mismatched, "mismatched fields: " + ", ".join(mismatched))
    with diagnose("RPC and network evidence"):
        _, expected = rpc_requests()
        require(matches_replies(read_bounded(directory / "rpc.stdout"), expected)
                and list(replies(read_bounded(directory / "network.stdout"))) == [{"target": target}],
                "native stdout does not match receipt")
    if target == DARWIN:
        with diagnose("Darwin confinement"):
            check_darwin_proof(directory, revision, package_digest)
    elif TARGETS[target][0] == "windows":
        with diagnose("Windows confinement"):
            require(matches_replies(read_bounded(directory / "native_windows.stdout"), [WINDOWS_PROBE]),
                    "missing native Windows proof")


def aggregate(root, revision, output, manifest, lock, verifier):
    output.unlink(missing_ok=True)
    require(manifest is not None and lock is not None and verifier is not None,
            "aggregation requires --manifest, --lock and --verifier")
    with diagnose("reference approval (AFL_REFERENCE_APPROVED_LOCK and manifest)"):
        layouts, manifest_digest, authority = qualification_authority(manifest, lock)
    expected_dirs = {f"stage5e-{target}" for target in authority}
    actual_dirs = {path.name for path in root.glob("stage5e-*") if path.is_dir()}
    unexpected = sum(path.name not in expected_dirs for path in root.glob("stage5e-*"))
    missing = sorted(target for target in authority if f"stage5e-{target}" not in actual_dirs)
    locked = []
    results = {}
    errors = []
    if missing or unexpected:
        errors.append("missing or unexpected target directory"
                      f"; missing: {', '.join(missing) or 'none'}; unexpected: {unexpected}")
    for target, (os_name, _, _, mode) in TARGETS.items():
        if target in missing:
            continue
        try:
            with diagnose("target evidence"):
                qualified_receipt(root, target, revision, layouts[target], authority[target])
        except ReferenceValidationError as error:
            errors.append(f"{target}: {error}")
            continue
        locked.append({"target": target_key(target), "artifact_digest": authority[target],
                       "status": "passed"})
        results.setdefault(os_name, {"status": "passed", "raw_socket_denied": True,
                                    "confinement_mode": mode})
    require(not errors, "cross_os_claim_eligible=false\n" + "\n".join(errors))
    report = {
        "schema": "afl/ext-test-report@1",
        "package": PACKAGE,
        "manifest_digest": manifest_digest,
        "os_support": sorted(results),
        "platform_results": results,
        "locked_targets": locked,
        "cross_os_claim_eligible": True,
    }
    validation = subprocess.run([verifier.resolve()], input=encoded({
        "report": report,
        "package": PACKAGE,
        "manifest_digest": manifest_digest,
        "os_support": sorted({platform[0] for platform in TARGETS.values()}),
        "locked_targets": [[target_key(target), artifact] for target, artifact in authority.items()],
    }), capture_output=True, check=False, timeout=10)
    require(validation.returncode == 0, "native report rejected by the authoritative verifier")
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=output.parent, delete=False) as stream:
            temporary = Path(stream.name)
            stream.write(encoded(report))
        os.replace(temporary, output)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("export", "import", "qualify"):
        sub = commands.add_parser(name)
        sub.add_argument("target", choices=TARGETS)
        if name == "export":
            sub.add_argument("binary_dir", type=Path)
            sub.add_argument("bundle", type=Path)
        elif name == "import":
            sub.add_argument("bundle", type=Path)
            sub.add_argument("expected")
            sub.add_argument("destination", type=Path)
        else:
            sub.add_argument("host", type=Path)
            sub.add_argument("directory", type=Path)
            sub.add_argument("revision")
    sub = commands.add_parser("aggregate")
    sub.add_argument("root", type=Path)
    sub.add_argument("revision")
    sub.add_argument("output", type=Path)
    sub.add_argument("--manifest", type=Path)
    sub.add_argument("--lock", type=Path)
    sub.add_argument("--verifier", type=Path)
    sub = commands.add_parser("darwin-proof")
    sub.add_argument("directory", type=Path)
    sub.add_argument("revision")
    sub.add_argument("test")
    args = parser.parse_args()
    try:
        if args.command == "export":
            export_bundle(args.target, args.binary_dir, args.bundle)
        elif args.command == "import":
            print(install(args.target, args.bundle, args.expected, args.destination))
        elif args.command == "qualify":
            qualify(args.target, args.host, args.directory, args.revision)
        elif args.command == "darwin-proof":
            record_darwin_proof(args.directory, args.revision, args.test)
        else:
            aggregate(args.root, args.revision, args.output, args.manifest, args.lock, args.verifier)
    except (OSError, ValueError, KeyError, TypeError, zipfile.BadZipFile, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
