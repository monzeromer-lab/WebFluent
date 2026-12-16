#!/usr/bin/env bash
# Fails when a Linux binary needs a newer glibc than install.sh says the
# release needs (`GLIBC_NEEDED`), since install.sh would then pick it on a
# machine that cannot start it. A static binary needs none, and passes.
#
#   scripts/check-glibc.sh target/release/wf …
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
allowed=$(sed -n 's/^GLIBC_NEEDED="\([0-9.]*\)"$/\1/p' "$root/install.sh")
[ -n "$allowed" ] || { echo "error: install.sh has no GLIBC_NEEDED line" >&2; exit 1; }
[ $# -gt 0 ] || { echo "usage: $0 BINARY…" >&2; exit 2; }

failed=0
for binary in "$@"; do
    # The versions the dynamic loader looks for before it starts the binary.
    versions=$(objdump -p "$binary")
    needs=$(printf '%s\n' "$versions" | grep -Eo 'GLIBC_[0-9]+(\.[0-9]+)+' | cut -d_ -f2 | sort -Vu | tail -n1 || true)
    if [ -z "$needs" ]; then
        echo "$binary: needs no glibc"
    elif [ "$(printf '%s\n%s\n' "$needs" "$allowed" | sort -V | tail -n1)" = "$allowed" ]; then
        echo "$binary: needs glibc $needs, and install.sh allows $allowed"
    else
        echo "error: $binary needs glibc $needs, and install.sh says $allowed. Build it on an older Ubuntu, or raise GLIBC_NEEDED." >&2
        failed=1
    fi
done
exit $failed
