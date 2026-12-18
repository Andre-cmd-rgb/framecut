#!/usr/bin/env bash
# Picks the crates a remote check covers, for .github/workflows/check.yml.
#
#   bash .github/check-crates.sh linux|windows
#
# Reads the `Check-Crates:` trailer from $MESSAGE (the head commit's message); without one,
# every portable crate. On Linux, crates outside PORTABLE are dropped (the sets come from
# .github/crate-sets.sh). Writes cargo
# arguments to $GITHUB_OUTPUT:
#   args         -p for every crate (may be empty on Linux: only a macOS cross-check)
#   lib_args     -p for crates with a library (doc tests)
#   mac_args     -p for crates in $MAC_CHECKED (macOS cross-check)
#   strict_args  -p for crates held to clippy -D warnings (all but fc-gpu-d3d11, see ci.yml)
set -eu
os="$1"
out="${GITHUB_OUTPUT:-/dev/stdout}"
. .github/crate-sets.sh

requested="$(printf '%s\n' "${MESSAGE:-}" | sed -n 's/^Check-Crates:[[:space:]]*//p' | head -1)"
[ -n "$requested" ] || requested="$PORTABLE"

in_list() { case " $(echo $2) " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

args="" lib_args="" mac_args="" strict_args="" names=""
for c in $requested; do
    case "$c" in fc-*) ;; *) echo "::error::not a crate name: $c"; exit 1 ;; esac
    case "$c" in *[!a-z0-9-]*) echo "::error::not a crate name: $c"; exit 1 ;; esac
    [ -f "crates/$c/Cargo.toml" ] || { echo "::error::no crate $c"; exit 1; }
    in_list "$c" "$MAC_CHECKED" && mac_args="$mac_args -p $c"
    if [ "$os" = linux ] && ! in_list "$c" "$PORTABLE"; then
        echo "skipping $c on Linux (Windows-only)"
        continue
    fi
    names="$names $c"
    args="$args -p $c"
    [ -f "crates/$c/src/lib.rs" ] && lib_args="$lib_args -p $c"
    [ "$c" = fc-gpu-d3d11 ] || strict_args="$strict_args -p $c"
done
if [ -z "$args$mac_args" ]; then
    echo "::error::no crates to check on $os"
    exit 1
fi
echo "checking on $os:$names"
{
    echo "args=$args"
    echo "lib_args=$lib_args"
    echo "mac_args=$mac_args"
    echo "strict_args=$strict_args"
} >> "$out"
