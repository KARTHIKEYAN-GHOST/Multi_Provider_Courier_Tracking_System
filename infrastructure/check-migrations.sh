#!/usr/bin/env bash
# Refuses changes that would break databases which already applied the migrations:
#
#   infrastructure/check-migrations.sh BASE [HEAD]     (make check-migrations: BASE = origin/main)
#
# A migration that exists at BASE must still exist at HEAD, byte for byte: sqlx stores each
# applied migration's checksum, and a database that applied an earlier version of a file then
# refuses to migrate ("migration N was previously applied but has been modified"). That
# happened with 0021/0022, which were deleted and written again with other content.
# A migration added after BASE must be numbered above every migration of BASE, so a number is
# never used twice. To undo what a migration did, add a new one (see 0021_remove_real_couriers.sql).
set -euo pipefail
cd "$(dirname "$0")/.."
BASE=${1:?usage: check-migrations.sh BASE [HEAD]}
HEAD=${2:-HEAD}
DIR=courier-engine/migrations
# No usable BASE (for example github.event.before on the first push of a new branch, which is
# all zeros): compare with origin/main instead. With neither, refuse: a check that cannot
# compare must not pass (bug fixes L58).
if ! git cat-file -e "$BASE^{commit}" 2>/dev/null; then
    if git cat-file -e "origin/main^{commit}" 2>/dev/null; then
        echo "check-migrations: $BASE is not a commit here; comparing with origin/main instead"
        BASE=origin/main
    else
        echo "check-migrations: $BASE is not a commit here, and there is no origin/main to compare with" >&2
        echo "(fetch it first: git fetch origin main)" >&2
        exit 1
    fi
fi
failed=0
while IFS=$'\t' read -r status path rest; do
    case "$status" in
        A) ;;
        *) echo "REFUSED: $path was changed after it was released (git status $status${rest:+ -> $rest})"
           failed=1 ;;
    esac
done < <(git diff --no-renames --name-status "$BASE" "$HEAD" -- "$DIR" | sed 's/^\([A-Z]\)[0-9]*/\1/')
highest=$(git ls-tree --name-only "$BASE" "$DIR/" | sed -nE 's#.*/([0-9]{4})_.*\.sql$#\1#p' | sort -n | tail -1)
for path in $(git diff --no-renames --name-only --diff-filter=A "$BASE" "$HEAD" -- "$DIR"); do
    number=$(basename "$path" | sed -nE 's/^([0-9]{4})_.*\.sql$/\1/p')
    if [ -z "$number" ]; then
        echo "REFUSED: $path is not named NNNN_<what>.sql"; failed=1
    elif [ -n "$highest" ] && [ $((10#$number)) -le $((10#$highest)) ]; then
        echo "REFUSED: $path is numbered $number, not above $highest (the last migration at $BASE)"; failed=1
    fi
done
# Two branches can each add a migration numbered above BASE with the same number; each passes
# on its own, and once both are merged the Engine has two migrations of one version (bug fixes
# 4b). So the numbers at HEAD must all differ.
duplicates=$(git ls-tree --name-only "$HEAD" "$DIR/" | sed -nE 's#.*/([0-9]{4})_.*\.sql$#\1#p' | sort | uniq -d)
for number in $duplicates; do
    echo "REFUSED: more than one migration is numbered $number:" \
        "$(git ls-tree --name-only "$HEAD" "$DIR/" | grep "/${number}_" | xargs -n1 basename | tr '\n' ' ')"
    failed=1
done
if [ "$failed" -ne 0 ]; then
    echo "Released migrations are never changed or removed; add a new migration instead." >&2
    exit 1
fi
echo "migrations: nothing released was changed (compared with $(git rev-parse --short "$BASE"))"
