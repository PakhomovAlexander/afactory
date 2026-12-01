#!/bin/sh
# Run inside the guest as the forced command of a supervisor-only SSH key.
set -eu
umask 077
export LC_ALL=C
runtime=${1:?absolute guest AF executable required}
case "$runtime" in /*) ;; *) exit 2 ;; esac
case "${SSH_ORIGINAL_COMMAND:-}" in
    "af mac-worker-proof-v1 "*) nonce=${SSH_ORIGINAL_COMMAND#"af mac-worker-proof-v1 "} ;;
    *) exit 2 ;;
esac
case "$nonce" in *[!A-Fa-f0-9-]*) exit 2 ;; esac
[ "${#nonce}" -eq 36 ]
[ "$(/usr/bin/uname -s)" = Darwin ]
[ "$(/usr/bin/uname -m)" = arm64 ]
[ -f "$runtime" ] && [ ! -L "$runtime" ] && [ -x "$runtime" ]
AF_SELF_OFFLINE=1 "$runtime" --version >/dev/null
boot=$(/usr/sbin/sysctl -n kern.bootsessionuuid)
case "$boot" in *[!A-Fa-f0-9-]*) exit 2 ;; esac
[ "${#boot}" -eq 36 ]
hash=$(/usr/bin/shasum -a 256 < "$runtime")
hash=${hash%% *}
case "$hash" in *[!a-f0-9]*) exit 2 ;; esac
[ "${#hash}" -eq 64 ]
printf '{"nonce":"%s","boot":"%s","runtime":"sha256:%s","os":"macos","arch":"aarch64"}\n' \
    "$nonce" "$boot" "$hash"
