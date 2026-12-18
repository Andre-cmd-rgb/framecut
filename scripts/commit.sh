#!/usr/bin/env bash
# Commits only the given paths, safely while other agents commit on the same branch.
#
#   scripts/commit.sh [--no-check] -m "fc-timeline: subject" [-m "body paragraph"]... -- <paths...>
#
# It builds the commit in a private index on top of the HEAD it read, then moves the branch
# only if HEAD is still that commit (compare-and-swap), retrying on a race. A plain
# `git commit` from a private index can silently revert someone else's commit when they
# commit between your `read-tree HEAD` and your `commit`; this can't. The shared index and
# everyone else's files are left alone. Doesn't push.
#
# Guard against semantic races: the CAS stops textual reverts, not a commit whose check ran
# before someone else changed code it depends on. scripts/remote.sh records each passing
# check in target/.remote/checks/ (the check commit, so the exact contents checked, its
# base and its paths). Before committing, this looks for the newest record whose paths cover
# every file the commit changes and whose contents equal the commit's. With one:
#   - HEAD still at the check's base: fine.
#   - Otherwise it lists files changed in base..HEAD under the committed crates, their
#     workspace dependencies (transitively) and the workspace build files (Cargo.toml,
#     Cargo.lock, .cargo/, rust-toolchain); files whose HEAD contents equal what the check
#     had are fine (an earlier commit of the same checked set). Any left: refused, re-run
#     the check. Every crate counts when the commit changes a workspace build file.
# Without one: a docs-only commit (*.md, docs/, previews/) gets a warning, anything else is
# refused. --no-check skips the guard (say why in the commit message).

main() {
set -eu

msgs=() guard=1
while [ $# -gt 0 ]; do
    case "$1" in
        -m) [ $# -ge 2 ] || break; msgs+=(-m "$2"); shift 2 ;;
        --no-check) guard=0; shift ;;
        --) shift; break ;;
        *) break ;;
    esac
done
if [ ${#msgs[@]} -eq 0 ] || [ $# -eq 0 ]; then
    echo "usage: scripts/commit.sh [--no-check] -m <message> [-m <more>]... -- <paths...>" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
branch="$(git symbolic-ref -q HEAD)" || { echo "commit.sh: HEAD is detached" >&2; exit 2; }
index="$(git rev-parse --git-dir)/commit-sh-$$.index"
trap 'rm -f "$index"' EXIT
records="target/.remote/checks"

in_list() { case " $2 " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
# Workspace crates a crate depends on (normal, dev, build, target-specific), from its manifest.
deps_of() {
    [ -f "crates/$1/Cargo.toml" ] || return 0
    sed -n -E 's/^[[:space:]]*(fc-[a-z0-9-]+)[[:space:]]*(\.workspace|=).*/\1/p' "crates/$1/Cargo.toml" | sort -u
}
# Lines of list $1 that are also in list $2 (newline-separated).
both() { [ -n "$1" ] && [ -n "$2" ] && printf '%s\n' "$1" | grep -Fx -f <(printf '%s\n' "$2") || true; }
# Whether file $1 is covered by one of the recorded paths in $2 (newline-separated).
covered() {
    local q
    while IFS= read -r q; do
        [ -n "$q" ] || continue
        q="${q%/}"
        if [ "$q" = . ] || [ "$1" = "$q" ] || [ "${1#"$q"/}" != "$1" ]; then return 0; fi
    done <<< "$2"
    return 1
}

# Returns 0 to commit, 1 to refuse. Uses $base, $tree and the paths in "$@".
check_guard() {
    local files f rec check cbase rpaths found="" crates="" all=0 c d changed problem
    files="$(git diff --name-only "$base" "$tree")"
    [ -n "$files" ] || return 0
    # The newest passing check that covers every changed file and had the same contents.
    if [ -d "$records" ]; then
        local now key val
        printf -v now '%(%s)T' -1
        # Newest first (names start with the record's Unix time); records older than 3 days
        # are deleted.
        for rec in $(ls -r "$records" 2>/dev/null); do
            case "$rec" in [0-9]*-*) ;; *) continue ;; esac
            case "${rec%%-*}" in *[!0-9]*) continue ;; esac
            if [ "$(( now - ${rec%%-*} ))" -gt 259200 ]; then
                rm -f "$records/$rec"; continue
            fi
            rec="$records/$rec"
            check="" cbase="" rpaths=""
            while read -r key val; do
                case "$key" in
                    check) check="$val" ;;
                    base) cbase="$val" ;;
                    path) rpaths="$rpaths$val"$'\n' ;;
                esac
            done < "$rec"
            [ -n "$check" ] && [ -n "$cbase" ] && [ -n "$rpaths" ] || continue
            git cat-file -e "$check^{commit}" 2>/dev/null || continue
            git cat-file -e "$cbase^{commit}" 2>/dev/null || continue
            local ok=1
            while IFS= read -r f; do covered "$f" "$rpaths" || { ok=0; break; }; done <<< "$files"
            [ "$ok" = 1 ] || continue
            # Same contents (a deleted file is absent from both trees).
            [ -z "$(both "$files" "$(git diff --name-only "$check" "$tree")")" ] || continue
            found="$rec"
            break
        done
    fi

    if [ -z "$found" ]; then
        if ! printf '%s\n' "$files" | grep -qvE '(\.md$|^docs/|^previews/)'; then
            echo "commit.sh: warning: no passing remote check of these files (docs only, committing)" >&2
            return 0
        fi
        echo "commit.sh: refused: no passing remote check covers these files with these contents." >&2
        echo "  Run scripts/remote.sh -- $* (then commit), or pass --no-check if no check applies." >&2
        return 1
    fi
    [ "$cbase" = "$base" ] && return 0

    # Crates the commit touches, plus their workspace dependencies, transitively.
    while IFS= read -r f; do
        case "$f" in
            crates/*) c="${f#crates/}"; c="${c%%/*}"; in_list "$c" "$crates" || crates="$crates $c" ;;
            Cargo.toml|Cargo.lock|.cargo/*|rust-toolchain*) all=1 ;;
        esac
    done <<< "$files"
    local more=1
    while [ "$more" = 1 ]; do
        more=0
        for c in $crates; do
            for d in $(deps_of "$c"); do
                in_list "$d" "$crates" || { crates="$crates $d"; more=1; }
            done
        done
    done

    # Files that matter, changed since the check's base, whose HEAD contents differ from
    # what the check built with.
    changed="$(git diff --name-only "$cbase" "$base" | while IFS= read -r f; do
        case "$f" in
            Cargo.toml|Cargo.lock|.cargo/*|rust-toolchain*) echo "$f" ;;
            crates/*) c="${f#crates/}"; c="${c%%/*}"
                      if [ "$all" = 1 ] || in_list "$c" "$crates"; then echo "$f"; fi ;;
        esac
    done)"
    [ -n "$changed" ] || return 0
    problem="$(both "$changed" "$(git diff --name-only "$check" "$base")")"
    [ -n "$problem" ] || return 0
    echo "commit.sh: refused: re-run scripts/remote.sh -- $*" >&2
    echo "  since your check (base ${cbase:0:8}), HEAD changed code your commit builds on:" >&2
    printf '%s\n' "$problem" | head -15 | sed 's/^/    /' >&2
    [ "$(printf '%s\n' "$problem" | wc -l)" -le 15 ] || echo "    ..." >&2
    echo "  (--no-check commits anyway)" >&2
    return 1
}

for attempt in 1 2 3 4 5 6 7 8; do
    base="$(git rev-parse HEAD)"
    GIT_INDEX_FILE="$index" git read-tree "$base"
    GIT_INDEX_FILE="$index" git add -A -- "$@"
    tree="$(GIT_INDEX_FILE="$index" git write-tree)"
    if [ "$tree" = "$(git rev-parse "$base^{tree}")" ]; then
        echo "commit.sh: nothing to commit in those paths" >&2
        exit 1
    fi
    if [ "$guard" = 1 ] && ! check_guard "$@"; then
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
}
# Parsed whole before it runs, so replacing this file (even in place) can't break a running
# copy. Keep the exit on the same line.
main "$@"; exit $?
