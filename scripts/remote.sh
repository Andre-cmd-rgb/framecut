#!/usr/bin/env bash
# Remote checks: build, test and lint crates on GitHub Actions instead of this laptop.
#
#   scripts/remote.sh --artifact release|tests|package [--release] [--crates "..."] -- <paths...>
#
# --artifact builds Windows binaries for this PC, which compiles nothing (artifact.yml) and
# downloads them into target/remote-artifacts/<id>/ (the folder is printed last):
#   release   every workspace binary and example, release profile with .pdb files; run
#             them with the FFmpeg DLLs on PATH (scripts/with-ffmpeg.cmd <exe> ...)
#   tests     a nextest archive of the test binaries of --crates or of the crates owning
#             <paths> (no dependents), debug or --release; run it with scripts/run-tests.sh
#   package   scripts/package.ps1's zip (and installer, if it writes one)
#
#   scripts/remote.sh [--windows] [--no-linux] [--crates "fc-a fc-b"] [--no-dependents] -- <paths...>
#   scripts/remote.sh --status
#   scripts/remote.sh --dry-run ...     # show what would be checked, push nothing
#
# Makes a commit of HEAD plus only <paths> (your work, nobody else's) in a private index,
# pushes it to a throwaway `check/<id>` branch, waits for .github/workflows/check.yml, prints
# a short result and deletes the branch (also on Ctrl-C, which cancels the run too). No
# local branch, the shared index or anyone's files are touched. With no paths it checks HEAD.
#
# Crates: exactly --crates if given; else the crates owning <paths> (crates/<name>/...) plus
# every crate depending on them (--no-dependents: owners only), plus every portable crate
# when a workspace build file changed (Cargo.toml, Cargo.lock, .cargo/, .config/, .github/,
# third_party/); else every portable crate. Paths may be relative to the repo root or
# absolute. Linux runs nextest, clippy -D warnings and a macOS cross-check in one job.
# Windows (2x minutes) runs with --windows, or when a named or owning crate is Windows-only
# or fc-platform. Windows-only dependents, build-file changes and cfg(windows) code in
# portable crates don't start Windows on their own (a note says so): pass --windows when
# you change a shared contract they implement or Windows-only code.
#
# Waits at most FRAMECUT_REMOTE_TIMEOUT seconds (default 3600) for the run, then cancels it.
# Check branches left behind by killed invocations are deleted after 3 hours.
#
# Exit codes: 0 passed, 1 failed, 2 usage, 75 daily budget used up (check locally with
# scripts/heavy.sh instead). Minutes are billed; the budget is FRAMECUT_REMOTE_BUDGET
# billed-equivalent minutes per day (default 100000, i.e. no cap: the repo is public, so standard runners are free; Linux 1x, Windows 2x, each job rounded up
# to whole minutes), counted in target/.heavy/remote-ledger.
main() {
set -u

WORKFLOW=check.yml

root="$(git rev-parse --show-toplevel)" || exit 2
cd "$root" || exit 2
# ALL_CRATES, PORTABLE (built on Linux), WINDOWS_ONLY and MAC_CHECKED (cross-checked for
# macOS by the Linux job, which covers fc-gpu-d3d11 too).
. .github/crate-sets.sh
# Crates whose changes start the Windows job (their Windows code is cfg(windows)).
WINDOWS_TRIGGER="$WINDOWS_ONLY fc-platform"
ledger="$root/target/.heavy/remote-ledger"
budget="${FRAMECUT_REMOTE_BUDGET:-100000}"
case "$budget" in ''|*[!0-9]*) budget=100000 ;; esac
today="$(date +%F)"

spent_today() {
    [ -f "$ledger" ] || { echo 0; return; }
    awk -v d="$today" '$1 == d { s += $2 } END { print s + 0 }' "$ledger"
}

usage() {
    echo "usage: scripts/remote.sh [--windows] [--no-linux] [--crates \"fc-a fc-b\"] [--no-dependents] -- <paths...>" >&2
    echo "       scripts/remote.sh --status" >&2
    exit 2
}

windows=0 linux=1 crates="" status=0 dependents=1 dry=0 kind="" art_profile=debug
while [ $# -gt 0 ]; do
    case "$1" in
        --windows) windows=1; shift ;;
        --no-linux) linux=0; shift ;;
        --crates) [ $# -ge 2 ] || usage; crates="$2"; dependents=0; shift 2 ;;
        --no-dependents) dependents=0; shift ;;
        --status) status=1; shift ;;
        --dry-run) dry=1; shift ;;
        --artifact) [ $# -ge 2 ] || usage
            case "$2" in release|tests|package) kind="$2" ;; *) usage ;; esac
            WORKFLOW=artifact.yml; shift 2 ;;
        --release) art_profile=release; shift ;;
        --) shift; break ;;
        -h|--help) usage ;;
        *) break ;;
    esac
done

if [ "$status" = 1 ]; then
    echo "remote checks today: $(spent_today) of $budget billed minutes"
    [ -f "$ledger" ] && awk -v d="$today" '$1 == d' "$ledger" | tail -5 | sed 's/^/  /'
    echo "check branches on origin:"
    git ls-remote --heads origin 'check/*' | awk '{ sub("refs/heads/", "", $2); print "  " $2 }'
    gh run list --workflow "$WORKFLOW" -L 5 2>/dev/null | sed 's/^/  /'
    exit 0
fi

in_list() { case " $2 " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

# Workspace crates that `crate` depends on (normal, dev, build or target-specific), from
# the `fc-x.workspace = true` / `fc-x = { path = ... }` lines of its manifest.
deps_of() {
    sed -n -E 's/^[[:space:]]*(fc-[a-z0-9-]+)[[:space:]]*(\.workspace|=).*/\1/p' "crates/$1/Cargo.toml" | sort -u
}

lower() { printf '%s' "$1" | tr '[:upper:]' '[:lower:]'; }
root_lc="$(lower "$root")"
paths=()
for p in "$@"; do
    p="$(printf '%s' "$p" | tr '\\' /)"
    # Absolute paths (C:/..., /c/...) become relative to the repo root.
    case "$p" in /[a-zA-Z]/*) command -v cygpath >/dev/null 2>&1 && p="$(cygpath -m "$p")" ;; esac
    case "$(lower "$p")" in
        "$root_lc") p=. ;;
        "$root_lc"/*) p="${p:${#root}+1}" ;;
    esac
    p="${p#./}"
    [ -n "$p" ] || p=.
    paths+=("$p")
done
if [ -n "$kind" ]; then
    # Artifacts: only the named or owning crates matter (tests), and only Windows.
    if [ -z "$crates" ]; then
        for p in "${paths[@]}"; do
            case "$p" in crates/*) c="${p#crates/}"; c="${c%%/*}"
                [ -f "crates/$c/Cargo.toml" ] && ! in_list "$c" "$crates" && crates="$crates $c" ;;
            esac
        done
    fi
    crates="$(echo $crates)"
    for c in $crates; do
        case "$c" in fc-*) ;; *) echo "remote.sh: not a crate: $c" >&2; exit 2 ;; esac
        [ -f "crates/$c/Cargo.toml" ] || { echo "remote.sh: no crate $c" >&2; exit 2; }
    done
    if [ "$kind" = tests ] && [ -z "$crates" ]; then
        echo "remote.sh: --artifact tests needs --crates or paths under crates/" >&2
        exit 2
    fi
    [ "$kind" = tests ] || crates=""
    linux=0 windows=1
else
owners="" build=0
if [ -z "$crates" ] && [ ${#paths[@]} -gt 0 ]; then
    for p in "${paths[@]}"; do
        case "$p" in
            crates/*) c="${p#crates/}"; c="${c%%/*}"
                      [ -f "crates/$c/Cargo.toml" ] && ! in_list "$c" "$owners" && owners="$owners $c" ;;
            .|Cargo.toml|Cargo.lock|.cargo|.cargo/*|.config|.config/*|.github|.github/*|third_party|third_party/*|rust-toolchain*|*clippy.toml|*rustfmt.toml)
                      build=1 ;;
        esac
    done
    crates="$owners"
    if [ "$dependents" = 1 ] && [ -n "$owners" ]; then
        # Add crates depending on any crate in the set until nothing changes.
        all="$(cd crates && ls -d -- */Cargo.toml 2>/dev/null | sed 's|/Cargo.toml$||')"
        changed=1
        while [ "$changed" = 1 ]; do
            changed=0
            for c in $all; do
                in_list "$c" "$crates" && continue
                for d in $(deps_of "$c"); do
                    if in_list "$d" "$crates"; then crates="$crates $c"; changed=1; break; fi
                done
            done
        done
    fi
fi
if [ "$build" = 1 ]; then
    # A workspace build file changed: every portable crate too.
    [ -n "$owners" ] || owners="none"
    for c in $PORTABLE; do in_list "$c" "$crates" || crates="$crates $c"; done
fi
[ -n "$(echo $crates)" ] || { crates="$PORTABLE"; owners="none"; }
crates="$(echo $crates)"
[ -n "$owners" ] || owners="$crates"   # --crates: the named crates
any_portable=0
for c in $crates; do
    case "$c" in fc-*) ;; *) echo "remote.sh: not a crate: $c" >&2; exit 2 ;; esac
    [ -f "crates/$c/Cargo.toml" ] || { echo "remote.sh: no crate $c" >&2; exit 2; }
    in_list "$c" "$PORTABLE $MAC_CHECKED" && any_portable=1
done
for c in $owners; do
    in_list "$c" "$WINDOWS_TRIGGER" && windows=1
done
[ "$any_portable" = 1 ] || linux=0
if [ "$linux" = 0 ] && [ "$windows" = 0 ]; then
    echo "remote.sh: nothing to run (no Linux crates and no --windows)" >&2
    exit 2
fi
if [ "$windows" = 0 ]; then
    # Code the Linux job never compiles: say so, so the caller can add --windows.
    [ "$build" = 1 ] &&
        echo "note: workspace build files changed; Windows-only crates are checked only with --windows" >&2
    for p in "${paths[@]}"; do
        case "$p" in crates/*) ;; *) continue ;; esac
        [ -e "$p" ] || continue
        f="$(grep -rlE 'cfg\((not\()?windows|target_os *= *"windows"' -- "$p" 2>/dev/null | head -3 | paste -sd ' ' -)"
        [ -n "$f" ] && echo "note: $f: cfg(windows) code, compiled only with --windows" >&2
    done
fi
fi
if [ "$dry" = 1 ]; then
    [ -n "$kind" ] && echo "artifact: $kind${crates:+ ($art_profile)}"
    echo "crates: $crates"
    echo "linux: $linux  windows: $windows"
    exit 0
fi

spent="$(spent_today)"
if [ "$spent" -ge "$budget" ]; then
    echo "remote.sh: today's budget is used up ($spent of $budget billed minutes)." >&2
    echo "Nothing compiles on this PC: raise FRAMECUT_REMOTE_BUDGET or wait until tomorrow." >&2
    exit 75
fi

# The commit: HEAD plus the given paths, built in a private index.
base="$(git rev-parse HEAD)" || exit 2
index="$(git rev-parse --git-dir)/remote-sh-$$.index"
branch="check/$(date -u +%Y%m%d-%H%M%S)-${base:0:8}-$$"
pushed=0 run="" done=0 recorded=0 start=""
record() {
    mkdir -p "$(dirname "$ledger")"
    echo "$today $1 $run ${commit:0:8} $crates" >> "$ledger"
    recorded=1
}
# Billed minutes when the jobs' own times are unknown: wall time on every OS that ran.
estimate() {
    local m=$(( ($(date +%s) - start + 59) / 60 ))
    echo $(( m * (linux + 2 * windows) ))
}
cleanup() {
    rm -f "$index"
    if [ -n "$run" ] && [ "$done" = 0 ]; then
        gh run cancel "$run" >/dev/null 2>&1 && echo "remote.sh: cancelled run $run" >&2
    fi
    # A run that started costs minutes even when we stop waiting for it.
    [ -n "$run" ] && [ "$recorded" = 0 ] && [ -n "$start" ] && record "$(estimate)"
    if [ "$pushed" = 1 ]; then
        git push -q origin --delete "refs/heads/$branch" 2>/dev/null ||
            echo "remote.sh: could not delete origin $branch; delete it by hand" >&2
        pushed=0
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# Delete check branches older than 3 hours: left by invocations that were killed outright
# (their runs ended long ago; waits stop after an hour and jobs after 25 minutes).
cutoff="$(date -u -d '3 hours ago' +%Y%m%d-%H%M%S 2>/dev/null)"
if [ -n "$cutoff" ]; then
    git ls-remote --heads origin 'check/*' 2>/dev/null | while read -r _ ref; do
        ts="${ref#refs/heads/check/}"; ts="${ts:0:15}"
        [[ "$ts" =~ ^[0-9]{8}-[0-9]{6}$ ]] && [[ "$ts" < "$cutoff" ]] &&
            git push -q origin --delete "$ref" 2>/dev/null
    done
fi

GIT_INDEX_FILE="$index" git read-tree "$base" || exit 2
if [ ${#paths[@]} -gt 0 ]; then
    GIT_INDEX_FILE="$index" git add -A -- "${paths[@]}" || exit 2
fi
tree="$(GIT_INDEX_FILE="$index" git write-tree)" || exit 2
yn() { [ "$1" = 1 ] && echo yes || echo no; }
if [ -n "$kind" ]; then
    commit="$(printf 'remote artifact: %s %s\n\n%s\n\nArtifact-Kind: %s\nArtifact-Crates: %s\nArtifact-Profile: %s\nCheck-Linux: no\nCheck-Windows: no\n' \
        "$kind" "$crates" "$branch" "$kind" "$crates" "$art_profile" |
        git commit-tree "$tree" -p "$base")" || exit 2
else
    commit="$(printf 'remote check: %s\n\n%s\n\nCheck-Crates: %s\nCheck-Linux: %s\nCheck-Windows: %s\n' \
        "$crates" "$branch" "$crates" "$(yn "$linux")" "$(yn "$windows")" |
        git commit-tree "$tree" -p "$base")" || exit 2
fi

os="Linux"
[ "$linux" = 1 ] && [ "$windows" = 1 ] && os="Linux + Windows"
[ "$linux" = 0 ] && os="Windows"
if [ -n "$kind" ]; then
    echo "remote artifact $kind${crates:+ of $crates ($art_profile)} on Windows (${commit:0:8})"
else
    echo "remote check of $crates on $os (${commit:0:8}, today $spent of $budget billed minutes)"
fi
start=$(date +%s)
out="$(git push -q --no-follow-tags origin "$commit:refs/heads/$branch" 2>&1)" ||
    { echo "$out" >&2; echo "remote.sh: push failed" >&2; exit 1; }
pushed=1

# The run appears a few seconds after the push: ask every 10 s for 2 minutes.
for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do
    run="$(gh run list --workflow "$WORKFLOW" --commit "$commit" -L 1 --json databaseId -q '.[0].databaseId' 2>/dev/null)"
    [ -n "$run" ] && break
    sleep 10
done
if [ -z "$run" ]; then
    echo "remote.sh: no run started for $commit within 2 minutes" >&2
    exit 1
fi
echo "run: $(gh run view "$run" --json url -q .url 2>/dev/null)"

# One API request every 25 s (all agents share the owner's hourly API limit, so no
# `gh run watch`, which makes several), and no other process per poll: Git Bash forks are
# slow on Windows and each new process is scanned. Errors (offline, rate limit) just mean
# ask again, until the deadline. No logs are fetched until the run has finished.
limit="${FRAMECUT_REMOTE_TIMEOUT:-3600}"
SECONDS=$(( $(date +%s) - start ))
until [ "$(gh api "repos/{owner}/{repo}/actions/runs/$run" --jq .status 2>/dev/null)" = completed ]; do
    if [ "$SECONDS" -ge "$limit" ]; then
        echo "remote.sh: run $run not finished after $(( limit / 60 )) minutes; giving up" >&2
        exit 1
    fi
    sleep 25
done
done=1
conclusion="$(gh run view "$run" --json conclusion -q .conclusion 2>/dev/null)"
elapsed=$(( $(date +%s) - start ))

# Per job: name, conclusion, seconds, billed minutes.
if jobs="$(gh run view "$run" --json jobs -q '.jobs[] |
    (if .conclusion == "skipped" or .startedAt == null or .completedAt == null then 0
     else ((.completedAt | fromdate) - (.startedAt | fromdate)) end) as $s |
    (if $s <= 0 then 0 else (($s + 59) / 60 | floor) end) as $m |
    "\(.name)\t\(.conclusion)\t\($s)\t\(if (.name | startswith("Windows")) then $m * 2 else $m end)"' 2>/dev/null)"; then
    billed="$(printf '%s\n' "$jobs" | awk -F'\t' '{ s += $4 } END { print s + 0 }')"
else
    jobs="?" billed="$(estimate)"
    echo "  could not read the jobs (gh offline?); counting $billed billed minutes from wall time"
fi
record "$billed"

[ -n "$jobs" ] || echo "  no jobs ran: is .github/workflows/$WORKFLOW valid in HEAD? (run actionlint)"
printf '%s\n' "$jobs" | awk -F'\t' 'NF >= 4 && $2 != "skipped" { printf "  %-12s %-9s %dm%02ds\n", $1, $2, $3 / 60, $3 % 60 }'
printf 'result: %s in %dm%02ds, %s billed minutes (today %s of %s)\n' \
    "$conclusion" $((elapsed / 60)) $((elapsed % 60)) "$billed" "$(spent_today)" "$budget"

if [ "$conclusion" != success ]; then
    gh run view "$run" --json jobs -q '.jobs[] | .name as $j | .steps[] |
        select(.conclusion == "failure") | "  failed step: \($j) / \(.name)"' 2>/dev/null
    # Failing tests and the first compiler errors, from the failed jobs' logs (color codes
    # come both as escape bytes and as literal "^[[...m" text).
    esc="$(printf '\033')"
    gh run view "$run" --log-failed 2>/dev/null |
        sed -e "s/${esc}\[[0-9;]*m//g" -e 's/\^\[\[[0-9;]*m//g' |
        awk -F'\t' '{
            job = $1; line = $0; sub(/^[^\t]*\t[^\t]*\t[^ ]* ?/, "", line)
            if (line ~ /^(error(\[E[0-9]+\])?:|[[:space:]]*(FAIL|TIMEOUT|SIGSEGV|SIGABRT|LEAK) \[|thread .* panicked at)/) { ctx = 8 }
            if (ctx > 0 && n[job] < 40) { print "  [" job "] " line; n[job]++; ctx-- }
        }'
    exit 1
fi
if [ -z "$kind" ] && [ ${#paths[@]} -gt 0 ]; then
    # For scripts/commit.sh's guard: the check commit (its tree holds exactly what was
    # checked), the base it was built on and the paths.
    rec="$root/target/.remote/checks"
    mkdir -p "$rec"
    find "$rec" -type f -mtime +3 -delete 2>/dev/null
    { echo "check $commit"; echo "base $base"; echo "crates $crates"; printf 'path %s\n' "${paths[@]}"; } \
        > "$rec/$(date +%s)-$$"
    echo "recorded for scripts/commit.sh (base ${base:0:8})"
fi
if [ -n "$kind" ]; then
    dir="$root/target/remote-artifacts/$kind-${branch#check/}"
    mkdir -p "$dir"
    if ! gh run download "$run" -n "framecut-$kind" -D "$dir" >/dev/null; then
        echo "remote.sh: download failed; try: gh run download $run -n framecut-$kind -D $dir" >&2
        exit 1
    fi
    took=$(( $(date +%s) - start ))
    printf 'downloaded %s MB, %dm%02ds after the push, to:\n' "$(du -sm "$dir" | cut -f1)" \
        $((took / 60)) $((took % 60))
    if command -v cygpath >/dev/null 2>&1; then cygpath -w "$dir"; else echo "$dir"; fi
fi
exit 0
}
# Parsed whole before it runs, so replacing this file (even in place) can't break a running
# copy. Keep the exit on the same line.
main "$@"; exit $?
