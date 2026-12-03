#!/usr/bin/env python3
"""Cheap, offline release contract preflight, independent of selected test classes.

The workspace version must explicitly select the current telemetry fixture contract.
The laboratory checks exactly its schemas; Rust publication schemas retain Rust parity tests.
Run after a version bump, before committing or publishing the release PR.
"""
import argparse
import hashlib
import json
import re
from pathlib import Path
import sys
import subprocess
import tempfile
import os

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts/performance'))
from perflab import af_wire, contracts, kernel_guard, telemetry_lab, toml_file  # noqa: E402
sys.path.insert(0, str(ROOT / 'scripts'))
import devrec_records  # noqa: E402


def declaration(root):
    selected = devrec_records.values(root, 'release-contract')
    if set(selected) != {'telemetry'} or set(selected['telemetry']) != {'contract', 'receipt'}:
        raise ValueError('invalid reviewed fixture selection')
    return selected['telemetry']


def check(root=ROOT, *, verify_bound=False, proposed=None):
    overhead = telemetry_lab.script_module(str(root / 'scripts/telemetry-overhead.py'))
    manifest = toml_file.loads((root / 'Cargo.toml').read_bytes(), 'Cargo.toml')
    version = manifest['workspace']['package']['version']
    raw = ((root / 'scripts/release-contract.json').read_bytes() if proposed is None
           else devrec_records.json_bytes(proposed))
    binding = kernel_guard._release_identity(raw)
    if binding['version'] != version:
        raise ValueError('%s is named by no fixture contract release declaration' % version)
    reviewed = declaration(root)
    if binding['schema'] == 'af.dev-release-contract/1':
        if verify_bound:
            raise ValueError('exact release validation requires a prepared release bound to its exact source')
        if {key: binding[key] for key in reviewed} != reviewed:
            raise ValueError('DevRec fixture selection differs from the published adoption contract')
    if (reviewed['contract'] != overhead.select_contract()
            or reviewed['receipt'] != overhead.CHECK_RECEIPT_CURRENT
            or overhead.CURRENT_CONTRACT != 'native-task-review@1'
            or overhead.CHECK_RECEIPT_CURRENT != 'af/TaskCheckReceipt@2'):
        raise ValueError('workspace release must explicitly select the current committed fixtures')
    directory = root / 'schemas'
    for family in dict.fromkeys(family for family, _ in af_wire.CONSTANTS):
        current = directory / af_wire.current_schema_filename(family)
        resource_version = current.stem.rsplit("-v", 1)[1]
        latest = max(directory.glob(f"{family}-v*.json"),
                     key=lambda path: int(path.stem.rsplit("-v", 1)[1]), default=None)
        if latest != current:
            raise ValueError(f"{current.name} differs from the latest published schema {latest}")
        document = json.loads(current.read_bytes())
        if document["$id"] != f"urn:af:schema:{family}:{resource_version}":
            raise ValueError(f"{current.name} differs from the schema resource identity")
        for field in ("schema", "version", "artifact"):
            value = af_wire.CONSTANTS.get((family, field))
            if value is None:
                continue
            if field == "artifact":
                # The title names the CAS artifact generation independently of its payload.
                matches = f'af/{document["title"].split()[0]}' == value
            else:
                matches = document["properties"][field]["const"] == value
            if not matches:
                raise ValueError(f"{current.name} differs from the Python wire identity")
    generated = contracts.schema_documents()
    names = contracts.lab_schema_names(directory)
    if names != sorted(generated):
        raise ValueError('lab schema ownership mismatch: missing %s; retired or unowned %s' % (
            sorted(set(generated) - set(names)), sorted(set(names) - set(generated))))
    for name, document in generated.items():
        rendered = (json.dumps(document, indent=2, ensure_ascii=False) + '\n').encode('utf-8')
        if (directory / name).read_bytes() != rendered:
            raise ValueError('%s is stale: run python3 scripts/performance/schemas.py --write' % name)
    if verify_bound and binding['capabilities'] != capabilities(root):
        raise ValueError('release contract capabilities differ from exact committed fixtures')
    return version


def capabilities(root):
    """Exact schema and fixture bytes, not a release range or inferred compatibility."""
    paths = sorted([*root.glob('schemas/*.json'),
                    *root.glob('fixtures/telemetry-bench/**/*')])
    digest = hashlib.sha256()
    for path in paths:
        if path.is_file():
            digest.update(str(path.relative_to(root)).encode() + b'\0' + path.read_bytes() + b'\0')
    return 'sha256:' + digest.hexdigest()


def source_identity(root):
    return subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()


def verify_clean_inputs(root):
    # Preparation may have bumped the manifest and lock. Capability and selection bytes
    # must still belong to the captured source rather than to an incidental checkout edit.
    protected = ('schemas', 'fixtures/telemetry-bench', devrec_records.RECORDS.as_posix(),
                 devrec_records.BASELINE.as_posix())
    paths = (*protected,
             'scripts/telemetry-overhead.py', 'scripts/performance/perflab')
    result = subprocess.check_output(
        ['git', 'status', '--porcelain=v1', '--untracked-files=all', '--', *paths],
        cwd=root, text=True)
    ignored = subprocess.check_output(
        ['git', 'ls-files', '--others', '--ignored', '--exclude-standard', '--', *protected],
        cwd=root, text=True)
    if result or ignored:
        raise ValueError('release capability or selection inputs differ from the captured source')


def prepare(root, source):
    manifest = toml_file.loads((root / 'Cargo.toml').read_bytes(), 'Cargo.toml')
    path = root / 'scripts/release-contract.json'
    previous = kernel_guard._release_identity(path.read_bytes())
    current = source_identity(root)
    if source != current:
        raise ValueError('preparation source must match the checked-out source commit')
    verify_clean_inputs(root)
    version = manifest['workspace']['package']['version']
    if version == kernel_guard.DEVREC_ADOPTION_VERSION:
        raise ValueError('release preparation must advance the DevRec adoption version')
    binding = {'schema': 'af.dev-release-contract/2', 'version': version,
               'source': source, 'capabilities': capabilities(root)}
    # Validate the reviewed selection and generated schemas before replacing the binding.
    check(root, proposed=binding, verify_bound=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=path.name + '.', delete=False) as stream:
        temporary = Path(stream.name)
        try:
            stream.write(devrec_records.json_bytes(binding))
            stream.flush()
            os.fsync(stream.fileno())
            temporary.chmod(path.stat().st_mode & 0o777)
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)
    return previous['version']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--prepare', metavar='SOURCE_SHA')
    parser.add_argument('--verify-bound', action='store_true')
    parser.add_argument('--json', action='store_true', help='print the complete current projection')
    args = parser.parse_args()
    try:
        if args.prepare:
            if not re.fullmatch('[0-9a-f]{40}', args.prepare):
                raise ValueError('preparation requires exact source SHA')
            prepare(ROOT, args.prepare)
        version = check(verify_bound=args.verify_bound or bool(args.prepare))
    except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
        print('release-contract: %s' % error, file=sys.stderr)
        return 1
    if args.json:
        binding = json.loads((ROOT / 'scripts/release-contract.json').read_bytes())
        projection = {'release_binding': binding, 'selection': declaration(ROOT),
                      'capabilities': capabilities(ROOT)}
        print(devrec_records.json_bytes(projection).decode(), end='')
        return 0
    print('release-contract: %s explicitly selects current telemetry fixtures; lab schemas match' % version)
    return 0


if __name__ == '__main__':
    sys.exit(main())
