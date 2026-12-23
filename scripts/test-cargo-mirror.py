#!/usr/bin/env python3
"""Unit and contract tests for scripts/cargo-mirror.py, cargo-cache/action.yml,
cargo-mirror-warm.yml, and pre-baked Linux/macOS image definitions (Blocker B5)."""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
MIRROR_SCRIPT = ROOT / "scripts" / "cargo-mirror.py"
CARGO_CACHE_ACTION = ROOT / ".github" / "actions" / "cargo-cache" / "action.yml"
MIRROR_WORKFLOW = ROOT / ".github" / "workflows" / "cargo-mirror-warm.yml"
DOCKERFILE = ROOT / "scripts" / "performance" / "images" / "Dockerfile"
PERF_IMAGES_WORKFLOW = ROOT / ".github" / "workflows" / "performance-images.yml"
PACKER_TEMPLATE = ROOT / "scripts" / "macos-image" / "packer.pkr.hcl"
MACOS_PROVISION = ROOT / "scripts" / "macos-image" / "provision.sh"
PIN_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$")


def _minisign_keygen_flags() -> list[str]:
    proc = subprocess.run(["minisign", "-v"], capture_output=True, text=True, timeout=10)
    match = re.search(r"minisign\s+(\d+)\.", proc.stdout + proc.stderr)
    # minisign >=0.12 defaults to ed25519; older versions accept plain -G -W.
    _ = match
    return ["-G", "-W"]


def _generate_minisign_pair(directory: Path, prefix: str = "ci-mirror") -> tuple[Path, Path]:
    pub = directory / f"{prefix}.pub"
    sec = directory / f"{prefix}.key"
    subprocess.run(
        ["minisign", *_minisign_keygen_flags(), "-p", str(pub), "-s", str(sec)],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    return pub, sec


class CargoMirrorCliTest(unittest.TestCase):
    def setUp(self) -> None:
        if not shutil.which("minisign"):
            self.skipTest("minisign binary is required for signed mirror tests")
        self._tmp = tempfile.TemporaryDirectory(prefix="af-cargo-mirror-test-")
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)

        # Fake repo checkout with both root Cargo.lock and scripts/vendor/devrec/Cargo.lock.
        self.repo = self.tmp / "repo"
        (self.repo / "scripts" / "vendor" / "devrec").mkdir(parents=True)
        (self.repo / "Cargo.lock").write_text('# root lock v1\nversion = 3\n', encoding="utf-8")
        (self.repo / "scripts" / "vendor" / "devrec" / "Cargo.lock").write_text(
            '# devrec lock v1\nversion = 3\n', encoding="utf-8"
        )
        (self.repo / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "1.88.0"\n', encoding="utf-8"
        )

        # Fake populated Cargo home.
        self.cargo_home = self.tmp / "cargo-home"
        (self.cargo_home / "registry" / "index" / "crates.io").mkdir(parents=True)
        (self.cargo_home / "registry" / "cache" / "crates.io").mkdir(parents=True)
        (self.cargo_home / "git" / "db" / "demo").mkdir(parents=True)
        (self.cargo_home / "registry" / "index" / "crates.io" / "config.json").write_text(
            '{"dl":"https://static.crates.io/crates"}\n', encoding="utf-8"
        )
        (self.cargo_home / "registry" / "cache" / "crates.io" / "serde-1.0.0.crate").write_bytes(
            b"fake-crate-bytes-root"
        )
        (self.cargo_home / "git" / "db" / "demo" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")

        self.keys_dir = self.tmp / "keys"
        self.keys_dir.mkdir()
        self.pub, self.sec = _generate_minisign_pair(self.keys_dir, "mirror")
        self.bundle = self.tmp / "bundle"

    def _run_mirror(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, "-I", str(MIRROR_SCRIPT), *args],
            capture_output=True,
            text=True,
            timeout=30,
        )

    def _build_and_sign(self) -> None:
        r1 = self._run_mirror(
            "build-manifest",
            "--cargo-home", str(self.cargo_home),
            "--bundle-dir", str(self.bundle),
            "--root", str(self.repo),
            "--os", "Linux",
            "--arch", "X64",
            "--targets", "x86_64-unknown-linux-gnu,x86_64-unknown-linux-musl",
        )
        self.assertEqual(r1.returncode, 0, r1.stderr)
        r2 = self._run_mirror(
            "sign",
            "--bundle-dir", str(self.bundle),
            "--secret-key", str(self.sec),
            "--pubkey", str(self.pub),
        )
        self.assertEqual(r2.returncode, 0, r2.stderr)

    def test_build_sign_verify_and_clean_install_roundtrip(self) -> None:
        self._build_and_sign()
        target_home = self.tmp / "restored-cargo-home"
        stale = target_home / "registry" / "cache" / "stale.crate"
        stale.parent.mkdir(parents=True)
        stale.write_bytes(b"stale-must-be-removed")

        res = self._run_mirror(
            "verify",
            "--bundle-dir", str(self.bundle),
            "--pubkey", str(self.pub),
            "--root", str(self.repo),
            "--os", "Linux",
            "--arch", "X64",
            "--install-into", str(target_home),
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(stale.exists(), "clean restore must purge stale registry files")
        self.assertEqual(
            (target_home / "registry" / "cache" / "crates.io" / "serde-1.0.0.crate").read_bytes(),
            b"fake-crate-bytes-root",
        )
        self.assertTrue((target_home / "git" / "db" / "demo" / "HEAD").is_file())

    def test_tampered_crate_signature_wrong_key_extra_file_and_lock_mismatch_fail_closed(self) -> None:
        self._build_and_sign()

        # 1. Wrong public key -> fatal.
        other_pub, _ = _generate_minisign_pair(self.keys_dir, "other")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(other_pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("signature verification failed", r.stderr)

        # 2. Tampered crate bytes -> fatal.
        crate = self.bundle / "cargo" / "registry" / "cache" / "crates.io" / "serde-1.0.0.crate"
        original = crate.read_bytes()
        crate.write_bytes(original + b"evil")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("checksum mismatch", r.stderr)
        crate.write_bytes(original)

        # 3. Extra unlisted file planted in bundle -> fatal.
        stray = self.bundle / "cargo" / "registry" / "cache" / "crates.io" / "injected.crate"
        stray.write_bytes(b"injected")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("file set mismatch", r.stderr)
        stray.unlink()

        # 4. Symlink planted in bundle -> fatal.
        link = self.bundle / "cargo" / "registry" / "cache" / "crates.io" / "link.crate"
        link.symlink_to(crate)
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("symlink", r.stderr)
        link.unlink()

        # 5. Root Cargo.lock changed -> fatal.
        root_lock = self.repo / "Cargo.lock"
        orig_root = root_lock.read_text(encoding="utf-8")
        root_lock.write_text(orig_root + "# mutated\n", encoding="utf-8")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("root_cargo_lock_sha256 mismatch", r.stderr)
        root_lock.write_text(orig_root, encoding="utf-8")

        # 6. DevRec Cargo.lock changed -> fatal.
        devrec_lock = self.repo / "scripts" / "vendor" / "devrec" / "Cargo.lock"
        orig_devrec = devrec_lock.read_text(encoding="utf-8")
        devrec_lock.write_text(orig_devrec + "# mutated\n", encoding="utf-8")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("devrec_cargo_lock_sha256 mismatch", r.stderr)
        devrec_lock.write_text(orig_devrec, encoding="utf-8")

        # 7. OS mismatch -> fatal.
        r = self._run_mirror(
            "verify",
            "--bundle-dir", str(self.bundle),
            "--pubkey", str(self.pub),
            "--root", str(self.repo),
            "--os", "macOS",
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("OS mismatch", r.stderr)


class CargoActionWorkflowAndImageContractTest(unittest.TestCase):
    def test_cargo_cache_action_declares_kind_and_enforces_mirror_modes(self) -> None:
        text = CARGO_CACHE_ACTION.read_text(encoding="utf-8")
        doc = yaml.safe_load(text)
        self.assertIn("kind", doc["inputs"])

        steps = doc["runs"]["steps"]
        mirror_restore = next(s for s in steps if s.get("id") == "mirror-restore")
        self.assertNotIn("restore-keys", mirror_restore["with"], "signed mirror lookup must be exact-key only")
        mirror_key = mirror_restore["with"]["key"]
        self.assertIn("hashFiles('Cargo.lock')", mirror_key)
        self.assertIn("hashFiles('scripts/vendor/devrec/Cargo.lock')", mirror_key)
        self.assertIn("hashFiles('rust-toolchain.toml')", mirror_key)

        reg_restore = next(s for s in steps if s.get("id") == "restore")
        self.assertIn("${{ inputs.kind }}", reg_restore["with"]["key"])
        self.assertIn("scripts/vendor/devrec/Cargo.lock", reg_restore["with"]["key"])
        reg_restore_keys = reg_restore["with"]["restore-keys"].strip().splitlines()
        self.assertEqual(len(reg_restore_keys), 1)
        self.assertIn("${{ inputs.kind }}", reg_restore_keys[0])

        # Exercise mirror-verify and save-guard shell steps directly.
        verify_script = next(s for s in steps if s.get("id") == "mirror-verify")["run"]
        save_guard_script = next(s for s in steps if s.get("id") == "save-guard")["run"]

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp)
            gh_out = p / "out"
            gh_env = p / "env"

            def run_verify(extra: dict[str, str]) -> tuple[subprocess.CompletedProcess[str], str, str]:
                gh_out.write_text("", encoding="utf-8")
                gh_env.write_text("", encoding="utf-8")
                env = {
                    **os.environ,
                    "GITHUB_OUTPUT": str(gh_out),
                    "GITHUB_ENV": str(gh_env),
                    "RUNNER_TEMP": str(p),
                    "MIRROR_ENABLED": "true",
                    "REQUIRE_MIRROR": "false",
                    "PUBKEY_PRESENT": "true",
                    "MIRROR_HIT": "false",
                    "MIRROR_PUBKEY": "crates/af/keys/ci-mirror.pub",
                    "RUNNER_OS_VAL": "Linux",
                    "RUNNER_ARCH_VAL": "X64",
                    **extra,
                }
                proc = subprocess.run(["bash", "-c", verify_script], cwd=ROOT, env=env, capture_output=True, text=True, timeout=15)
                return proc, gh_out.read_text(encoding="utf-8"), gh_env.read_text(encoding="utf-8")

            # Verified miss allows online fallback for dependency-changing PRs.
            proc, out, env_txt = run_verify({"MIRROR_HIT": "false"})
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("mirror_mode=verified-cache-miss-online-fallback", out)
            self.assertNotIn("CARGO_NET_OFFLINE=true", env_txt)

            # Strict mode fails closed on miss.
            proc, _, _ = run_verify({"MIRROR_HIT": "false", "REQUIRE_MIRROR": "true"})
            self.assertNotEqual(proc.returncode, 0)

            # Rollback switch AF_ENABLE_OFFLINE_MIRROR=false -> disabled.
            proc, out, _ = run_verify({"MIRROR_ENABLED": "false"})
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("mirror_mode=disabled", out)

            # Save guard refuses saving cargo-mirror-v1-* keys.
            gh_out.write_text("", encoding="utf-8")
            bad_save = subprocess.run(
                ["bash", "-c", save_guard_script],
                env={
                    **os.environ,
                    "GITHUB_OUTPUT": str(gh_out),
                    "PRIMARY_KEY": "cargo-mirror-v1-Linux-X64-abc",
                    "MATCHED_KEY": "",
                    "ALLOW_SAVE": "true",
                    "MIRROR_MODE": "verified-cache-miss-online-fallback",
                },
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertNotEqual(bad_save.returncode, 0)
            self.assertIn("Refusing to save non-registry key", bad_save.stderr)

    def test_cargo_mirror_warm_workflow_checks_both_manifests_offline(self) -> None:
        text = MIRROR_WORKFLOW.read_text(encoding="utf-8")
        doc = yaml.safe_load(text)
        on_block = doc.get(True) or doc.get("on")
        self.assertIn("schedule", on_block)
        self.assertIn("push", on_block)
        self.assertIn("Cargo.lock", on_block["push"]["paths"])
        self.assertIn("scripts/vendor/devrec/Cargo.lock", on_block["push"]["paths"])
        self.assertEqual(doc["jobs"]["warm"]["if"], "github.ref == 'refs/heads/main'")
        self.assertIn("cargo check --workspace --all-targets --locked --offline", text)
        self.assertIn("cargo check --manifest-path scripts/vendor/devrec/Cargo.toml --locked --offline", text)
        self.assertIn("persist-credentials: false", text)
        for line in text.splitlines():
            m = re.match(r"^\s*(?:- )?uses:\s*(\S+)", line)
            if m and not m.group(1).startswith("./"):
                self.assertRegex(m.group(1), PIN_RE)

    def test_prebaked_linux_and_macos_image_definitions_pin_exact_toolchain_versions(self) -> None:
        toolchain = re.search(
            r'channel = "([^"]+)"', (ROOT / "rust-toolchain.toml").read_text(encoding="utf-8")
        ).group(1)
        install_nextest = (ROOT / "scripts" / "install-nextest.sh").read_text(encoding="utf-8")
        nextest_ver = re.search(r"^version=([0-9.]+)$", install_nextest, re.M).group(1)
        linux_nextest_sha = re.search(
            r"Linux-x86_64\).*?digest=([0-9a-f]{64})", install_nextest, re.S
        ).group(1)
        macos_nextest_sha = re.search(
            r"Darwin-arm64\|Darwin-x86_64\).*?digest=([0-9a-f]{64})", install_nextest, re.S
        ).group(1)

        # Linux ci-linux stage in Dockerfile
        dockerfile = DOCKERFILE.read_text(encoding="utf-8")
        self.assertIn("FROM musl AS ci-linux", dockerfile)
        ci_stage = dockerfile.split("FROM musl AS ci-linux", 1)[1]
        for token in (
            f"cargo-nextest-{nextest_ver}",
            linux_nextest_sha,
            "sccache --version 0.19.0",
            "minisign",
            "bubblewrap",
            "apparmor-profiles",
            "openssh-client",
            "openssh-server",
            "qemu-user-static",
            f"rustc {toolchain} ",
        ):
            self.assertIn(token, ci_stage)

        # performance-images.yml builds and verifies ci-linux
        perf_img_doc = yaml.safe_load(PERF_IMAGES_WORKFLOW.read_text(encoding="utf-8"))
        self.assertIn("ci-linux", perf_img_doc["jobs"]["publish"]["strategy"]["matrix"]["recipe"])

        # macOS Packer template + provision.sh
        hcl = PACKER_TEMPLATE.read_text(encoding="utf-8")
        prov = MACOS_PROVISION.read_text(encoding="utf-8")
        self.assertIn("@sha256:[0-9a-f]{64}$", hcl)
        self.assertIn(f'default     = "{toolchain}"', hcl)
        self.assertIn(f'default     = "{nextest_ver}"', hcl)
        self.assertIn(macos_nextest_sha, hcl)
        self.assertIn('default     = "0.19.0"', hcl)
        self.assertIn('default     = "3.13"', hcl)
        self.assertIn("xcode-select -p", prov)
        self.assertIn("minisign -v", prov)
        self.assertIn(macos_nextest_sha, prov)

        # Verify provision.sh syntax with bash -n.
        proc = subprocess.run(["bash", "-n", str(MACOS_PROVISION)], capture_output=True, text=True, timeout=10)
        self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == "__main__":
    unittest.main()
