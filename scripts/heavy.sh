#!/usr/bin/env bash
# Runs a heavy command (cargo build/test/clippy, benches, exports) when a slot is free, so
# parallel agents don't overload the machine. At most FRAMECUT_HEAVY_SLOTS (default 2) heavy
# commands run at once; waiters start in arrival order (first come, first served).
#
#   scripts/heavy.sh cargo test -p fc-timeline         # wait for a slot, then run
#   scripts/heavy.sh --exclusive cargo run --release -p fc-bench -- --headless ...
#                                                      # run alone (timing-sensitive work)
#   scripts/heavy.sh --try cargo build -p fc-app      # run now if a slot is free, else exit 75
#   scripts/heavy.sh --status                          # show who is running and waiting
#
# Agents: start heavy commands in the background and keep working while they wait; you're
# notified when they finish. Only block on one when you have nothing else to do.
#
# The queue lives in target/.heavy/queue (gitignored). A ticket's name is
# <arrival-time>-<pid>[-x]; tickets of processes that died are removed automatically.

set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
queue="$root/target/.heavy/${FRAMECUT_HEAVY_QUEUE:-queue}"
mkdir -p "$queue"
slots="${FRAMECUT_HEAVY_SLOTS:-2}"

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

prune() {
    local t pid name
    for t in "$queue"/*; do
        [ -e "$t" ] || continue
        name="$(basename "$t")"
        pid="${name#*-}"
        pid="${pid%-x}"
        kill -0 "$pid" 2>/dev/null || rm -f "$t"
    done
}

if [ "$mode" = status ]; then
    prune
    i=0
    for t in $(ls "$queue" | sort); do
        i=$((i + 1))
        printf '%2d  %s\n' "$i" "$(cat "$queue/$t" 2>/dev/null)"
    done
    [ "$i" -eq 0 ] && echo "no heavy commands running or waiting"
    exit 0
fi

if [ $# -eq 0 ]; then
    echo "usage: scripts/heavy.sh [--try|--exclusive|--status] <command...>" >&2
    exit 2
fi

suffix=""
[ "$exclusive" = 1 ] && suffix="-x"
# Nanosecond arrival time keeps the order stable; the pid keeps names unique.
ticket="$queue/$(date +%s%N)-$$$suffix"
printf 'pid %s  %s  %s%s\n' "$$" "$(date '+%H:%M:%S')" "$([ "$exclusive" = 1 ] && echo '[exclusive] ')" "$*" > "$ticket"
trap 'rm -f "$ticket"' EXIT
trap 'rm -f "$ticket"; exit 130' INT TERM

me="$(basename "$ticket")"
announced=0
while :; do
    prune
    pos=0
    blocked=0
    for t in $(ls "$queue" | sort); do
        pos=$((pos + 1))
        [ "$t" = "$me" ] && break
        # Nobody passes an exclusive ticket that is ahead of them.
        case "$t" in *-x) blocked=1 ;; esac
    done
    if [ "$exclusive" = 1 ]; then
        [ "$pos" -eq 1 ] && break
    else
        [ "$pos" -le "$slots" ] && [ "$blocked" = 0 ] && break
    fi
    if [ "$mode" = try ]; then
        echo "heavy: busy ($((pos - 1)) ahead); try again later" >&2
        exit 75
    fi
    if [ "$announced" = 0 ]; then
        echo "heavy: waiting for a slot ($((pos - 1)) ahead)..." >&2
        announced=1
    fi
    sleep 3
done

"$@"
