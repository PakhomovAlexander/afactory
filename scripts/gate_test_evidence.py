"""Bounded harness observations for gate logs, separate from check receipts."""
import hashlib
import json
import os
import re
import xml.etree.ElementTree as ET

MAX_JUNIT_BYTES = 16 * 1024 * 1024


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
                name = [case.get('classname', ''), case.get('name'), outcome]
                if len(names) < 64 and len(json.dumps(name)) <= 512:
                    names.append(name)
            state = 'observed' if sum(counts.values()) else 'empty'
    except FileNotFoundError:
        pass
    except (OSError, ET.ParseError, ValueError):
        state, names = 'unreadable', []
    recorded = sum(counts.values()) if state in ('observed', 'empty') else None
    value = {
        'snapshot_id': snapshot if re.fullmatch(r'sha256:[0-9a-f]{64}', snapshot) else None,
        'argv': command if len(command_json) <= 8192 else None,
        'argv_sha256': hashlib.sha256(command_json.encode()).hexdigest(),
        'exit_code': exit_code,
        'junit': state,
        'counts': counts if state in ('observed', 'empty') else None,
        'selected': selected,
        'selected_without_case': (selected - recorded if selected is not None
                                  and recorded is not None and selected >= recorded else None),
        'filtered_or_ignored': filtered,
        'filtered_binaries': filtered_binaries,
        'cases': names,
        'names_truncated': state == 'observed' and len(names) < sum(counts.values()),
        'assertions': 'unobserved',
    }
    print('test evidence ' + json.dumps(value, sort_keys=True), flush=True)
