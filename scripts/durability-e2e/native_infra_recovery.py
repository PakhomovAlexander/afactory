"""Retain the real CLI and disposable broker evidence for lost create acknowledgement."""
import argparse
import json
import os
from pathlib import Path

from native_recovery import process
from native_smoke import new_trial, write_json


CASE = "infra-lost-create-acknowledgement"
FILTER = "binary_id(af::it) & test(=fleet::lifecycle_recovers_cross_client_with_cas_and_verified_retained_disk)"


def run(source):
    root = new_trial(prefix="af-infra-recovery-")
    log = root / "nextest.log"
    argv = ["cargo", "nextest", "--color", "never", "run", "--workspace", "--locked",
            "--profile", "ci", "-E", FILTER, "--success-output", "final"]
    with process(argv, log, cwd=source) as trial:
        code = trial.wait(timeout=900)
    if code:
        raise SystemExit(f"lifecycle case failed (nextest exit {code}); see {log}")
    prefix = "infra-recovery-evidence "
    records = [json.loads(line.removeprefix(prefix)) for line in
               map(str.strip, log.read_text().splitlines()) if line.startswith(prefix)]
    if len(records) != 1 or records[0].get("case") != CASE:
        raise SystemExit(f"expected exactly one lifecycle evidence record in {log}")
    write_json(root / "infra-recovery-summary.json", records[0])
    print(json.dumps(records[0]))


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    run(parser.parse_args().source.resolve())
