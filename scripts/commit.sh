#!/usr/bin/env bash
# Commits only the given paths, safely while other agents commit on the same branch.
#
#   scripts/commit.sh -m "fc-timeline: subject" [-m "body paragraph"]... -- <paths...>
#
# It builds the commit in a private index on top of the HEAD it read, then moves the branch
# only if HEAD is still that commit (compare-and-swap), retrying on a race. A plain
# `git commit` from a private index can silently revert someone else's commit when they
# commit between your `read-tree HEAD` and your `commit`; this can't. The shared index and
# everyone else's files are left alone. Doesn't push.
set -eu

msgs=()
while [ $# -gt 0 ]; do
    case "$1" in
        -m) [ $# -ge 2 ] || break; msgs+=(-m "$2"); shift 2 ;;
        --) shift; break ;;
        *) break ;;
    esac
done
if [ ${#msgs[@]} -eq 0 ] || [ $# -eq 0 ]; then
    echo "usage: scripts/commit.sh -m <message> [-m <more>]... -- <paths...>" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
branch="$(git symbolic-ref -q HEAD)" || { echo "commit.sh: HEAD is detached" >&2; exit 2; }
index="$(git rev-parse --git-dir)/commit-sh-$$.index"
trap 'rm -f "$index"' EXIT

for attempt in 1 2 3 4 5 6 7 8; do
    base="$(git rev-parse HEAD)"
    GIT_INDEX_FILE="$index" git read-tree "$base"
    GIT_INDEX_FILE="$index" git add -A -- "$@"
    tree="$(GIT_INDEX_FILE="$index" git write-tree)"
    if [ "$tree" = "$(git rev-parse "$base^{tree}")" ]; then
        echo "commit.sh: nothing to commit in those paths" >&2
        exit 1
    fi
    commit="$(git commit-tree "$tree" -p "$base" "${msgs[@]}")"
    if git update-ref -m "commit.sh" "$branch" "$commit" "$base" 2>/dev/null; then
        # Keep the shared index's entries for these paths at the new HEAD, so `git status`
        # doesn't show them as staged changes. Best effort: another git command may hold it.
        git reset -q -- "$@" 2>/dev/null || true
        git log --oneline -1 "$commit"
        exit 0
    fi
    sleep "$attempt"
done
echo "commit.sh: the branch kept moving; nothing committed, try again" >&2
exit 1
