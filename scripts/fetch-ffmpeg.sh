#!/usr/bin/env bash
# Downloads the pinned prebuilt FFmpeg (third_party/ffmpeg.pin) and checks its SHA-256.
#
#   scripts/fetch-ffmpeg.sh                              the Linux build, into third_party/ffmpeg
#   scripts/fetch-ffmpeg.sh --archive win64|linux64 DIR  only the checked archive, into DIR
#
# The Linux twin of scripts/fetch-ffmpeg.ps1 (which Windows uses). Both try FFMPEG_URL, then
# FFMPEG_MIRROR; whatever they get must match the pinned checksum. third_party/ffmpeg.tar.xz
# (gitignored) is used instead of a download when it matches.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
pin="$root/third_party/ffmpeg.pin"

pinned() {
    local value
    value="$(sed -n "s/^$1=//p" "$pin" | tr -d '\r' | head -1)"
    [ -n "$value" ] || { echo "fetch-ffmpeg: $pin has no $1" >&2; exit 1; }
    printf '%s' "$value"
}

matches() { [ -f "$1" ] && [ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ]; }

# download <WIN64|LINUX64> <destination>
download() {
    local file sha dest="$2" part="$2.part" base code tried=""
    file="$(pinned "FFMPEG_$1_FILE")" sha="$(pinned "FFMPEG_$1_SHA256")"
    for base in "$(pinned FFMPEG_URL)" "$(pinned FFMPEG_MIRROR)"; do
        echo "Downloading $base/$file"
        rm -f "$part"
        if code="$(curl -fsSL --retry 3 --retry-connrefused --connect-timeout 30 -o "$part" -w '%{http_code}' "$base/$file")"; then
            if matches "$part" "$sha"; then
                mv -f "$part" "$dest"
                return 0
            fi
            tried="$tried
  $base/$file: not the pinned file (SHA-256 $(sha256sum "$part" | cut -d' ' -f1))"
        else
            tried="$tried
  $base/$file: failed (HTTP ${code:-000})"
        fi
        rm -f "$part"
    done
    [ -z "${GITHUB_ACTIONS:-}" ] ||
        echo "::error file=third_party/ffmpeg.pin::The pinned FFmpeg build can't be downloaded; the log says what to do."
    cat >&2 <<MSG
fetch-ffmpeg: can't get the pinned FFmpeg build ($(pinned FFMPEG_BUILD)):$tried

It must be the file with SHA-256 $sha.
HTTP 404 means FFmpeg-Builds deleted it: daily builds go after 14 days. Then either
  - put a copy that still exists (another checkout's third_party/, a colleague's) on the
    mirror: README "Keeping the pinned build available", or
  - move the pin to a build that is kept: README "Moving the pin".
README is third_party/README.md. Anything else (HTTP 000, 5xx) is the network: try again.
MSG
    return 1
}

if [ "${1:-}" = --archive ]; then
    case "${2:-}" in win64) os=WIN64 ;; linux64) os=LINUX64 ;; *) echo "usage: fetch-ffmpeg.sh --archive win64|linux64 DIR" >&2; exit 2 ;; esac
    [ -n "${3:-}" ] || { echo "usage: fetch-ffmpeg.sh --archive win64|linux64 DIR" >&2; exit 2; }
    mkdir -p "$3"
    download "$os" "$3/$(pinned "FFMPEG_${os}_FILE")"
    exit 0
fi
[ $# -eq 0 ] || { echo "usage: fetch-ffmpeg.sh [--archive win64|linux64 DIR]" >&2; exit 2; }

sha="$(pinned FFMPEG_LINUX64_SHA256)"
dest="$root/third_party/ffmpeg"
# Which build is unpacked there: a moved pin replaces an older one instead of keeping it.
stamp="$dest/framecut-pin.txt"
if [ -f "$dest/include/libavcodec/avcodec.h" ] && [ "$(cat "$stamp" 2>/dev/null)" = "$sha" ]; then
    echo "FFmpeg $(pinned FFMPEG_VERSION) is already in $dest"
    exit 0
fi
archive="$root/third_party/ffmpeg.tar.xz"
matches "$archive" "$sha" || download LINUX64 "$archive"
tmp="$root/third_party/_extract"
rm -rf "$tmp"
mkdir -p "$tmp"
tar -xJf "$archive" -C "$tmp" --strip-components=1
printf '%s\n' "$sha" > "$tmp/framecut-pin.txt"
rm -rf "$dest"
mv "$tmp" "$dest"
echo "FFmpeg $(pinned FFMPEG_VERSION) is ready in $dest"
