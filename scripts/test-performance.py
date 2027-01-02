#!/usr/bin/env python3
"""Run the performance laboratory's deterministic tests; they never run a benchmark."""
import argparse
import os
import sys
import unittest

sys.dont_write_bytecode = True
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LAB = os.path.join(ROOT, "scripts", "performance")
sys.path.insert(0, LAB)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--module', choices=['test_telemetry_bench_contracts', 'test_nightly_scenario', 'test_nightly_build',
        'test_nightly_report', 'test_nightly_measure', 'test_nightly_publish', 'test_release_comparison', 'test_contracts',
        'test_workflow', 'test_telemetry_workflow'])
    args = parser.parse_args()
    tests = unittest.defaultTestLoader.discover(os.path.join(LAB, "tests"), top_level_dir=LAB,
                                                  pattern=(args.module + ".py") if args.module else "test*.py")
    result = unittest.TextTestRunner(verbosity=1).run(tests)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main())
