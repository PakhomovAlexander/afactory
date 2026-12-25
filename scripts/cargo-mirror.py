#!/usr/bin/env python3
"""Signed offline Cargo dependency mirror builder and fail-closed verifier (Blocker B5).

Covers BOTH root `Cargo.lock` and `scripts/vendor/devrec/Cargo.lock` plus
`rust-toolchain.toml`, signing `cargo-bundle.sha256` with minisign and verifying
every file digest before enabling `CARGO_NET_OFFLINE=true`.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True

SCHEMA = "af.cargo-mirror-manifest/1"
BUNDLE_SUMS_NAME = "cargo-bundle.sha256"
BUNDLE_SIG_NAME = "cargo-bundle.sha256.minisig"
MANIFEST_NAME = "cargo-mirror-manifest.json"
CARGO_SUBDIRS: tuple[str, ...] = (
    "registry/index",
    "registry/cache",
    "git/db",
)
SUMS_LINE_RE = re.compile(r"^([0-9a-f]{64})  (.+)$")


class MirrorError(RuntimeError):
    """Fatal fail-closed error during mirror creation, signing, or verification."""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _lock_digests(root: Path) -> dict[str, str]:
    required = {
        "root_cargo_lock_sha256": root / "Cargo.lock",
        "devrec_cargo_lock_sha256": root / "scripts" / "vendor" / "devrec" / "Cargo.lock",
        "rust_toolchain_sha256": root / "rust-toolchain.toml",
    }
    out: dict[str, str] = {}
    for key, path in required.items():
        if not path.is_file():
            raise MirrorError(f"required repository input is missing: {path}")
        out[key] = sha256_file(path)
    return out


def compute_cache_key(
    root: Path,
    *,
    os_name: str,
    arch: str,
    pubkey: Path | None = None,
) -> str:
    digests = _lock_digests(root)
    parts = ["cargo-mirror-v1", os_name, arch]
    if pubkey is not None:
        if not pubkey.is_file():
            raise MirrorError(f"missing mirror verification public key: {pubkey}")
        parts.append(sha256_file(pubkey)[:16])
    parts.extend([
        digests["rust_toolchain_sha256"],
        digests["root_cargo_lock_sha256"],
        digests["devrec_cargo_lock_sha256"],
    ])
    return "-".join(parts)


def _validate_relpath(rel: str) -> Path:
    if not rel or rel.startswith("/") or rel.startswith("\\") or "\x00" in rel:
        raise MirrorError(f"invalid relative path in bundle checksums: {rel!r}")
    parts = Path(rel).parts
    if not parts or any(p in ("", ".", "..") for p in parts):
        raise MirrorError(f"path traversal rejected in bundle checksums: {rel!r}")
    normalized = "/".join(parts)
    if normalized != rel:
        raise MirrorError(f"non-canonical path in bundle checksums: {rel!r}")
    return Path(*parts)


def _walk_regular_files(base: Path) -> list[Path]:
    """Return sorted relative Paths of all regular files under `base`; reject symlinks/specials."""
    files: list[Path] = []
    if not base.exists():
        return files
    for dirpath, dirnames, filenames in os.walk(base, followlinks=False):
        dirnames.sort()
        filenames.sort()
        dp = Path(dirpath)
        for d in dirnames:
            full = dp / d
            st = full.lstat()
            if stat.S_ISLNK(st.st_mode):
                raise MirrorError(f"symlink directory forbidden in offline mirror: {full}")
        for name in filenames:
            full = dp / name
            st = full.lstat()
            if stat.S_ISLNK(st.st_mode):
                raise MirrorError(f"symlink file forbidden in offline mirror: {full}")
            if not stat.S_ISREG(st.st_mode):
                raise MirrorError(f"non-regular file forbidden in offline mirror: {full}")
            files.append(full.relative_to(base))
    files.sort(key=lambda p: p.as_posix())
    return files


def build_manifest(
    *,
    cargo_home: Path,
    bundle_dir: Path,
    root: Path,
    os_name: str,
    arch: str,
    targets: list[str],
) -> dict[str, Any]:
    """Copy clean Cargo cache trees into `bundle_dir` and emit manifest + cargo-bundle.sha256."""
    digests = _lock_digests(root)
    bundle_dir.mkdir(parents=True, exist_ok=True)
    cargo_dst = bundle_dir / "cargo"
    if cargo_dst.exists():
        shutil.rmtree(cargo_dst)
    cargo_dst.mkdir(parents=True)

    copied_files = 0
    total_bytes = 0
    for subdir in CARGO_SUBDIRS:
        src = cargo_home / subdir
        if not src.exists():
            continue
        for rel in _walk_regular_files(src):
            src_file = src / rel
            dst_file = cargo_dst / subdir / rel
            dst_file.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(src_file, dst_file)
            copied_files += 1
            total_bytes += dst_file.stat().st_size

    if copied_files == 0:
        raise MirrorError(f"no Cargo registry/git files found under {cargo_home}")

    manifest: dict[str, Any] = {
        "schema": SCHEMA,
        "os": os_name,
        "arch": arch,
        "targets": sorted(set(t.strip() for t in targets if t.strip())),
        "root_cargo_lock_sha256": digests["root_cargo_lock_sha256"],
        "devrec_cargo_lock_sha256": digests["devrec_cargo_lock_sha256"],
        "rust_toolchain_sha256": digests["rust_toolchain_sha256"],
        "file_count": copied_files,
        "total_bytes": total_bytes,
    }
    manifest_path = bundle_dir / MANIFEST_NAME
    manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    # Hash manifest + every copied file under cargo/ into cargo-bundle.sha256.
    sum_lines: list[str] = [f"{sha256_file(manifest_path)}  {MANIFEST_NAME}"]
    for rel in _walk_regular_files(cargo_dst):
        rel_posix = f"cargo/{rel.as_posix()}"
        sum_lines.append(f"{sha256_file(bundle_dir / rel_posix)}  {rel_posix}")
    sum_lines.sort(key=lambda line: line.split("  ", 1)[1])

    sums_path = bundle_dir / BUNDLE_SUMS_NAME
    sums_path.write_text("\n".join(sum_lines) + "\n", encoding="utf-8")
    return {
        **manifest,
        "bundle_sums_sha256": sha256_file(sums_path),
        "checksum_entries": len(sum_lines),
    }


def sign_bundle(
    *,
    bundle_dir: Path,
    secret_key: Path,
    pubkey: Path,
    trusted_comment: str | None = None,
) -> Path:
    """Sign `cargo-bundle.sha256` with minisign and immediately verify with `pubkey`."""
    sums_path = bundle_dir / BUNDLE_SUMS_NAME
    sig_path = bundle_dir / BUNDLE_SIG_NAME
    if not sums_path.is_file():
        raise MirrorError(f"missing {sums_path}")
    if not secret_key.is_file():
        raise MirrorError(f"missing minisign secret key: {secret_key}")
    if not pubkey.is_file():
        raise MirrorError(f"missing minisign public key: {pubkey}")

    comment = trusted_comment or f"af-cargo-mirror {sha256_file(sums_path)[:16]}"
    sign_cmd = [
        "minisign",
        "-S",
        "-W",
        "-s",
        str(secret_key),
        "-m",
        str(sums_path),
        "-x",
        str(sig_path),
        "-t",
        comment,
    ]
    proc = subprocess.run(sign_cmd, capture_output=True, text=True, timeout=60)
    if proc.returncode != 0:
        raise MirrorError(f"minisign signing failed (exit {proc.returncode}): {proc.stderr.strip()}")

    verify_cmd = [
        "minisign",
        "-V",
        "-q",
        "-m",
        str(sums_path),
        "-x",
        str(sig_path),
        "-p",
        str(pubkey),
    ]
    vproc = subprocess.run(verify_cmd, capture_output=True, text=True, timeout=60)
    if vproc.returncode != 0:
        raise MirrorError(f"minisign self-verification failed (exit {vproc.returncode}): {vproc.stderr.strip()}")
    return sig_path


def verify_bundle(
    *,
    bundle_dir: Path,
    pubkey: Path,
    root: Path,
    expected_os: str | None = None,
    expected_arch: str | None = None,
    install_into: Path | None = None,
) -> dict[str, Any]:
    """Fail-closed verification of a signed offline Cargo mirror bundle.

    Checks minisign signature, complete-set file digests (rejecting missing,
    corrupted, extra, or symlinked files), and exact lockfile/toolchain binding.
    """
    sums_path = bundle_dir / BUNDLE_SUMS_NAME
    sig_path = bundle_dir / BUNDLE_SIG_NAME
    manifest_path = bundle_dir / MANIFEST_NAME
    for req in (sums_path, sig_path, manifest_path):
        if not req.is_file():
            raise MirrorError(f"incomplete mirror bundle: missing {req.name}")
    if not pubkey.is_file():
        raise MirrorError(f"missing mirror verification public key: {pubkey}")

    # 1. Verify detached minisign signature before trusting any checksums or manifest.
    vproc = subprocess.run(
        [
            "minisign",
            "-V",
            "-q",
            "-m",
            str(sums_path),
            "-x",
            str(sig_path),
            "-p",
            str(pubkey),
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    if vproc.returncode != 0:
        raise MirrorError(f"mirror signature verification failed: {vproc.stderr.strip()}")

    # 2. Parse checksum list strictly and verify complete-set parity on disk.
    expected_hashes: dict[str, str] = {}
    for lineno, line in enumerate(sums_path.read_text(encoding="utf-8").splitlines(), start=1):
        match = SUMS_LINE_RE.match(line)
        if not match:
            raise MirrorError(f"malformed checksum line {lineno} in {BUNDLE_SUMS_NAME}")
        digest, rel = match.groups()
        _validate_relpath(rel)
        if rel in expected_hashes:
            raise MirrorError(f"duplicate path in {BUNDLE_SUMS_NAME}: {rel}")
        if rel != MANIFEST_NAME and not any(
            rel.startswith(f"cargo/{sub}/") for sub in CARGO_SUBDIRS
        ):
            raise MirrorError(
                f"unexpected path outside allowed cargo subdirs ({', '.join(CARGO_SUBDIRS)}) "
                f"in {BUNDLE_SUMS_NAME}: {rel}"
            )
        expected_hashes[rel] = digest

    if MANIFEST_NAME not in expected_hashes:
        raise MirrorError(f"{MANIFEST_NAME} is not covered by signed {BUNDLE_SUMS_NAME}")

    observed_files = {
        p.as_posix()
        for p in _walk_regular_files(bundle_dir)
        if p.as_posix() not in (BUNDLE_SUMS_NAME, BUNDLE_SIG_NAME)
    }
    expected_set = set(expected_hashes.keys())
    if observed_files != expected_set:
        missing = sorted(expected_set - observed_files)
        extra = sorted(observed_files - expected_set)
        raise MirrorError(
            f"mirror bundle file set mismatch (missing={missing[:5]}, extra={extra[:5]})"
        )

    # 3. Verify SHA-256 of every single file.
    for rel, expected_digest in sorted(expected_hashes.items()):
        actual_digest = sha256_file(bundle_dir / rel)
        if actual_digest != expected_digest:
            raise MirrorError(
                f"checksum mismatch for {rel}: expected {expected_digest}, got {actual_digest}"
            )

    # 4. Verify manifest metadata against exact current checkout lockfiles and toolchain.
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(manifest, dict) or manifest.get("schema") != SCHEMA:
        raise MirrorError(f"unsupported mirror manifest schema: {manifest.get('schema')!r}")

    digests = _lock_digests(root)
    for field in ("root_cargo_lock_sha256", "devrec_cargo_lock_sha256", "rust_toolchain_sha256"):
        if manifest.get(field) != digests[field]:
            raise MirrorError(
                f"mirror manifest {field} mismatch: bundle={manifest.get(field)!r}, checkout={digests[field]!r}"
            )
    if expected_os and manifest.get("os") != expected_os:
        raise MirrorError(f"mirror OS mismatch: bundle={manifest.get('os')!r}, runner={expected_os!r}")
    if expected_arch and manifest.get("arch") != expected_arch:
        raise MirrorError(f"mirror arch mismatch: bundle={manifest.get('arch')!r}, runner={expected_arch!r}")

    cargo_files = [rel for rel in expected_hashes if rel.startswith("cargo/")]
    if manifest.get("file_count") != len(cargo_files):
        raise MirrorError(
            f"mirror file_count mismatch: manifest={manifest.get('file_count')}, verified={len(cargo_files)}"
        )

    # 5. Optional clean restoration into target CARGO_HOME.
    if install_into is not None:
        if install_into.is_symlink():
            raise MirrorError(f"refusing to install offline mirror into symlink: {install_into}")
        install_into.mkdir(parents=True, exist_ok=True)
        if install_into.is_symlink() or not install_into.is_dir():
            raise MirrorError(f"install target is not a real directory: {install_into}")

        def _guard_no_symlinks(rel_path: str) -> None:
            cur = install_into
            for part in Path(rel_path).parts:
                cur = cur / part
                if cur.is_symlink():
                    raise MirrorError(f"refusing symlink in install target: {cur}")

        for subdir in (*CARGO_SUBDIRS, "registry/src", "git/checkouts"):
            _guard_no_symlinks(subdir)
            dst_sub = install_into / subdir
            if dst_sub.exists():
                if dst_sub.is_dir():
                    shutil.rmtree(dst_sub)
                else:
                    dst_sub.unlink()
        for rel in sorted(cargo_files):
            inner = rel[len("cargo/"):]
            _guard_no_symlinks(inner)
            dst = install_into / inner
            dst.parent.mkdir(parents=True, exist_ok=True)
            if dst.is_symlink():
                raise MirrorError(f"refusing symlink destination in install target: {dst}")
            shutil.copyfile(bundle_dir / rel, dst)

    return {
        "schema": SCHEMA,
        "verified": True,
        "file_count": len(cargo_files),
        "bundle_sums_sha256": sha256_file(sums_path),
        "root_cargo_lock_sha256": digests["root_cargo_lock_sha256"],
        "devrec_cargo_lock_sha256": digests["devrec_cargo_lock_sha256"],
        "rust_toolchain_sha256": digests["rust_toolchain_sha256"],
        "os": manifest.get("os"),
        "arch": manifest.get("arch"),
        "targets": manifest.get("targets", []),
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build, sign, and verify offline Cargo mirrors.")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_key = sub.add_parser("key", help="Print canonical cache key for current lockfiles")
    p_key.add_argument("--root", default=".", help="Repository root")
    p_key.add_argument("--os", required=True)
    p_key.add_argument("--arch", required=True)
    p_key.add_argument("--pubkey", default=None, help="Optional minisign public key to bind key rotation")

    p_build = sub.add_parser("build-manifest", help="Assemble clean mirror bundle + SHA256SUMS")
    p_build.add_argument("--cargo-home", required=True)
    p_build.add_argument("--bundle-dir", required=True)
    p_build.add_argument("--root", default=".")
    p_build.add_argument("--os", required=True)
    p_build.add_argument("--arch", required=True)
    p_build.add_argument("--targets", default="")

    p_sign = sub.add_parser("sign", help="Sign cargo-bundle.sha256 with minisign")
    p_sign.add_argument("--bundle-dir", required=True)
    p_sign.add_argument("--secret-key", required=True)
    p_sign.add_argument("--pubkey", required=True)
    p_sign.add_argument("--trusted-comment", default=None)

    p_verify = sub.add_parser("verify", help="Verify signed mirror bundle (fail-closed)")
    p_verify.add_argument("--bundle-dir", required=True)
    p_verify.add_argument("--pubkey", required=True)
    p_verify.add_argument("--root", default=".")
    p_verify.add_argument("--os", default=None)
    p_verify.add_argument("--arch", default=None)
    p_verify.add_argument("--install-into", default=None)

    args = parser.parse_args(argv)
    try:
        if args.cmd == "key":
            print(
                compute_cache_key(
                    Path(args.root),
                    os_name=args.os,
                    arch=args.arch,
                    pubkey=Path(args.pubkey) if args.pubkey else None,
                )
            )
        elif args.cmd == "build-manifest":
            result = build_manifest(
                cargo_home=Path(args.cargo_home),
                bundle_dir=Path(args.bundle_dir),
                root=Path(args.root),
                os_name=args.os,
                arch=args.arch,
                targets=[t for t in args.targets.split(",") if t.strip()],
            )
            print(json.dumps(result, indent=2, sort_keys=True))
        elif args.cmd == "sign":
            sig = sign_bundle(
                bundle_dir=Path(args.bundle_dir),
                secret_key=Path(args.secret_key),
                pubkey=Path(args.pubkey),
                trusted_comment=args.trusted_comment,
            )
            print(json.dumps({"signed": True, "signature": str(sig)}, sort_keys=True))
        elif args.cmd == "verify":
            result = verify_bundle(
                bundle_dir=Path(args.bundle_dir),
                pubkey=Path(args.pubkey),
                root=Path(args.root),
                expected_os=args.os,
                expected_arch=args.arch,
                install_into=Path(args.install_into) if args.install_into else None,
            )
            print(json.dumps(result, indent=2, sort_keys=True))
        return 0
    except (MirrorError, OSError, ValueError) as exc:
        sys.stderr.write(f"cargo-mirror error: {exc}\n")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
