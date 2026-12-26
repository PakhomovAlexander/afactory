#!/usr/bin/env sh
set -eu
scripts_dir="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
exec python3 -I -B "$scripts_dir/ci-linker-wrapper.py" "$@"
