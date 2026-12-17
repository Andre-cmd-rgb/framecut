#!/usr/bin/env bash
# Runs a heavy command (cargo build/test/clippy, benches, exports) when a slot is free, so
# parallel agents don't overload the machine. At most FRAMECUT_HEAVY_SLOTS (default 2) heavy
# commands run at once; waiters start in arrival order (first come, first served).
#
# Cooldown: after any heavy command finishes, the next one waits until the machine has had
# FRAMECUT_HEAVY_COOLDOWN seconds (default 180) without a finish, so the laptop's chassis
# cools down between builds. Batch related steps into one call to pay it once:
#   scripts/heavy.sh bash -c 'cargo test -p fc-timeline && cargo clippy -p fc-timeline --all-targets -- -D warnings'
#
#   scripts/heavy.sh cargo test -p fc-timeline         # wait for a slot, then run
#   scripts/heavy.sh --exclusive cargo run --release -p fc-bench -- --headless ...
#                                                      # run alone (timing-sensitive work)
#   scripts/heavy.sh --try cargo build -p fc-app      # run now if a slot is free, else exit 75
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

set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
queue="$root/target/.heavy/${FRAMECUT_HEAVY_QUEUE:-queue}"
mkdir -p "$queue"
slots="${FRAMECUT_HEAVY_SLOTS:-2}"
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

# Seconds until the cooldown after the last finish is over (0 when it is).
cooldown_left() {
    local last left
    [ "$cooldown" -gt 0 ] || { echo 0; return; }
    last="$(cat "$stamp" 2>/dev/null)"
    case "$last" in ''|*[!0-9]*) echo 0; return ;; esac
    left=$((last + cooldown - $(date +%s)))
    [ "$left" -gt 0 ] && echo "$left" || echo 0
}

if [ "$mode" = status ]; then
    prune
    i=0
    for t in $(ls "$queue" | sort); do
        i=$((i + 1))
        printf '%2d  %s\n' "$i" "$(cat "$queue/$t" 2>/dev/null)"
    done
    [ "$i" -eq 0 ] && echo "no heavy commands running or waiting"
    left="$(cooldown_left)"
    [ "$left" -gt 0 ] && echo "cooling down: next start in ${left}s"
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
label="$([ "$exclusive" = 1 ] && echo '[exclusive] ')$*"
printf 'pid %s  %s  waiting  %s\n' "$$" "$(date '+%H:%M:%S')" "$label" > "$ticket"
ran=0
# A command that ran (even if it failed or was stopped) heated the machine: record its finish.
finish() {
    [ "$ran" = 1 ] && date +%s > "$stamp"
    rm -f "$ticket"
}
trap finish EXIT
trap 'finish; ran=0; exit 130' INT TERM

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
    turn=0
    if [ "$exclusive" = 1 ]; then
        [ "$pos" -eq 1 ] && turn=1
    else
        [ "$pos" -le "$slots" ] && [ "$blocked" = 0 ] && turn=1
    fi
    left=0
    [ "$turn" = 1 ] && left="$(cooldown_left)"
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
    sleep 3
done

printf 'pid %s  %s  running  %s\n' "$$" "$(date '+%H:%M:%S')" "$label" > "$ticket"
ran=1
"$@"
