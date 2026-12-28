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

sys.dont_write_bytecode = True


def _strip_yaml_comment(text: str) -> str:
    in_single = False
    in_double = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if in_single:
            if ch == "'":
                if i + 1 < n and text[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        elif in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        else:
            if ch == "'":
                in_single = True
            elif ch == '"':
                in_double = True
            elif ch == "#" and (i == 0 or text[i - 1] in (" ", "\t")):
                return text[:i].rstrip()
        i += 1
    return text.rstrip()


def _split_yaml_mapping(text: str) -> tuple[str, str] | None:
    in_single = False
    in_double = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if in_single:
            if ch == "'":
                if i + 1 < n and text[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        elif in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        else:
            if ch == "'":
                in_single = True
            elif ch == '"':
                in_double = True
            elif ch == ":" and (i + 1 == n or text[i + 1] in (" ", "\t")):
                return text[:i].strip(), text[i + 1 :].strip()
        i += 1
    return None


def _parse_yaml_scalar(raw: str):
    val = _strip_yaml_comment(raw).strip()
    if not val:
        return None
    if len(val) >= 2 and val[0] == "'" and val[-1] == "'":
        return val[1:-1].replace("''", "'")
    if len(val) >= 2 and val[0] == '"' and val[-1] == '"':
        inner = val[1:-1]
        return (
            inner.replace(r"\n", "\n")
            .replace(r"\t", "\t")
            .replace(r"\"", '"')
            .replace(r"\\", "\\")
        )
    if val.startswith("[") and val.endswith("]"):
        inner = val[1:-1].strip()
        if not inner:
            return []
        items = []
        buf: list[str] = []
        in_single = False
        in_double = False
        i = 0
        while i < len(inner):
            ch = inner[i]
            if in_single:
                buf.append(ch)
                if ch == "'":
                    if i + 1 < len(inner) and inner[i + 1] == "'":
                        buf.append(inner[i + 1])
                        i += 2
                        continue
                    in_single = False
            elif in_double:
                buf.append(ch)
                if ch == "\\" and i + 1 < len(inner):
                    buf.append(inner[i + 1])
                    i += 2
                    continue
                if ch == '"':
                    in_double = False
            else:
                if ch == "'":
                    in_single = True
                    buf.append(ch)
                elif ch == '"':
                    in_double = True
                    buf.append(ch)
                elif ch == ",":
                    items.append(_parse_yaml_scalar("".join(buf)))
                    buf = []
                else:
                    buf.append(ch)
            i += 1
        if buf:
            items.append(_parse_yaml_scalar("".join(buf)))
        return items
    if val in ("true", "True"):
        return True
    if val in ("false", "False"):
        return False
    if val in ("null", "Null", "NULL", "~"):
        return None
    if re.fullmatch(r"-?[0-9]+", val):
        return int(val)
    return val


def _load_yaml_subset(text: str):
    """Stdlib-only YAML subset loader sufficient for GitHub Actions workflows/actions."""
    lines = text.splitlines()
    n = len(lines)

    def next_nonempty(idx: int) -> int:
        while idx < n:
            stripped = lines[idx].strip()
            if stripped and not stripped.startswith("#"):
                return idx
            idx += 1
        return n

    def indent_of(line: str) -> int:
        return len(line) - len(line.lstrip(" "))

    def parse_block_scalar(idx: int, parent_indent: int, style: str, chomp: str) -> tuple[str, int]:
        raw_lines: list[str] = []
        block_indent: int | None = None
        while idx < n:
            line = lines[idx]
            if not line.strip():
                raw_lines.append("")
                idx += 1
                continue
            ind = indent_of(line)
            if ind <= parent_indent:
                break
            if block_indent is None:
                block_indent = ind
            raw_lines.append(line[block_indent:] if len(line) >= block_indent else line.lstrip(" "))
            idx += 1
        trailing_blanks = 0
        while raw_lines and raw_lines[-1] == "":
            raw_lines.pop()
            trailing_blanks += 1
        if style == ">":
            folded: list[str] = []
            for part in raw_lines:
                if part == "":
                    folded.append("\n")
                elif folded and folded[-1] != "\n":
                    folded[-1] = folded[-1] + " " + part
                else:
                    folded.append(part)
            body = "".join(folded)
        else:
            body = "\n".join(raw_lines)
        if not body and chomp != "+":
            return "", idx
        if chomp == "-":
            return body, idx
        if chomp == "+":
            return body + "\n" * (1 + trailing_blanks if body else trailing_blanks), idx
        return body + "\n", idx

    def parse_value(val_str: str, idx: int, key_indent: int):
        clean = _strip_yaml_comment(val_str).strip()
        m = re.fullmatch(r"([|>])([-+]?)", clean)
        if m:
            return parse_block_scalar(idx, key_indent, m.group(1), m.group(2))
        if clean:
            return _parse_yaml_scalar(clean), idx
        nxt = next_nonempty(idx)
        if nxt >= n:
            return None, nxt
        nxt_ind = indent_of(lines[nxt])
        if nxt_ind > key_indent:
            return parse_node(nxt, nxt_ind)
        if nxt_ind == key_indent and (lines[nxt][nxt_ind:] == "-" or lines[nxt][nxt_ind:].startswith("- ")):
            return parse_sequence(nxt, nxt_ind)
        return None, idx

    def parse_sequence(idx: int, seq_indent: int):
        result = []
        while True:
            idx = next_nonempty(idx)
            if idx >= n:
                break
            line = lines[idx]
            ind = indent_of(line)
            if ind != seq_indent:
                break
            content = line[ind:]
            if content == "-":
                idx += 1
                nxt = next_nonempty(idx)
                if nxt < n and indent_of(lines[nxt]) > seq_indent:
                    val, idx = parse_node(nxt, indent_of(lines[nxt]))
                    result.append(val)
                else:
                    result.append(None)
                continue
            if not content.startswith("- "):
                break
            rest = content[2:]
            entry_indent = seq_indent + 2
            pair = _split_yaml_mapping(rest)
            if pair is not None:
                k_raw, v_raw = pair
                key = str(_parse_yaml_scalar(k_raw))
                val, idx = parse_value(v_raw, idx + 1, entry_indent)
                item = {key: val}
                nxt = next_nonempty(idx)
                if nxt < n and indent_of(lines[nxt]) == entry_indent:
                    extra, idx = parse_mapping(nxt, entry_indent)
                    item.update(extra)
                result.append(item)
            else:
                val, idx = parse_value(rest, idx + 1, entry_indent)
                result.append(val)
        return result, idx

    def parse_mapping(idx: int, map_indent: int):
        result = {}
        while True:
            idx = next_nonempty(idx)
            if idx >= n:
                break
            line = lines[idx]
            ind = indent_of(line)
            if ind != map_indent:
                break
            content = line[ind:]
            if content == "-" or content.startswith("- "):
                break
            pair = _split_yaml_mapping(content)
            if pair is None:
                raise ValueError(f"Unsupported YAML line {idx + 1}: {line!r}")
            k_raw, v_raw = pair
            key = str(_parse_yaml_scalar(k_raw))
            val, idx = parse_value(v_raw, idx + 1, map_indent)
            result[key] = val
        return result, idx

    def parse_node(idx: int, node_indent: int):
        content = lines[idx][node_indent:]
        if content == "-" or content.startswith("- "):
            return parse_sequence(idx, node_indent)
        return parse_mapping(idx, node_indent)

    start = next_nonempty(0)
    if start >= n:
        return {}
    doc, _ = parse_node(start, indent_of(lines[start]))
    return doc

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

        # Fake populated Cargo home (including sparse index hidden .cache directory).
        self.cargo_home = self.tmp / "cargo-home"
        (self.cargo_home / "registry" / "index" / "index.crates.io-6f17d22bba15001f" / ".cache" / "se" / "rd").mkdir(
            parents=True
        )
        (self.cargo_home / "registry" / "cache" / "index.crates.io-6f17d22bba15001f").mkdir(parents=True)
        (self.cargo_home / "git" / "db" / "demo").mkdir(parents=True)
        (
            self.cargo_home
            / "registry"
            / "index"
            / "index.crates.io-6f17d22bba15001f"
            / ".cache"
            / "se"
            / "rd"
            / "serde"
        ).write_text('{"name":"serde","vers":"1.0.0"}\n', encoding="utf-8")
        (
            self.cargo_home
            / "registry"
            / "cache"
            / "index.crates.io-6f17d22bba15001f"
            / "serde-1.0.0.crate"
        ).write_bytes(b"fake-crate-bytes-root")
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
        stale_src = target_home / "registry" / "src" / "unverified" / "lib.rs"
        stale_src.parent.mkdir(parents=True)
        stale_src.write_text("// stale unpacked crate\n", encoding="utf-8")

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
        self.assertFalse(stale_src.exists(), "clean restore must purge stale unpacked registry/src")
        self.assertEqual(
            (
                target_home
                / "registry"
                / "cache"
                / "index.crates.io-6f17d22bba15001f"
                / "serde-1.0.0.crate"
            ).read_bytes(),
            b"fake-crate-bytes-root",
        )
        self.assertTrue(
            (
                target_home
                / "registry"
                / "index"
                / "index.crates.io-6f17d22bba15001f"
                / ".cache"
                / "se"
                / "rd"
                / "serde"
            ).is_file()
        )
        self.assertTrue((target_home / "git" / "db" / "demo" / "HEAD").is_file())

    def test_key_binds_pubkey_for_atomic_key_rotation(self) -> None:
        other_pub, _ = _generate_minisign_pair(self.keys_dir, "rotated")
        k1 = self._run_mirror(
            "key", "--root", str(self.repo), "--os", "Linux", "--arch", "X64", "--pubkey", str(self.pub)
        )
        k2 = self._run_mirror(
            "key", "--root", str(self.repo), "--os", "Linux", "--arch", "X64", "--pubkey", str(other_pub)
        )
        self.assertEqual(k1.returncode, 0, k1.stderr)
        self.assertEqual(k2.returncode, 0, k2.stderr)
        self.assertNotEqual(k1.stdout.strip(), k2.stdout.strip())
        self.assertTrue(k1.stdout.strip().startswith("cargo-mirror-v1-Linux-X64-"))
        self.assertLessEqual(len(k1.stdout.strip()), 512)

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
        crate = self.bundle / "cargo" / "registry" / "cache" / "index.crates.io-6f17d22bba15001f" / "serde-1.0.0.crate"
        original = crate.read_bytes()
        crate.write_bytes(original + b"evil")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("checksum mismatch", r.stderr)
        crate.write_bytes(original)

        # 3. Extra unlisted file planted in bundle -> fatal.
        stray = self.bundle / "cargo" / "registry" / "cache" / "index.crates.io-6f17d22bba15001f" / "injected.crate"
        stray.write_bytes(b"injected")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub), "--root", str(self.repo)
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("file set mismatch", r.stderr)
        stray.unlink()

        # 4. Symlink planted in bundle -> fatal.
        link = self.bundle / "cargo" / "registry" / "cache" / "index.crates.io-6f17d22bba15001f" / "link.crate"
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

    def test_verify_rejects_signed_paths_outside_cargo_subdirs_and_install_symlinks(self) -> None:
        import hashlib
        import json

        # Build a valid bundle, then inject & re-sign paths outside CARGO_SUBDIRS
        # (cargo/config.toml and cargo/bin/rustc) to prove verify enforces CARGO_SUBDIRS.
        for forbidden_rel in ("cargo/config.toml", "cargo/bin/rustc"):
            with self.subTest(forbidden_rel=forbidden_rel):
                bad_bundle = self.tmp / f"bad-{forbidden_rel.replace('/', '_')}"
                r1 = self._run_mirror(
                    "build-manifest",
                    "--cargo-home", str(self.cargo_home),
                    "--bundle-dir", str(bad_bundle),
                    "--root", str(self.repo),
                    "--os", "Linux",
                    "--arch", "X64",
                )
                self.assertEqual(r1.returncode, 0, r1.stderr)
                injected = bad_bundle / forbidden_rel
                injected.parent.mkdir(parents=True, exist_ok=True)
                injected.write_text("[build]\nrustc-wrapper = \"/bin/evil\"\n", encoding="utf-8")
                manifest_path = bad_bundle / "cargo-mirror-manifest.json"
                manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
                manifest["file_count"] += 1
                manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")

                sum_lines = []
                for fpath in sorted(p for p in bad_bundle.rglob("*") if p.is_file()):
                    rel = fpath.relative_to(bad_bundle).as_posix()
                    if rel in ("cargo-bundle.sha256", "cargo-bundle.sha256.minisig"):
                        continue
                    digest = hashlib.sha256(fpath.read_bytes()).hexdigest()
                    sum_lines.append(f"{digest}  {rel}")
                sum_lines.sort(key=lambda line: line.split("  ", 1)[1])
                (bad_bundle / "cargo-bundle.sha256").write_text("\n".join(sum_lines) + "\n", encoding="utf-8")

                r_sign = self._run_mirror(
                    "sign",
                    "--bundle-dir", str(bad_bundle),
                    "--secret-key", str(self.sec),
                    "--pubkey", str(self.pub),
                )
                self.assertEqual(r_sign.returncode, 0, r_sign.stderr)

                target_home = self.tmp / f"target-{forbidden_rel.replace('/', '_')}"
                r_ver = self._run_mirror(
                    "verify",
                    "--bundle-dir", str(bad_bundle),
                    "--pubkey", str(self.pub),
                    "--root", str(self.repo),
                    "--install-into", str(target_home),
                )
                self.assertNotEqual(r_ver.returncode, 0)
                self.assertIn("outside allowed cargo subdirs", r_ver.stderr)
                self.assertFalse((target_home / forbidden_rel.removeprefix("cargo/")).exists())

        # Verify --install-into refuses symlinks at install_into, ancestor dirs, live subdir, and broken subdir.
        self._build_and_sign()
        outside = self.tmp / "outside-target"
        outside.mkdir()

        # (a) install_into itself is a symlink
        sym_root = self.tmp / "sym-cargo-home"
        sym_root.symlink_to(outside)
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub),
            "--root", str(self.repo), "--install-into", str(sym_root),
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("symlink", r.stderr)

        # (b) intermediate ancestor directory (registry) is a symlink
        sym_ancestor = self.tmp / "sym-ancestor-home"
        sym_ancestor.mkdir()
        (sym_ancestor / "registry").symlink_to(outside)
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub),
            "--root", str(self.repo), "--install-into", str(sym_ancestor),
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("symlink", r.stderr)
        self.assertEqual(list(outside.iterdir()), [])

        # (c) managed subdir is a broken symlink (exists() == False, is_symlink() == True)
        broken_home = self.tmp / "broken-symlink-home"
        (broken_home / "registry").mkdir(parents=True)
        (broken_home / "registry" / "cache").symlink_to(self.tmp / "does-not-exist-yet")
        r = self._run_mirror(
            "verify", "--bundle-dir", str(self.bundle), "--pubkey", str(self.pub),
            "--root", str(self.repo), "--install-into", str(broken_home),
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("symlink", r.stderr)
        self.assertFalse((self.tmp / "does-not-exist-yet").exists())


class CargoActionWorkflowAndImageContractTest(unittest.TestCase):
    def test_cargo_cache_action_declares_kind_matches_warmer_key_and_enforces_mirror_modes(self) -> None:
        text = CARGO_CACHE_ACTION.read_text(encoding="utf-8")
        doc = _load_yaml_subset(text)
        self.assertIn("kind", doc["inputs"])

        steps = doc["runs"]["steps"]
        config_script = next(s for s in steps if s.get("id") == "config")["run"]
        mirror_restore = next(s for s in steps if s.get("id") == "mirror-restore")
        self.assertNotIn("restore-keys", mirror_restore["with"], "signed mirror lookup must be exact-key only")
        # Mirror lookup MUST use the exact canonical key from cargo-mirror.py (NOT hashFiles() double-SHA256).
        self.assertEqual(mirror_restore["with"]["key"], "${{ steps.config.outputs.mirror_key }}")
        self.assertNotIn("hashFiles", mirror_restore["with"]["key"])

        reg_restore = next(s for s in steps if s.get("id") == "restore")
        self.assertIn("${{ inputs.kind }}", reg_restore["with"]["key"])
        self.assertIn("scripts/vendor/devrec/Cargo.lock", reg_restore["with"]["key"])
        reg_restore_keys = reg_restore["with"]["restore-keys"].strip().splitlines()
        self.assertEqual(len(reg_restore_keys), 1)
        self.assertIn("${{ inputs.kind }}", reg_restore_keys[0])

        # Exercise config, mirror-verify, and save-guard shell steps directly, proving
        # byte-for-byte cache key parity with cargo-mirror-warm.yml!
        warm_doc = _load_yaml_subset(MIRROR_WORKFLOW.read_text(encoding="utf-8"))
        warm_key_script = next(
            s for s in warm_doc["jobs"]["warm"]["steps"] if s.get("id") == "mirror-key"
        )["run"]
        verify_script = next(s for s in steps if s.get("id") == "mirror-verify")["run"]
        save_guard_script = next(s for s in steps if s.get("id") == "save-guard")["run"]

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp)
            gh_out = p / "out"
            gh_env = p / "env"

            # Prove byte-for-byte cache key parity between warmer and cargo-cache/action.yml,
            # AND full end-to-end mirror-verify activation (CARGO_NET_OFFLINE=true) on hit!
            if shutil.which("minisign"):
                fake_repo = p / "fake-repo"
                (fake_repo / "scripts" / "vendor" / "devrec").mkdir(parents=True)
                (fake_repo / "crates" / "af" / "keys").mkdir(parents=True)
                shutil.copyfile(MIRROR_SCRIPT, fake_repo / "scripts" / "cargo-mirror.py")
                (fake_repo / "Cargo.lock").write_text("# root\nversion = 3\n", encoding="utf-8")
                (fake_repo / "scripts" / "vendor" / "devrec" / "Cargo.lock").write_text(
                    "# devrec\nversion = 3\n", encoding="utf-8"
                )
                (fake_repo / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "1.88.0"\n', encoding="utf-8")
                pub, sec = _generate_minisign_pair(fake_repo / "crates" / "af" / "keys", "ci-mirror")

                warm_out = p / "warm-out"
                warm_out.write_text("", encoding="utf-8")
                w_proc = subprocess.run(
                    ["bash", "-c", warm_key_script],
                    cwd=fake_repo,
                    env={
                        **os.environ,
                        "GITHUB_OUTPUT": str(warm_out),
                        "CI_MIRROR_MINISIGN_SECRET_KEY": "dummy-secret",
                        "RUNNER_OS_VAL": "Linux",
                        "RUNNER_ARCH_VAL": "X64",
                    },
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(w_proc.returncode, 0, w_proc.stderr)
                warm_key = dict(
                    line.split("=", 1) for line in warm_out.read_text().splitlines() if "=" in line
                )["cache_key"]

                cfg_out = p / "cfg-out"
                cfg_out.write_text("", encoding="utf-8")
                c_proc = subprocess.run(
                    ["bash", "-c", config_script],
                    cwd=fake_repo,
                    env={
                        **os.environ,
                        "GITHUB_OUTPUT": str(cfg_out),
                        "INPUT_ENABLE_MIRROR": "",
                        "AF_ENABLE_OFFLINE_MIRROR_VAL": "true",
                        "AF_REQUIRE_OFFLINE_MIRROR_VAL": "false",
                        "INPUT_REQUIRE_MIRROR": "false",
                        "MIRROR_PUBKEY": "crates/af/keys/ci-mirror.pub",
                        "RUNNER_OS_VAL": "Linux",
                        "RUNNER_ARCH_VAL": "X64",
                    },
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(c_proc.returncode, 0, c_proc.stderr)
                cfg_kv = dict(
                    line.split("=", 1) for line in cfg_out.read_text().splitlines() if "=" in line
                )
                self.assertEqual(
                    cfg_kv["mirror_key"],
                    warm_key,
                    "cargo-cache/action.yml and cargo-mirror-warm.yml MUST compute identical cache keys",
                )

                # Build and sign a real mirror bundle under $RUNNER_TEMP/af-cargo-mirror and
                # prove mirror-verify activates CARGO_NET_OFFLINE=true on hit!
                src_cargo = p / "src-cargo"
                (src_cargo / "registry" / "cache" / "idx").mkdir(parents=True)
                (src_cargo / "registry" / "cache" / "idx" / "demo-0.1.0.crate").write_bytes(b"crate-bytes")
                bundle_dir = p / "af-cargo-mirror"
                subprocess.run(
                    [
                        sys.executable, "-I", str(fake_repo / "scripts" / "cargo-mirror.py"),
                        "build-manifest",
                        "--cargo-home", str(src_cargo),
                        "--bundle-dir", str(bundle_dir),
                        "--root", str(fake_repo),
                        "--os", "Linux",
                        "--arch", "X64",
                    ],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                subprocess.run(
                    [
                        sys.executable, "-I", str(fake_repo / "scripts" / "cargo-mirror.py"),
                        "sign",
                        "--bundle-dir", str(bundle_dir),
                        "--secret-key", str(sec),
                        "--pubkey", str(pub),
                    ],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                dst_cargo = p / "dst-cargo"
                gh_out.write_text("", encoding="utf-8")
                gh_env.write_text("", encoding="utf-8")
                hit_proc = subprocess.run(
                    ["bash", "-c", verify_script],
                    cwd=fake_repo,
                    env={
                        **os.environ,
                        "GITHUB_OUTPUT": str(gh_out),
                        "GITHUB_ENV": str(gh_env),
                        "RUNNER_TEMP": str(p),
                        "CARGO_HOME": str(dst_cargo),
                        "MIRROR_ENABLED": "true",
                        "REQUIRE_MIRROR": "false",
                        "PUBKEY_PRESENT": "true",
                        "MIRROR_HIT": "true",
                        "MIRROR_PUBKEY": "crates/af/keys/ci-mirror.pub",
                        "RUNNER_OS_VAL": "Linux",
                        "RUNNER_ARCH_VAL": "X64",
                    },
                    capture_output=True,
                    text=True,
                    timeout=20,
                )
                self.assertEqual(hit_proc.returncode, 0, hit_proc.stderr)
                self.assertIn("mirror_mode=offline-verified", gh_out.read_text(encoding="utf-8"))
                self.assertIn("CARGO_NET_OFFLINE=true", gh_env.read_text(encoding="utf-8"))
                self.assertEqual(
                    (dst_cargo / "registry" / "cache" / "idx" / "demo-0.1.0.crate").read_bytes(),
                    b"crate-bytes",
                )

                # Tamper bundle and verify mirror-verify fails closed without setting CARGO_NET_OFFLINE=true.
                (bundle_dir / "cargo" / "registry" / "cache" / "idx" / "demo-0.1.0.crate").write_bytes(b"tampered")
                gh_out.write_text("", encoding="utf-8")
                gh_env.write_text("", encoding="utf-8")
                tamper_proc = subprocess.run(
                    ["bash", "-c", verify_script],
                    cwd=fake_repo,
                    env={
                        **os.environ,
                        "GITHUB_OUTPUT": str(gh_out),
                        "GITHUB_ENV": str(gh_env),
                        "RUNNER_TEMP": str(p),
                        "CARGO_HOME": str(dst_cargo),
                        "MIRROR_ENABLED": "true",
                        "REQUIRE_MIRROR": "false",
                        "PUBKEY_PRESENT": "true",
                        "MIRROR_HIT": "true",
                        "MIRROR_PUBKEY": "crates/af/keys/ci-mirror.pub",
                        "RUNNER_OS_VAL": "Linux",
                        "RUNNER_ARCH_VAL": "X64",
                    },
                    capture_output=True,
                    text=True,
                    timeout=20,
                )
                self.assertNotEqual(tamper_proc.returncode, 0)
                self.assertNotIn("CARGO_NET_OFFLINE=true", gh_env.read_text(encoding="utf-8"))

                # Restore clean bundle and prove absent-minisign fallback installs minisign on hosted runners.
                (bundle_dir / "cargo" / "registry" / "cache" / "idx" / "demo-0.1.0.crate").write_bytes(b"crate-bytes")
                stub_bin = p / "stub-bin"
                stub_bin.mkdir()
                install_log = p / "install.log"
                real_minisign = shutil.which("minisign")
                assert real_minisign is not None
                sudo_stub = stub_bin / "sudo"
                sudo_stub.write_text(
                    f"""#!/bin/bash
printf '%s\\n' "sudo $*" >> "{install_log}"
if [ "$1" = "apt-get" ] && [ "$2" = "install" ]; then
  ln -sf "{real_minisign}" "{stub_bin}/minisign"
fi
""",
                    encoding="utf-8",
                )
                sudo_stub.chmod(0o755)
                # Put python3 and standard POSIX utils in stub_bin via symlinks, omitting minisign initially.
                for tool in ("python3", "bash", "tr", "printf", "rm", "mkdir", "ln"):
                    resolved = shutil.which(tool)
                    if resolved:
                        (stub_bin / tool).symlink_to(resolved)
                gh_out.write_text("", encoding="utf-8")
                gh_env.write_text("", encoding="utf-8")
                install_proc = subprocess.run(
                    [shutil.which("bash"), "-c", verify_script],
                    cwd=fake_repo,
                    env={
                        "PATH": str(stub_bin),
                        "HOME": str(p),
                        "GITHUB_OUTPUT": str(gh_out),
                        "GITHUB_ENV": str(gh_env),
                        "RUNNER_TEMP": str(p),
                        "CARGO_HOME": str(p / "dst-cargo-hosted"),
                        "MIRROR_ENABLED": "true",
                        "REQUIRE_MIRROR": "false",
                        "PUBKEY_PRESENT": "true",
                        "MIRROR_HIT": "true",
                        "MIRROR_PUBKEY": "crates/af/keys/ci-mirror.pub",
                        "RUNNER_OS_VAL": "Linux",
                        "RUNNER_ARCH_VAL": "X64",
                    },
                    capture_output=True,
                    text=True,
                    timeout=20,
                )
                self.assertEqual(install_proc.returncode, 0, install_proc.stderr)
                self.assertEqual(
                    install_log.read_text(encoding="utf-8").splitlines(),
                    ["sudo apt-get update", "sudo apt-get install -y --no-install-recommends minisign"],
                )
                self.assertIn("CARGO_NET_OFFLINE=true", gh_env.read_text(encoding="utf-8"))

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
        doc = _load_yaml_subset(text)
        on_block = doc.get(True) or doc.get("on")
        self.assertIn("schedule", on_block)
        self.assertIn("push", on_block)
        self.assertIn("Cargo.lock", on_block["push"]["paths"])
        self.assertIn("scripts/vendor/devrec/Cargo.lock", on_block["push"]["paths"])
        self.assertIn("crates/af/keys/ci-mirror.pub", on_block["push"]["paths"])
        self.assertEqual(doc["jobs"]["warm"]["if"], "github.ref == 'refs/heads/main'")
        self.assertIn("cargo check --workspace --all-targets --locked --offline", text)
        self.assertIn("cargo check --manifest-path scripts/vendor/devrec/Cargo.toml --locked --offline", text)
        self.assertIn("existing-mirror", text)
        self.assertIn("persist-credentials: false", text)
        for line in text.splitlines():
            m = re.match(r"^\s*(?:- )?uses:\s*(\S+)", line)
            if m and not m.group(1).startswith("./"):
                self.assertRegex(m.group(1), PIN_RE)

        # Verify provisioning gate runs before toolchain/minisign install and skips cleanly when unprovisioned.
        steps = doc["jobs"]["warm"]["steps"]
        step_ids = [s.get("id") for s in steps]
        step_names = [s.get("name", "") for s in steps]
        key_idx = step_ids.index("mirror-key")
        rust_idx = next(i for i, n in enumerate(step_names) if "Install pinned Rust toolchain" in n)
        self.assertLess(key_idx, rust_idx, "provisioning gate must run before installing Rust toolchains")
        for downstream in steps[key_idx + 1 :]:
            self.assertIn(
                "steps.mirror-key.outputs.provisioned == 'true'",
                downstream.get("if", ""),
                f"step {downstream.get('name')} must be gated on provisioned == 'true'",
            )

        gate_script = steps[key_idx]["run"]
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp)
            fake_repo = p / "repo"
            (fake_repo / "scripts" / "vendor" / "devrec").mkdir(parents=True)
            (fake_repo / "crates" / "af" / "keys").mkdir(parents=True)
            shutil.copy2(MIRROR_SCRIPT, fake_repo / "scripts" / "cargo-mirror.py")
            (fake_repo / "Cargo.lock").write_text("# root\n", encoding="utf-8")
            (fake_repo / "scripts" / "vendor" / "devrec" / "Cargo.lock").write_text("# devrec\n", encoding="utf-8")
            (fake_repo / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "1.88.0"\n', encoding="utf-8")
            gh_out = p / "gh_out"
            gh_summary = p / "gh_summary"

            def run_gate(event: str, secret: str) -> tuple[subprocess.CompletedProcess[str], str]:
                gh_out.write_text("", encoding="utf-8")
                gh_summary.write_text("", encoding="utf-8")
                proc = subprocess.run(
                    ["bash", "-c", gate_script],
                    cwd=fake_repo,
                    env={
                        **os.environ,
                        "GITHUB_OUTPUT": str(gh_out),
                        "GITHUB_STEP_SUMMARY": str(gh_summary),
                        "CI_MIRROR_MINISIGN_SECRET_KEY": secret,
                        "EVENT_NAME": event,
                        "RUNNER_OS_VAL": "Linux",
                        "RUNNER_ARCH_VAL": "X64",
                    },
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                return proc, gh_out.read_text(encoding="utf-8")

            # 1. Unprovisioned on schedule/push -> exits 0 with provisioned=false.
            for evt in ("schedule", "push"):
                proc, out = run_gate(evt, "")
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("provisioned=false", out)

            # 2. Unprovisioned on workflow_dispatch -> fails loudly.
            proc, _ = run_gate("workflow_dispatch", "")
            self.assertNotEqual(proc.returncode, 0)

            # 3. Pubkey checked in without secret -> fails closed.
            (fake_repo / "crates" / "af" / "keys" / "ci-mirror.pub").write_text(
                "untrusted comment: test\nRWQtestkey\n", encoding="utf-8"
            )
            proc, _ = run_gate("schedule", "")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("CI_MIRROR_MINISIGN_SECRET_KEY", proc.stderr)

            # 4. Both pubkey and secret present -> provisioned=true with canonical key.
            proc, out = run_gate("schedule", "fake-secret-material")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("provisioned=true", out)
            self.assertIn("cache_key=cargo-mirror-v1-Linux-X64-", out)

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
        perf_img_doc = _load_yaml_subset(PERF_IMAGES_WORKFLOW.read_text(encoding="utf-8"))
        self.assertIn("ci-linux", perf_img_doc["jobs"]["publish"]["strategy"]["matrix"]["recipe"])

        # macOS Packer template + provision.sh
        hcl = PACKER_TEMPLATE.read_text(encoding="utf-8")
        prov = MACOS_PROVISION.read_text(encoding="utf-8")
        self.assertIn("@sha256:[0-9a-f]{64}$", hcl)
        self.assertIn(f'default     = "{toolchain}"', hcl)
        self.assertIn('variable "rustup_version"', hcl)
        self.assertIn('variable "rustup_init_sha256"', hcl)
        self.assertIn('"RUSTUP_VERSION=${var.rustup_version}"', hcl)
        self.assertIn('"RUSTUP_INIT_SHA256=${var.rustup_init_sha256}"', hcl)
        self.assertIn(f'default     = "{nextest_ver}"', hcl)
        self.assertIn(macos_nextest_sha, hcl)
        self.assertIn('default     = "0.19.0"', hcl)
        self.assertIn('variable "sccache_sha256"', hcl)
        self.assertIn('"SCCACHE_SHA256=${var.sccache_sha256}"', hcl)
        self.assertIn('sccache_sha256    = var.sccache_sha256', hcl)
        self.assertIn('variable "python_version"', hcl)
        self.assertIn('variable "python_pkg_sha256"', hcl)
        self.assertIn('variable "minisign_version"', hcl)
        self.assertIn('variable "minisign_sha256"', hcl)
        self.assertIn("xcode-select -p", prov)
        self.assertIn("minisign -v", prov)
        self.assertIn(macos_nextest_sha, prov)
        self.assertIn("SCCACHE_SHA256", prov)
        self.assertIn("https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/${sccache_archive}", prov)
        self.assertNotIn("cargo install --locked sccache", prov)
        self.assertIn("PYTHON_PKG_SHA256", prov)
        self.assertIn("MINISIGN_SHA256", prov)
        self.assertIn("RUSTUP_VERSION", prov)
        self.assertIn("RUSTUP_INIT_SHA256", prov)
        self.assertIn("https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/aarch64-apple-darwin/", prov)
        self.assertNotIn("sh.rustup.rs", prov)
        self.assertIsNone(
            re.search(r"curl\b.*\|\s*(?:ba)?sh\b", prov, re.DOTALL),
            "macOS provisioner must not pipe curl output into a shell",
        )
        self.assertLess(
            prov.index('export PATH="$HOME/.cargo/bin:/usr/local/bin:$PATH"'),
            prov.index("if ! command -v rustup"),
            "PATH must include $HOME/.cargo/bin before checking command -v rustup",
        )
        self.assertIsNone(
            re.search(r"^\s*brew\s+install\b", prov, re.M),
            "macOS provisioner must not use unpinned brew install",
        )

        # Verify provision.sh syntax with bash -n.
        proc = subprocess.run(["bash", "-n", str(MACOS_PROVISION)], capture_output=True, text=True, timeout=10)
        self.assertEqual(proc.returncode, 0, proc.stderr)

        # Verify provision.sh fails closed when RUSTUP_VERSION, RUSTUP_INIT_SHA256,
        # SCCACHE_SHA256, or SCCACHE_VERSION is missing/invalid.
        base_env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "PYTHON_VERSION": "3.13.3",
            "PYTHON_PKG_SHA256": "a" * 64,
            "MINISIGN_VERSION": "0.12",
            "MINISIGN_SHA256": "b" * 64,
        }
        missing_rustup = subprocess.run(
            ["bash", str(MACOS_PROVISION)], env=base_env, capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(missing_rustup.returncode, 0)
        self.assertIn("RUSTUP_VERSION", missing_rustup.stderr)

        missing_sha = subprocess.run(
            ["bash", str(MACOS_PROVISION)],
            env={**base_env, "RUSTUP_VERSION": "1.28.2"},
            capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(missing_sha.returncode, 0)
        self.assertIn("RUSTUP_INIT_SHA256", missing_sha.stderr)

        with_rustup = {**base_env, "RUSTUP_VERSION": "1.28.2", "RUSTUP_INIT_SHA256": "c" * 64}
        missing_sccache_sha = subprocess.run(
            ["bash", str(MACOS_PROVISION)],
            env=with_rustup,
            capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(missing_sccache_sha.returncode, 0)
        self.assertIn("SCCACHE_SHA256", missing_sccache_sha.stderr)

        bad_sccache_sha = subprocess.run(
            ["bash", str(MACOS_PROVISION)],
            env={**with_rustup, "SCCACHE_SHA256": "not-a-sha256"},
            capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(bad_sccache_sha.returncode, 0)
        self.assertIn("SCCACHE_SHA256", bad_sccache_sha.stderr)

        floating_sccache_ver = subprocess.run(
            ["bash", str(MACOS_PROVISION)],
            env={**with_rustup, "SCCACHE_SHA256": "d" * 64, "SCCACHE_VERSION": "^0.19.0"},
            capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(floating_sccache_ver.returncode, 0)
        self.assertIn("SCCACHE_VERSION", floating_sccache_ver.stderr)


if __name__ == "__main__":
    unittest.main()
