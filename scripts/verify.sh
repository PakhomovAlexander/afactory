#!/usr/bin/env bash
set -euo pipefail

# Own the complete gate using source helpers, even beneath an already-installed AF.
# Long-lived worker admission supervises gate-owner.py and verify-body.sh, holding
# the unified <slot_dir>/.af-slot.lock descriptor for the entire gate lifetime.
scripts_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "$scripts_dir/worker-admission.py" supervise --gate-owner "$scripts_dir/gate-owner.py" -- bash "$scripts_dir/verify-body.sh" "$@"
