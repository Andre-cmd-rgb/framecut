#!/usr/bin/env bash
# Runs a prebuilt test archive on this PC (which compiles nothing): footage tests against the
# local media/ and GPU tests on this machine's GPU.
#
#   scripts/remote.sh --artifact tests --crates "fc-ffmpeg" -- <your paths>   # build it on GitHub
#   scripts/run-tests.sh [--exclusive] [--dry-run] <artifact folder> [nextest args/filters...]
#
# e.g. scripts/run-tests.sh target/remote-artifacts/tests-<id> -E 'test(probes_match_manifest)'
#
# Runs `cargo-nextest nextest run --archive-file <folder>/tests.tar.zst --workspace-remap
# <repo>` through scripts/heavy.sh (--exclusive for timing-sensitive tests), with FFmpeg's
# DLLs (third_party/ffmpeg/bin) on PATH. Tests find this checkout through the run-time
# CARGO_MANIFEST_DIR, which nextest remaps. cargo-nextest comes from PATH, or its prebuilt
# release (the version that built the archive) is downloaded once into target/tools/.

main() {
set -u
root="$(git rev-parse --show-toplevel)" || exit 2
cd "$root" || exit 2

heavy=() dry=0
while [ $# -gt 0 ]; do
    case "$1" in
        --exclusive) heavy=(--exclusive); shift ;;
        --dry-run) dry=1; shift ;;
        *) break ;;
    esac
done
if [ $# -lt 1 ]; then
    echo "usage: scripts/run-tests.sh [--exclusive] [--dry-run] <artifact folder> [nextest args...]" >&2
    exit 2
fi
dir="$1"; shift
archive="$dir/tests.tar.zst"
[ -f "$archive" ] || { echo "run-tests.sh: no $archive (from scripts/remote.sh --artifact tests)" >&2; exit 2; }

# cargo-nextest: PATH, else the release that made the archive, downloaded once.
version="$(awk '{ print $2; exit }' "$dir/nextest-version.txt" 2>/dev/null)"
nextest="$(command -v cargo-nextest 2>/dev/null)"
if [ -z "$nextest" ]; then
    [ -n "$version" ] || { echo "run-tests.sh: unknown nextest version (no nextest-version.txt)" >&2; exit 2; }
    tools="$root/target/tools/nextest-$version"
    nextest="$tools/cargo-nextest.exe"
    if [ ! -x "$nextest" ]; then
        url="https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$version/cargo-nextest-$version-x86_64-pc-windows-msvc.zip"
        echo "run-tests.sh: downloading cargo-nextest $version" >&2
        mkdir -p "$tools"
        curl -fsSL --retry 3 -o "$tools/nextest.zip" "$url" || { echo "run-tests.sh: download failed: $url" >&2; exit 1; }
        powershell -NoProfile -Command "Expand-Archive -Force -LiteralPath '$(cygpath -w "$tools/nextest.zip")' -DestinationPath '$(cygpath -w "$tools")'" ||
            { echo "run-tests.sh: could not unpack $tools/nextest.zip" >&2; exit 1; }
        rm -f "$tools/nextest.zip"
    fi
fi

export PATH="$root/third_party/ffmpeg/bin:$PATH"
cmd=("$nextest" nextest run --archive-file "$archive" --workspace-remap "$root" "$@")
if [ "$dry" = 1 ]; then
    printf '%q ' scripts/heavy.sh "${heavy[@]}" "${cmd[@]}"; echo
    exit 0
fi
scripts/heavy.sh "${heavy[@]}" "${cmd[@]}"
}
# Parsed whole before it runs, so replacing this file can't break a running copy.
main "$@"; exit $?
