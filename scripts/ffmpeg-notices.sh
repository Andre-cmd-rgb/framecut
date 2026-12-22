#!/usr/bin/env bash
# Writes third_party/ffmpeg-libraries.txt: the libraries compiled into the pinned FFmpeg build
# (third_party/ffmpeg.pin), where each one's source is, and their license texts. FFmpeg-Builds
# ships only FFmpeg's own license, and most of the libraries ask for theirs to come along.
#
#   bash scripts/ffmpeg-notices.sh [work folder]
#
# Run it after moving the pin and commit the result; scripts/package.ps1 puts the file into the
# package and refuses one made for another build. It reads the build recipes at
# FFMPEG_BUILDS_COMMIT (which libraries the win64 lgpl-shared build enables, and from which
# commit), then fetches each library's top-level license files at that commit. Needs git,
# network access and a few minutes. A library whose license can't be fetched fails the run;
# put its license files into <work folder>/extra/<library>/ and run again.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="${1:-$(mktemp -d)}"
out="$root/third_party/ffmpeg-libraries.txt"
pinned() { sed -n "s/^$1=//p" "$root/third_party/ffmpeg.pin" | tr -d '\r' | head -1; }
builds="$(pinned FFMPEG_BUILDS_COMMIT)" version="$(pinned FFMPEG_VERSION)" build="$(pinned FFMPEG_BUILD)"
release="$(pinned FFMPEG_WIN64_FILE)"; release="${release##*-}"; release="${release%.zip}"   # 9.1
mkdir -p "$work/texts"

# "url commit" to fetch from: the recipe's, or for hosts that serve no git (LAME uses
# Subversion), are slow or are often blocked, the project's own or its maintainers' copy on
# GitHub. Those marked HEAD don't hold the exact commit; only their license files are used.
source_of() {
    case "$1" in
        https://code.videolan.org/videolan/libplacebo.git) echo "https://github.com/haasn/libplacebo.git $2" ;;
        https://code.videolan.org/videolan/dav1d.git) echo "https://github.com/videolan/dav1d.git $2" ;;
        https://chromium.googlesource.com/webm/*) echo "https://github.com/webmproject/${1##*/}.git $2" ;;
        https://git.code.sf.net/p/mingw-w64/*) echo "https://github.com/mingw-w64/mingw-w64.git $2" ;;
        https://git.code.sf.net/p/soxr/*) echo "https://github.com/chirlu/soxr.git $2" ;;
        https://git.code.sf.net/p/opencore-amr/*) echo "https://github.com/BelledonneCommunications/opencore-amr.git HEAD" ;;
        https://gitlab.freedesktop.org/freetype/*) echo "https://github.com/freetype/freetype.git $2" ;;
        https://gitlab.freedesktop.org/fontconfig/*) echo "https://github.com/behdad/fontconfig.git HEAD" ;;
        https://gitlab.freedesktop.org/pixman/*) echo "https://github.com/libpixman/pixman.git HEAD" ;;
        https://svn.code.sf.net/p/lame/*) echo "https://github.com/rbrito/lame.git HEAD" ;;
        https://git.savannah.gnu.org/git/libiconv.git) echo "https://github.com/roboticslibrary/libiconv.git HEAD" ;;
        *) echo "$1 $2" ;;
    esac
}

fetch() { # <url> <commit or tag> <git dir>
    rm -rf "$3"
    git init -q --bare "$3"
    GIT_TERMINAL_PROMPT=0 git -C "$3" fetch -q --depth 1 --filter=blob:none "$1" "$2" 2>"$3/error.txt"
}

if [ ! -d "$work/builds/.git" ]; then
    git clone -q --filter=blob:none https://github.com/FFmpeg-Builds/FFmpeg-Builds "$work/builds"
fi
git -C "$work/builds" checkout -q "$builds"

# name|url|commit for every enabled recipe that has a source. FFTW (GPL) is built too, but only
# for librubberband, which lgpl builds leave out: it isn't in any DLL.
list() {
    cd "$work/builds"
    local script
    while read -r script; do
        ( set +eu
          # shellcheck source=/dev/null
          source util/vars.sh win64 lgpl-shared "$release" >/dev/null 2>&1
          SCRIPT_REPO="" SCRIPT_COMMIT="" SCRIPT_REV=""
          source "$script" >/dev/null 2>&1
          [ -n "$SCRIPT_REPO" ] && ffbuild_enabled >/dev/null 2>&1 || exit 0
          name="$(basename "$script" .sh)"
          [ "$name" != 25-fftw3 ] || exit 0
          echo "${name#[0-9][0-9]-}|$SCRIPT_REPO|$SCRIPT_COMMIT$SCRIPT_REV" )
    done < <(find scripts.d -name '*.sh' | LC_ALL=C sort)
}
list | LC_ALL=C sort -u > "$work/list.txt"
[ "$(wc -l < "$work/list.txt")" -gt 20 ] || { echo "ffmpeg-notices: the recipes' format changed (see $work/list.txt)" >&2; exit 1; }

failed=0
: > "$work/index.txt"
: > "$work/other.txt"   # libraries whose texts are from another version than the built one
# add <library> <file name> < text: records a license text; identical ones are kept once.
add() {
    local id
    tr -d '\r' | sed 's/[[:space:]]*$//' > "$work/text.tmp"
    [ -s "$work/text.tmp" ] || return 1
    id="$(tr -d '[:space:]' < "$work/text.tmp" | sha256sum | cut -c1-12)"
    [ -f "$work/texts/$id" ] || cp "$work/text.tmp" "$work/texts/$id"
    echo "$id|$1|$2" >> "$work/index.txt"
}
while IFS='|' read -r name url rev; do
    if [ -d "$work/extra/$name" ]; then
        for file in "$work/extra/$name"/*; do
            add "$name" "$(basename "$file")" < "$file" || { echo "$name: can't use $file" >&2; failed=1; }
        done
        echo "$name" >> "$work/other.txt"
        continue
    fi
    dir="$work/src/$name.git"
    read -r from at <<< "$(source_of "$url" "$rev")"
    [ "$at" = "$rev" ] || echo "$name" >> "$work/other.txt"
    if ! git -C "$dir" rev-parse -q --verify 'FETCH_HEAD^{commit}' >/dev/null 2>&1; then
        fetch "$from" "$at" "$dir" || { echo "$name: can't fetch $from $at: $(tail -1 "$dir/error.txt")" >&2; failed=1; continue; }
    fi
    if [ "$name" = ffnvcodec ]; then
        # NVIDIA's headers carry their (MIT) license in the first comment.
        # (sed reads to the end: quitting early would break the pipe and fail the run.)
        git -C "$dir" cat-file blob FETCH_HEAD:include/ffnvcodec/nvEncodeAPI.h | sed -n '1,/\*\//p' |
            add "$name" nvEncodeAPI.h || { echo "$name: can't read nvEncodeAPI.h" >&2; failed=1; }
        continue
    fi
    files="$(git -C "$dir" ls-tree -r --name-only FETCH_HEAD |
        grep -iE '^(LICENSES/.*|((docs?|legal)/)?(LICEN[SC]E|COPYING|COPYRIGHT|NOTICE|PATENTS)[^/]*)$' |
        grep -ivE '\.(py|sh|in|c|h|html|xml|ya?ml|js|css)$' || true)"
    [ -n "$files" ] || { echo "$name: no license file at the top of $from" >&2; failed=1; continue; }
    while IFS= read -r file; do
        git -C "$dir" cat-file blob "FETCH_HEAD:$file" | add "$name" "$file" || { echo "$name: can't read $file" >&2; failed=1; }
    done <<< "$files"
done < "$work/list.txt"
[ "$failed" = 0 ] || { echo "ffmpeg-notices: some licenses are missing; $out not written" >&2; exit 1; }

# Number the texts in the order the libraries first use them.
cut -d'|' -f1 "$work/index.txt" | awk '!seen[$0]++ { print $0 "|" ++n }' > "$work/numbers.txt"
{
    cat <<TEXT
Libraries compiled into FFmpeg
==============================

Build: $build ($version), win64 lgpl-shared

Framecut ships FFmpeg's libraries unmodified, as built by FFmpeg-Builds
(https://github.com/FFmpeg-Builds/FFmpeg-Builds, commit $builds).
That build includes the open-source libraries below; the DLLs Framecut ships contain those
that decoding, encoding and file formats use. Each is listed with its source at the commit it
was built from and the numbers of its license texts, which follow. Libraries written in Rust
(rav1e, librsvg) include further crates, named in their Cargo.lock at that commit. "Another
version" marks texts taken from a copy or package of the library that isn't that exact commit.

TEXT
    while IFS='|' read -r name url rev; do
        texts="$(awk -F'|' -v n="$name" 'NR == FNR { num[$1] = $2; next } $2 == n && !seen[$1]++ { printf "%s%s", sep, num[$1]; sep = ", " }' "$work/numbers.txt" "$work/index.txt")"
        note=""
        if grep -qxF "$name" "$work/other.txt"; then note=" (another version)"; fi
        printf '%s\n    source: %s (%s)\n    texts:  %s%s\n' "$name" "$url" "$rev" "$texts" "$note"
    done < "$work/list.txt"
    while IFS='|' read -r id number; do
        printf '\n%s\nText %s: %s\n%s\n\n' "$(printf '=%.0s' {1..78})" "$number" \
            "$(awk -F'|' -v id="$id" '$1 == id { printf "%s%s (%s)", sep, $2, $3; sep = ", " }' "$work/index.txt")" \
            "$(printf -- '-%.0s' {1..78})"
        cat "$work/texts/$id"
    done < "$work/numbers.txt"
} > "$out.tmp"
mv "$out.tmp" "$out"
echo "$out: $(wc -l < "$work/list.txt") libraries, $(wc -l < "$work/numbers.txt") license texts"
