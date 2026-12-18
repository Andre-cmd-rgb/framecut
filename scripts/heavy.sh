#!/usr/bin/env bash
# Runs a heavy command on this PC when a slot is free, so parallel agents don't overload it.
# Owner's rule: nothing compiles on this PC. Builds, tests and lints run on GitHub
# (scripts/remote.sh); this queue is only for RUNNING prebuilt binaries: tests from a nextest
# archive (scripts/run-tests.sh), benches, exports and app checks from
# `scripts/remote.sh --artifact`. It refuses cargo build/test/clippy/run/check/doc/bench and
# friends (and `nextest run` without --archive-file), also inside `bash -c '...'`.
#
# At most FRAMECUT_HEAVY_SLOTS (default 1) commands run at once, at Idle priority (BelowNormal
# for --exclusive) with RAYON_NUM_THREADS and NEXTEST_TEST_THREADS at 2; waiters start in arrival
# order (first come, first served). After any command finishes, the next one waits until the
# machine has had FRAMECUT_HEAVY_COOLDOWN seconds (default 180) without a finish, so the
# chassis cools down between runs. Batch related runs into one call to pay it once.
#
#   scripts/heavy.sh target/remote-artifacts/<id>/examples/stress_project.exe ...
#   scripts/heavy.sh --exclusive scripts/with-ffmpeg.cmd <dir>/framecut-bench.exe --headless ...
#                                                      # run alone (timing-sensitive work)
#   scripts/heavy.sh --try <command>                   # run now if a slot is free, else exit 75
#   scripts/heavy.sh --status                          # show who is running and waiting
#
# Agents: start heavy commands in the background (with a long timeout: waits can be long)
# and keep working while they wait; you're notified when they finish. Only block on one when
# you have nothing else to do.
#
# The queue lives in target/.heavy/queue (gitignored). A ticket's name is
# <arrival-time>-<pid>[-x]; tickets of processes that died are removed automatically. The
# time of the last finish is in target/.heavy/queue.last-finish.
#
# This file is replaced by renaming a new copy over it, never edited in place: bash reads a
# running script from its file, so an in-place edit would break commands already waiting.

main() {
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
queue="$root/target/.heavy/${FRAMECUT_HEAVY_QUEUE:-queue}"
mkdir -p "$queue"
slots="${FRAMECUT_HEAVY_SLOTS:-1}"
cooldown="${FRAMECUT_HEAVY_COOLDOWN:-180}"
case "$cooldown" in ''|*[!0-9]*) cooldown=180 ;; esac
stamp="$queue.last-finish"

mode=wait
exclusive=0
while [ $# -gt 0 ]; do
    case "$1" in
        --try) mode=try; shift ;;
        --exclusive) exclusive=1; shift ;;
        --status) mode=status; shift ;;
        --) shift; break ;;
        *) break ;;
    esac
done

# Waiting must stay cheap: Git Bash forks are slow on Windows and each new process is
# scanned, so the loop below uses builtins only (globs, ${...}, printf -v, read).
prune() {
    local t pid
    for t in "$queue"/*; do
        [ -e "$t" ] || continue
        pid="${t##*/}"; pid="${pid#*-}"; pid="${pid%-x}"
        kill -0 "$pid" 2>/dev/null || rm -f "$t"
    done
}

# Sets `left`: seconds until the cooldown after the last finish is over (0 when it is).
cooldown_left() {
    local last="" now
    left=0
    [ "$cooldown" -gt 0 ] || return 0
    [ -f "$stamp" ] && read -r last < "$stamp"
    case "$last" in ''|*[!0-9]*) return 0 ;; esac
    printf -v now '%(%s)T' -1
    left=$((last + cooldown - now))
    [ "$left" -gt 0 ] || left=0
}

if [ "$mode" = status ]; then
    prune
    i=0
    for t in "$queue"/*; do
        [ -e "$t" ] || continue
        i=$((i + 1))
        read -r line < "$t"
        printf '%2d  %s\n' "$i" "$line"
    done
    [ "$i" -eq 0 ] && echo "no heavy commands running or waiting"
    cooldown_left
    [ "$left" -gt 0 ] && echo "cooling down: next start in ${left}s"
    exit 0
fi

if [ $# -eq 0 ]; then
    echo "usage: scripts/heavy.sh [--try|--exclusive|--status] <command...>" >&2
    exit 2
fi

# Nothing compiles here (owner's rule). Look at the whole command line, so `bash -c '...'`
# and `cmd /c ...` wrappers are caught too.
cmdline=" $* "
compile='(^|[^[:alnum:]_-])cargo(\.exe)?([[:space:]]+(\+[^[:space:]]+|-[^[:space:]]+))*[[:space:]]+(b|build|t|test|c|check|check-portable[^[:space:]]*|clippy|r|run|d|doc|bench|rustc|rustdoc|fix|install|miri)([[:space:]]|$)'
nextest_build='nextest[[:space:]]+(run|r|archive|list)([[:space:]]|$)'
rustc='(^|[^[:alnum:]_-])rustc(\.exe)?[[:space:]]'
if [[ $cmdline =~ $compile ]] || [[ $cmdline =~ $rustc ]] ||
    { [[ $cmdline =~ $nextest_build ]] && [[ $cmdline != *--archive-file* ]]; }; then
    cat >&2 <<'MSG'
heavy: refused: nothing compiles on this PC (owner's rule).
  Build, test and lint on GitHub:   scripts/remote.sh -- <your paths>
  Binaries to run here:             scripts/remote.sh --artifact release -- <your paths>
  Footage or GPU tests to run here: scripts/remote.sh --artifact tests --crates "fc-x" -- <your paths>
                                    then scripts/run-tests.sh <downloaded folder> [filters]
MSG
    exit 2
fi

# Already inside a queued command (e.g. `scripts/heavy.sh scripts/run-tests.sh ...`, whose
# script queues its own run): run in place instead of waiting behind ourselves forever.
if [ -n "${FRAMECUT_HEAVY_HELD:-}" ]; then
    "$@"
    exit $?
fi

suffix=""
[ "$exclusive" = 1 ] && suffix="-x"
# Nanosecond arrival time keeps the order stable; the pid keeps names unique.
ticket="$queue/$(date +%s%N)-$$$suffix"
label="$([ "$exclusive" = 1 ] && echo '[exclusive] ')$*"
printf -v clock '%(%H:%M:%S)T' -1
printf 'pid %s  %s  waiting  %s\n' "$$" "$clock" "$label" > "$ticket"
ran=0
# A command that ran (even if it failed or was stopped) heated the machine: record its finish.
finish() {
    local now
    printf -v now '%(%s)T' -1
    [ "$ran" = 1 ] && echo "$now" > "$stamp"
    rm -f "$ticket"
}
trap finish EXIT
trap 'finish; ran=0; exit 130' INT TERM

me="${ticket##*/}"
announced=0
while :; do
    prune
    # Someone removed our ticket (a cleanup, a prune by mistake): put it back in place.
    [ -e "$ticket" ] || printf 'pid %s  %s  waiting  %s\n' "$$" "$clock" "$label" > "$ticket"
    pos=0
    blocked=0
    for t in "$queue"/*; do
        [ -e "$t" ] || continue
        t="${t##*/}"
        pos=$((pos + 1))
        [ "$t" = "$me" ] && break
        # Nobody passes an exclusive ticket that is ahead of them.
        case "$t" in *-x) blocked=1 ;; esac
    done
    turn=0
    if [ "$exclusive" = 1 ]; then
        [ "$pos" -eq 1 ] && turn=1
    else
        [ "$pos" -le "$slots" ] && [ "$blocked" = 0 ] && turn=1
    fi
    left=0
    [ "$turn" = 1 ] && cooldown_left
    [ "$turn" = 1 ] && [ "$left" -eq 0 ] && break
    if [ "$mode" = try ]; then
        if [ "$turn" = 1 ]; then
            echo "heavy: cooling down (${left}s left); try again later" >&2
        else
            echo "heavy: busy ($((pos - 1)) ahead); try again later" >&2
        fi
        exit 75
    fi
    if [ "$turn" = 1 ] && [ "$announced" != cool ]; then
        echo "heavy: cooling down, starting in ${left}s..." >&2
        announced=cool
    elif [ "$turn" = 0 ] && [ "$announced" = 0 ]; then
        echo "heavy: waiting for a slot ($((pos - 1)) ahead)..." >&2
        announced=1
    fi
    sleep 10
done

printf -v clock '%(%H:%M:%S)T' -1
printf 'pid %s  %s  running  %s\n' "$$" "$clock" "$label" > "$ticket"
ran=1
export FRAMECUT_HEAVY_HELD=1
# Gentle on the owner's PC: Idle priority (BelowNormal for --exclusive runs, which keep their
# timing against background work but still yield to the owner), inherited by every process
# the command starts, and at most 2 threads where the programs let us say so.
export RAYON_NUM_THREADS="${RAYON_NUM_THREADS:-2}"
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-2}"
level="${FRAMECUT_HEAVY_NICE:-19}"
[ "$exclusive" = 1 ] && level="${FRAMECUT_HEAVY_NICE_EXCLUSIVE:-10}"
nice -n "$level" "$@"
}
# Parsed whole before it runs, so replacing this file (even in place) can't break a running
# copy. Keep the exit on the same line.
main "$@"; exit $?
