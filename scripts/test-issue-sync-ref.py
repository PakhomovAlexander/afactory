#!/usr/bin/env python3
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

sys.dont_write_bytecode = True
SPEC = importlib.util.spec_from_file_location("issue_sync_ref", Path(__file__).with_name("issue-sync-ref.py"))
reference = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(reference)
GNU, MUSL, MAC, WIN = reference.TARGETS
REVISION = "a" * 40


class ReferenceBundleTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.bin / "issue-sync-ref").write_bytes(b"linux or mac executable")
        (self.bin / "issue-sync-ref.exe").write_bytes(b"windows executable")

    def approve(self, entries=None, manifest_digest=None, package=reference.PACKAGE):
        if entries is None:
            entries = [
                {**reference.target_key(target),
                 "bin_cas_sha256": reference.digest(
                     (self.bin / Path(reference.layout(target)[0]).name).read_bytes()),
                 "native_deps_cas": []}
                for target in reference.TARGETS
            ]
        self.lock = self.root / "afl.lock"
        closure = {
            "source_digest": reference.digest(b"fixture source"),
            "imports": {"issue_sync": package},
            "packages": [{
                "selector": package, "path": "afl-package.toml",
                "source_digest": reference.digest(b"fixture package descriptor"),
                "dependencies": [],
                "artifacts": [{"path": "afl-ext.toml", "digest": manifest_digest
                               or reference.digest(reference.MANIFEST.read_bytes())}],
                "targets": entries,
            }],
        }
        packed = json.dumps(closure, separators=(",", ":")).encode()
        self.lock.write_bytes(json.dumps({
            "schema": "afl-lock/1", "closure": closure,
            "closure_digest": reference.digest(b"afl-lock/1\n" + packed),
        }).encode())
        return entries

    def aggregate(self, report):
        executable = os.environ.get("AF_REFERENCE_REPORT_VERIFIER")
        if executable:
            reference.aggregate(self.root, REVISION, report, reference.MANIFEST,
                                self.lock, Path(executable))
        else:
            with patch.object(reference.subprocess, "run") as verify:
                verify.return_value.returncode = 0
                reference.aggregate(self.root, REVISION, report, reference.MANIFEST,
                                    self.lock, self.root / "fixture-verifier")
                self.assertTrue(verify.called)
                payload = json.loads(verify.call_args.kwargs["input"])
                self.assertEqual(payload["report"]["manifest_digest"], payload["manifest_digest"])

    def bundle(self, target, path):
        reference.export_bundle(target, self.bin, path)
        return reference.digest(path.read_bytes())

    def test_import_requires_matching_bytes_and_target(self):
        package = self.root / "package.zip"
        expected = self.bundle(GNU, package)
        target = self.root / "installed"
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            reference.install(GNU, package, reference.digest(b"wrong"), target)
        with self.assertRaisesRegex(ValueError, "target or content mismatch"):
            reference.install(MUSL, package, expected, target)
        self.assertFalse(target.exists())
        worker = reference.install(GNU, package, expected, target)
        self.assertEqual(worker.read_bytes(), (self.bin / worker.name).read_bytes())
        self.assertEqual(len(list((target / "schemas").glob("*.json"))), 4)

    def test_extra_archive_member_is_refused_even_with_new_digest(self):
        package = self.root / "package.zip"
        self.bundle(WIN, package)
        with zipfile.ZipFile(package, "a") as archive:
            archive.writestr("../extra.exe", b"external")
        with self.assertRaisesRegex(ValueError, "unexpected"):
            reference.verify_bundle(WIN, package, reference.digest(package.read_bytes()))

    def test_bundle_bytes_are_independent_of_the_export_host(self):
        package = self.root / "reference.zip"
        expected = self.bundle(WIN, package)
        other_host = self.root / "other-host.zip"
        with patch.object(zipfile.sys, "platform", "win32"):
            self.assertEqual(self.bundle(WIN, other_host), expected)
        self.assertEqual(package.read_bytes(), other_host.read_bytes())

    def test_windows_bundle_inputs_match_git_blobs_with_either_autocrlf_setting(self):
        entry, pinned = reference.layout(WIN)
        source = reference.MANIFEST.parent
        directory = source.relative_to(reference.ROOT)
        repo = self.root / "repo"
        repo.mkdir()
        git_env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        git_env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_ATTR_NOSYSTEM="1")

        def git(*args, autocrlf="false"):
            return subprocess.run(
                ["git", "-c", f"core.autocrlf={autocrlf}", "-c", f"core.attributesFile={os.devnull}",
                 *args], cwd=repo, env=git_env, check=True, capture_output=True,
            ).stdout

        git("init", "--quiet", "--template=")
        neighbor = "reference-native-receipt-v2.json"
        for name in (*pinned, neighbor, ".gitattributes"):
            destination = repo / directory / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes((source / name).read_bytes())
        git("add", "--", directory.as_posix())
        (repo / directory / ".gitattributes").unlink()
        paths = {name: (directory / name).as_posix() for name in pinned}
        blobs = {name: git("cat-file", "blob", f":{path}") for name, path in paths.items()}
        self.assertEqual(blobs, pinned)
        neighbor_path = (directory / neighbor).as_posix()
        neighbor_blob = git("cat-file", "blob", f":{neighbor_path}")
        expected_attrs = [line for path in paths.values()
                          for line in (f"{path}: text: set", f"{path}: eol: lf")]
        expected_attrs.extend([f"{neighbor_path}: text: unspecified",
                               f"{neighbor_path}: eol: unspecified"])

        for autocrlf in ("true", "false"):
            with self.subTest(autocrlf=autocrlf):
                checkout = self.root / autocrlf
                checkout.mkdir()
                git("checkout-index", "--all", f"--prefix={checkout.as_posix()}/", autocrlf=autocrlf)
                attrs = git("check-attr", "--cached", "text", "eol", "--", *paths.values(),
                            neighbor_path, autocrlf=autocrlf)
                self.assertEqual(attrs.decode().splitlines(), expected_attrs)
                expected_neighbor = (neighbor_blob.replace(b"\n", b"\r\n")
                                     if autocrlf == "true" else neighbor_blob)
                self.assertEqual((checkout / neighbor_path).read_bytes(), expected_neighbor)
                checked_entry, files = reference.layout(WIN, checkout / directory / reference.MANIFEST.name)
                self.assertEqual(checked_entry, entry)
                self.assertTrue(entry.endswith(".exe"))
                self.assertEqual(files, blobs)
                files[entry] = (self.bin / Path(entry).name).read_bytes()
                expected = files.copy()
                files["bundle.json"] = reference.encoded(reference.index(WIN, entry, files))
                self.assertEqual(
                    reference.bundle_contents(WIN, reference.bundle_bytes(files), entry, blobs),
                    (entry, expected),
                )

    def receipts(self):
        self.approve()
        for target in reference.TARGETS:
            directory = self.root / f"stage5e-{target}"
            directory.mkdir()
            package = directory / "bundle.zip"
            expected = self.bundle(target, package)
            entry, files = reference.verify_bundle(target, package, expected)
            for name, (_, result) in reference.rpc_restart_cases().items():
                stdout = b"".join(map(reference.frame, result or []))
                stderr = {
                    "rpc_conflicting_key": b"Error: InvalidArguments",
                    "rpc_lost_reply": b"Error: issue-sync reply delivery failed: Broken pipe",
                }.get(name, b"")
                (directory / f"{name}.stdout").write_bytes(stdout)
                (directory / f"{name}.stderr").write_bytes(stderr)
            (directory / "receipt.json").write_bytes(reference.encoded({
                "schema": "afl/reference-native-receipt@2", "revision": REVISION,
                "target": target, "package_digest": expected,
                "worker_digest": reference.digest(files[entry]),
                "manifest_digest": reference.digest(files["afl-ext.toml"]),
                "command_exits": reference.command_expectations(target),
                "restart_outputs": reference.restart_evidence(directory),
                "qualified": True,
            }))
            _, result = reference.rpc_requests()
            (directory / "rpc.stdout").write_bytes(b"".join(map(reference.frame, result)))
            (directory / "network.stdout").write_bytes(reference.frame({"target": target}))
            if target == WIN:
                (directory / "native_windows.stdout").write_bytes(reference.frame(reference.WINDOWS_PROBE))
            elif target == MAC:
                stdout = (
                    "running 1 test\n"
                    "darwin_confinement plain_page_size=16384 confined_page_size=16384 "
                    "arg_max_plain_exit=0 arg_max_confined_exit=71 arg_max_denied=true\n"
                    f"test {reference.DARWIN_TEST} ... ok\n"
                    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
                    "18 filtered out; finished in 0.01s\n"
                ).encode()
                proof = reference.darwin_receipt(REVISION, expected, 0, stdout)
                proof.update(reference.darwin_observation(stdout))
                (directory / "darwin_confinement.json").write_bytes(reference.encoded(proof))
                (directory / "darwin_confinement.stdout").write_bytes(stdout)

    def test_aggregator_requires_matching_receipts_and_artifacts(self):
        self.receipts()
        report = self.root / "report.json"
        self.aggregate(report)
        result = json.loads(report.read_bytes())
        self.assertTrue(result["cross_os_claim_eligible"])
        self.assertEqual(len(result["locked_targets"]), 4)
        windows = self.root / f"stage5e-{WIN}"
        (windows / "native_windows.stdout").write_bytes(b"")
        with self.assertRaisesRegex(ValueError, "cross_os_claim_eligible=false"):
            self.aggregate(report)
        self.assertFalse(report.exists())

    def test_aggregate_invalidates_prior_success_on_every_target(self):
        self.receipts()
        report = self.root / "report.json"
        for target in reference.TARGETS:
            receipt = self.root / f"stage5e-{target}" / "receipt.json"
            original = receipt.read_bytes()
            stale = json.loads(original)
            stale["revision"] = "b" * 40
            failed = json.loads(original)
            failed["command_exits"]["rpc"] = 1
            for invalid in (None, reference.encoded(stale), reference.encoded(failed)):
                with self.subTest(target=target, invalid=invalid):
                    self.aggregate(report)
                    self.assertTrue(json.loads(report.read_bytes())["cross_os_claim_eligible"])
                    if invalid is None:
                        receipt.unlink()
                    else:
                        receipt.write_bytes(invalid)
                    with self.assertRaisesRegex(ValueError, target):
                        self.aggregate(report)
                    self.assertFalse(report.exists())
                    receipt.write_bytes(original)

    def test_qualifier_records_restart_exits_and_replays_its_receipt(self):
        self.receipts()
        directory = self.root / f"stage5e-{GNU}"
        receipt_path = directory / "receipt.json"
        expected = json.loads(receipt_path.read_bytes())
        cases = reference.rpc_restart_cases()
        names = ["rpc", "network", *cases]
        remaining = iter(names)
        exit_override = {}

        def run(arguments, *, input, stdout, **kwargs):
            name = next(remaining)
            if name in cases:
                request, _ = cases[name]
                self.assertEqual(input, reference.frame(request))
                if name == "rpc_lost_reply":
                    with self.assertRaises(OSError):
                        os.write(stdout, b"lost")
            if name == "rpc_other_scope":
                self.assertEqual(arguments[-1].name, "other-scope")
            stderr = directory / f"{name}.stderr"
            return subprocess.CompletedProcess(
                arguments, exit_override.get(name, expected["command_exits"][name]),
                None if name == "rpc_lost_reply" else (directory / f"{name}.stdout").read_bytes(),
                stderr.read_bytes() if stderr.exists() else b"",
            )

        with (patch.object(reference.platform, "system", return_value="Linux"),
              patch.object(reference.platform, "machine", return_value="x86_64"),
              patch.object(reference.socket, "socket") as socket,
              patch.object(reference.socket, "create_connection"),
              patch.object(reference.subprocess, "run", side_effect=run)):
            socket.return_value.__enter__.return_value.getsockname.return_value = ("127.0.0.1", 1)
            reference.qualify(GNU, self.bin / "fixture-host", directory, REVISION)
            self.assertIsNone(next(remaining, None))
            receipt = json.loads(receipt_path.read_bytes())
            self.assertEqual(receipt, expected)

            remaining = iter(names)
            exit_override["rpc_conflicting_key"] = 7
            with self.assertRaisesRegex(ValueError, "rpc_conflicting_key exited with 7"):
                reference.qualify(GNU, self.bin / "fixture-host", directory, REVISION)
            failed = json.loads(receipt_path.read_bytes())
            self.assertFalse(failed["qualified"])
            self.assertEqual(failed["command_exits"]["rpc_conflicting_key"], 7)
            self.assertNotIn("rpc_lost_reply", failed["command_exits"])

        receipt_path.write_bytes(reference.encoded(receipt))
        schema = json.loads((reference.MANIFEST.parent / "reference-native-receipt-v2.json").read_bytes())
        self.assertEqual(set(receipt), set(schema["required"]))
        self.assertEqual(receipt["schema"], schema["properties"]["schema"]["const"])
        self.assertEqual(set(receipt["command_exits"]),
                         set(schema["properties"]["command_exits"]["properties"]) -
                         {"darwin_confinement", "native_windows"})
        self.assertEqual(set(receipt["restart_outputs"]),
                         set(schema["properties"]["restart_outputs"]["properties"]))
        self.aggregate(self.root / "report.json")

    def test_aggregate_requires_restart_exits_and_transcripts(self):
        self.receipts()
        report = self.root / "report.json"
        directory = self.root / f"stage5e-{GNU}"
        receipt_path = directory / "receipt.json"
        original = receipt_path.read_bytes()

        for name, (_, result) in reference.rpc_restart_cases().items():
            for wrong_exit in (None, 0 if result is None else 1):
                with self.subTest(name=name, exit=wrong_exit):
                    self.aggregate(report)
                    invalid = json.loads(original)
                    if wrong_exit is None:
                        del invalid["command_exits"][name]
                    else:
                        invalid["command_exits"][name] = wrong_exit
                    receipt_path.write_bytes(reference.encoded(invalid))
                    with self.assertRaisesRegex(ValueError, GNU):
                        self.aggregate(report)
                    self.assertFalse(report.exists())
                    receipt_path.write_bytes(original)

            for suffix in ("stdout", "stderr"):
                path = directory / f"{name}.{suffix}"
                evidence = path.read_bytes()
                for replacement in (None, evidence + b"changed"):
                    with self.subTest(path=path.name, replacement=replacement is not None):
                        self.aggregate(report)
                        if replacement is None:
                            path.unlink()
                        else:
                            path.write_bytes(replacement)
                        with self.assertRaisesRegex(ValueError, GNU):
                            self.aggregate(report)
                        self.assertFalse(report.exists())
                        path.write_bytes(evidence)

        self.aggregate(report)
        legacy = json.loads(original)
        legacy["schema"] = "afl/reference-native-receipt@1"
        del legacy["restart_outputs"]
        receipt_path.write_bytes(reference.encoded(legacy))
        with self.assertRaisesRegex(ValueError, GNU):
            self.aggregate(report)
        self.assertFalse(report.exists())

    def test_aggregate_invalidates_prior_success_on_bad_darwin_proof(self):
        self.receipts()
        report = self.root / "report.json"
        proof = self.root / f"stage5e-{MAC}" / "darwin_confinement.json"
        original = proof.read_bytes()
        for changes in (None, {"target": GNU}, {"revision": "b" * 40}, {"package_digest": "wrong"},
                        {"command": ["cargo", "test"]}, {"exit": 1}, {"selected": 0},
                        {"passed": 0}, {"ignored": 1}, {"confined_page_size": 4096},
                        {"arg_max_denied": False}, {"stdout_digest": "wrong"}):
            with self.subTest(changes=changes):
                self.aggregate(report)
                if changes is None:
                    proof.unlink()
                else:
                    proof.write_bytes(reference.encoded(json.loads(original) | changes))
                with self.assertRaisesRegex(ValueError, MAC):
                    self.aggregate(report)
                self.assertFalse(report.exists())
                proof.write_bytes(original)

        stdout = proof.with_suffix(".stdout")
        original_stdout = stdout.read_bytes()
        for before, after in ((b"running 1 test", b"running 0 tests"),
                              (b"0 ignored", b"1 ignored"), (b"1 passed", b"0 passed"),
                              (b"confined_page_size=16384", b"confined_page_size=4096"),
                              (b"arg_max_denied=true", b"arg_max_denied=false")):
            with self.subTest(output=after):
                self.aggregate(report)
                changed = original_stdout.replace(before, after)
                stdout.write_bytes(changed)
                # Matching file digest alone cannot admit failed or skipped stdout.
                proof.write_bytes(reference.encoded(json.loads(original) |
                                  {"stdout_digest": reference.digest(changed)}))
                with self.assertRaisesRegex(ValueError, MAC):
                    self.aggregate(report)
                self.assertFalse(report.exists())
                stdout.write_bytes(original_stdout)
                proof.write_bytes(original)

    def test_musl_cannot_use_gnu_receipt(self):
        self.receipts()
        gnu = self.root / f"stage5e-{GNU}" / "receipt.json"
        musl = self.root / f"stage5e-{MUSL}" / "receipt.json"
        musl.write_bytes(gnu.read_bytes())
        with self.assertRaisesRegex(ValueError, MUSL):
            self.aggregate(self.root / "report.json")

    def test_numeric_booleans_cannot_qualify_or_survive_aggregation(self):
        self.receipts()
        report = self.root / "report.json"
        directory = self.root / f"stage5e-{WIN}"
        _, rpc = reference.rpc_requests()
        wrong_rpc = [{**reply, "shm": 0} for reply in rpc]
        wrong_windows = [{key: 1 for key in reference.WINDOWS_PROBE}]
        for name, invalid, message in [
            ("rpc", wrong_rpc, "unexpected reference RPC replies"),
            ("native_windows", wrong_windows, "missing native Windows proof"),
        ]:
            with self.subTest(name=name):
                self.aggregate(report)
                path = directory / f"{name}.stdout"
                original = path.read_bytes()
                path.write_bytes(b"".join(map(reference.frame, invalid)))
                with self.assertRaisesRegex(ValueError, WIN):
                    self.aggregate(report)
                self.assertFalse(report.exists())

                def run(arguments, **kwargs):
                    mode = {"--approve-sync": "rpc", "--probe": "network",
                            "--native-probe": "native_windows"}[arguments[2]]
                    stdout = (directory / f"{mode}.stdout").read_bytes()
                    return subprocess.CompletedProcess(arguments, 0, stdout, b"")

                # This fixture checks refusal only. It never qualifies a native runner.
                receipt = directory / "receipt.json"
                prior_receipt = receipt.read_bytes()
                with (patch.object(reference.platform, "system", return_value="Windows"),
                      patch.object(reference.platform, "machine", return_value="AMD64"),
                      patch.object(reference.socket, "socket") as socket,
                      patch.object(reference.socket, "create_connection"),
                      patch.object(reference.subprocess, "run", side_effect=run)):
                    socket.return_value.__enter__.return_value.getsockname.return_value = ("127.0.0.1", 1)
                    with self.assertRaisesRegex(ValueError, message):
                        reference.qualify(WIN, self.bin / "fixture-host", directory, REVISION)
                self.assertIs(reference.unique_json(receipt.read_bytes())["qualified"], False)
                receipt.write_bytes(prior_receipt)
                path.write_bytes(original)

    def test_aggregator_requires_the_exact_package_bytes(self):
        self.receipts()
        directory = self.root / f"stage5e-{GNU}"
        package = directory / "bundle.zip"
        with zipfile.ZipFile(package, "a") as archive:
            archive.comment = b"different package bytes with identical members"
        reference.verify_bundle(GNU, package, reference.digest(package.read_bytes()))
        report = self.root / "report.json"
        with self.assertRaisesRegex(ValueError, f"{GNU}: .*bundle digest mismatch"):
            self.aggregate(report)
        self.assertFalse(report.exists())

    def test_self_consistent_replacement_cannot_change_locked_worker(self):
        self.receipts()
        report = self.root / "report.json"
        self.aggregate(report)
        directory = self.root / f"stage5e-{GNU}"
        package = directory / "bundle.zip"
        receipt_path = directory / "receipt.json"
        receipt = reference.unique_json(receipt_path.read_bytes())
        package.unlink()
        substitute = b"self-consistent substitute"
        (self.bin / "issue-sync-ref").write_bytes(substitute)
        receipt["package_digest"] = self.bundle(GNU, package)
        receipt["worker_digest"] = reference.digest(substitute)
        receipt_path.write_bytes(reference.encoded(receipt))
        with self.assertRaisesRegex(ValueError, "worker differs from locked artifact"):
            self.aggregate(report)
        self.assertFalse(report.exists())

    def test_aggregate_requires_exact_approved_package_manifest_and_targets(self):
        self.receipts()
        report = self.root / "report.json"
        entries = self.approve()
        for invalid in [
            {"entries": entries[:-1]},
            {"entries": entries[:-1] + [entries[0]]},
            {"entries": entries + [{**entries[0], "arch": "aarch64"}]},
            {"manifest_digest": reference.digest(b"other manifest")},
            {"package": "@ext/other@1"},
        ]:
            with self.subTest(invalid=invalid):
                self.approve()
                self.aggregate(report)
                self.approve(**invalid)
                approved = self.lock.read_bytes()
                with self.assertRaisesRegex(ValueError, "reference approval"):
                    self.aggregate(report)
                self.assertFalse(report.exists())
                self.assertEqual(self.lock.read_bytes(), approved)

    def test_diagnostics_name_each_target_and_hide_receipt_and_lock_values(self):
        self.receipts()
        report = self.root / "report.json"
        self.aggregate(report)
        for target in reference.TARGETS:
            receipt = self.root / f"stage5e-{target}" / "receipt.json"
            value = reference.unique_json(receipt.read_bytes())
            value["revision"] = "fixture-private-value"
            receipt.write_bytes(reference.encoded(value))
        with self.assertRaises(ValueError) as refused:
            self.aggregate(report)
        for target in reference.TARGETS:
            self.assertIn(f"{target}: target evidence: native receipt: mismatched fields: revision",
                          str(refused.exception))
        self.assertNotIn("fixture-private-value", str(refused.exception))
        self.assertFalse(report.exists())
        bad_lock = b'{"schema":"afl-lock/1","closure":"fixture-private-value"}'
        self.lock.write_bytes(bad_lock)
        with self.assertRaises(ValueError) as refused:
            self.aggregate(report)
        self.assertIn("reference approval", str(refused.exception))
        self.assertNotIn("fixture-private-value", str(refused.exception))
        self.assertEqual(self.lock.read_bytes(), bad_lock)

    def test_aggregate_rejects_missing_and_unexpected_target_directories(self):
        self.receipts()
        report = self.root / "report.json"
        self.aggregate(report)
        target = self.root / f"stage5e-{WIN}"
        moved = target.with_name("stage5e-unexpected")
        target.rename(moved)
        with self.assertRaisesRegex(ValueError, f"missing: {WIN}; unexpected: 1"):
            self.aggregate(report)
        self.assertFalse(report.exists())
        moved.rename(target)
        moved.mkdir()
        with self.assertRaisesRegex(ValueError, "missing or unexpected target"):
            self.aggregate(report)

    def test_authoritative_verifier_rejection_never_publishes_report(self):
        self.receipts()
        report = self.root / "report.json"
        self.aggregate(report)
        with patch.object(reference.subprocess, "run") as verify:
            verify.return_value.returncode = 1
            with self.assertRaisesRegex(ValueError, "authoritative verifier"):
                reference.aggregate(self.root, REVISION, report, reference.MANIFEST,
                                    self.lock, self.root / "fixture-verifier")
        self.assertFalse(report.exists())

    def test_missing_approved_inputs_remove_prior_cli_output(self):
        self.receipts()
        report = self.root / "report.json"
        self.aggregate(report)
        result = subprocess.run(
            [sys.executable, "-I", reference.__file__, "aggregate", self.root, REVISION, report],
            capture_output=True, check=False,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"aggregation requires --manifest, --lock and --verifier", result.stderr)
        self.assertFalse(report.exists())


if __name__ == "__main__":
    unittest.main()
