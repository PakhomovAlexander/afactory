"""Bounded harness observations for gate logs, separate from check receipts."""
import hashlib
import json
import os
import re
import xml.etree.ElementTree as ET

MAX_JUNIT_BYTES = 16 * 1024 * 1024
MAX_ARGV_BYTES = 512 * 1024  # Encoded ASCII JSON, before escaping for the chunk envelope.
ARGV_FRAGMENT_BYTES = 3072
CASE_PAYLOAD_BYTES = 8000  # Allow room for the chunk envelope within an 8 KiB line.
MAX_CASE_CHUNKS = 256


def case_chunks(names):
    """Pack complete case rows in order; indicate any omissions through the retained count."""
    chunks, batch, size, retained = [], [], 0, 0
    for name in names:
        item = json.dumps(name, ensure_ascii=True)
        if len(item) > CASE_PAYLOAD_BYTES:
            continue
        if size + len(item) > CASE_PAYLOAD_BYTES:
            chunks.append(','.join(batch))
            if len(chunks) == MAX_CASE_CHUNKS:
                return chunks, retained
            batch, size = [], 0
        batch.append(item)
        size += len(item) + 1  # Include the delimiter when adding the next row.
        retained += 1
    if batch:
        chunks.append(','.join(batch))
    return chunks, retained


def record(command, exit_code, junit, *, selected=None, filtered=None, filtered_binaries=None):
    snapshot = os.getenv('AF_CHECK_SOURCE_SNAPSHOT', '')
    command_json = json.dumps(command, ensure_ascii=True)
    names = []
    counts = dict(passed=0, failed=0, skipped=0)
    state = 'missing'
    try:
        data = None
        if junit is not None:
            with junit.open('rb') as stream:
                data = stream.read(MAX_JUNIT_BYTES + 1)
        if data is not None and len(data) > MAX_JUNIT_BYTES:
            state = 'over_bound'
        elif data is not None:
            root = ET.fromstring(data)
            if root.tag not in ('testsuites', 'testsuite'):
                raise ValueError('not JUnit')
            for case in root.iter('testcase'):
                if not case.get('name'):
                    raise ValueError('unnamed test')
                outcome = ('failed' if any(case.find(tag) is not None for tag in ('failure', 'error'))
                           else 'skipped' if case.find('skipped') is not None else 'passed')
                counts[outcome] += 1
                names.append([case.get('classname', ''), case.get('name'), outcome])
            state = 'observed' if sum(counts.values()) else 'empty'
    except FileNotFoundError:
        pass
    except (OSError, ET.ParseError, ValueError):
        state, names = 'unreadable', []
    recorded = sum(counts.values()) if state in ('observed', 'empty') else None
    value = {
        'snapshot_id': snapshot if re.fullmatch(r'sha256:[0-9a-f]{64}', snapshot) else None,
        'argv': None,
        'argv_sha256': hashlib.sha256(command_json.encode()).hexdigest(),
        'exit_code': exit_code,
        'junit': state,
        'counts': counts if state in ('observed', 'empty') else None,
        'selected': selected,
        'selected_without_case': (selected - recorded if selected is not None
                                  and recorded is not None and selected >= recorded else None),
        'filtered_or_ignored': filtered,
        'filtered_binaries': filtered_binaries,
        'cases': [],
        'names_truncated': False,
        'assertions': 'unobserved',
    }
    # Keep small records self-contained. The overflow format leaves ample room in the
    # check's 64 MiB stream cap for diagnostics from both classes and existing reruns.
    argv_chunks = []
    if len(command_json) <= 3072:
        value['argv'] = command
    elif len(command_json) <= MAX_ARGV_BYTES:
        argv_chunks = [command_json[i:i + ARGV_FRAGMENT_BYTES]
                       for i in range(0, len(command_json), ARGV_FRAGMENT_BYTES)]
    if value['argv'] is None:
        value['argv_chunks'] = len(argv_chunks)
        value['argv_truncated'] = not argv_chunks

    chunks, retained = [], len(names)
    if len(names) <= 64 and len(json.dumps(names, ensure_ascii=True)) <= 3072:
        value['cases'] = names
    else:
        chunks, retained = case_chunks(names)
        value['case_chunks'] = len(chunks)
        value['names_truncated'] = retained < len(names)

    print('test evidence ' + json.dumps(value, sort_keys=True), flush=True)
    for index, fragment in enumerate(argv_chunks):
        print('test-evidence-chunk ' + json.dumps({'index': index, 'argv_json': fragment}),
              flush=True)
    for index, payload in enumerate(chunks):
        print(f'test-evidence-chunk {{"index": {index}, "cases": [{payload}]}}', flush=True)
