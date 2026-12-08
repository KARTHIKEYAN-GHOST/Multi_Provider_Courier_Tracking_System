#!/usr/bin/env bash
# Keeps this device in step with GitHub: when the branch has new commits (for example an
# adapter of the AI repair service whose pull request a person merged), pull them, check them
# and redeploy.
#
#   runs as the user service courier-auto-update (install.sh); by hand: make auto-update
#   make auto-update                 # runs until stopped with Ctrl+C
#   infrastructure/auto-update.sh --once
#   infrastructure/auto-update.sh --approve COMMIT   # after a person looked at refused commits
#
# It only ever fast-forwards. It never discards local work, never merges, never pushes:
# if this checkout has commits or changes that stand in the way, it says so and waits.
# Nothing is pulled or deployed while a file that goes into the images (the components'
# folders, infrastructure/, the Makefile) has local changes or untracked files: the images
# are built from this folder, and the checks look at the commit only (bug fixes 4a).
# One run at a time per checkout (a lock in .git).
#
# Code the AI wrote reaches this device only after a person merged it, and never runs here
# outside the sandbox:
#   0. (S4) The AI repair service never pushes to the branch; it opens a pull request. Before
#      anything is pulled, every new commit must have come through a pull request merged on
#      GitHub (and not by the AI's own account). A commit pushed straight to the branch is
#      not pulled; a person looks at it and runs --approve.
#   1. Before anything is pulled, every commit of the AI repair service is checked
#      (courier-ai-repair/ai_repair/deploy_gate.py): it may change only one adapter, its
#      tests and fixtures, and for a new courier the queues, worker service and migration
#      exactly as the templates write them. If one does more, nothing is pulled; a person
#      looks at it and runs --approve, or removes it on GitHub.
#   2. The checks (make check-update) run the adapters' tests in the bubblewrap sandbox, on
#      the tracked files only: no network, no .env, no worker tokens; then the SDK's host
#      tests (broker, Redis, the contained browser: run make setup-browser once as this user).
#
# Nothing is built here: CI publishes the images of every commit on main whose tests passed
# (.github/workflows/ci.yml, job "images"). After the checks, this waits until the images of the
# new commit are published (infrastructure/images.sh), then the deploy pulls them with
# COURIER_TAG=<commit> and restarts only the services whose image or settings changed. Images
# that do not appear in time: nothing is deployed, what is running stays as it was, and every
# later look checks once more whether they appeared (a newer merge brings images of its own).
#
# Settings (environment):
#   AUTO_UPDATE_BRANCH      branch to follow                    (default: main)
#                           (another one needs COURIER_BUILD_LOCALLY=true: CI publishes
#                           images for main only)
#   AUTO_UPDATE_INTERVAL_S  seconds between looks at GitHub     (default: 120)
#   AUTO_UPDATE_FETCH_TIMEOUT_S  longest a look at GitHub may take (default: 120); a
#                           connection that stalls is given up and tried again next time
#   AUTO_UPDATE_CHECK       command that must succeed before deploying; empty = none
#                           (default: make check-update; the adapters' part in the sandbox)
#   AUTO_UPDATE_GITHUB_TOKEN  read-only token for GitHub's API, to see who merged what
#                           (needed for a private repository; environment or .env)
#   AUTO_UPDATE_AI_LOGIN    GitHub account of the AI repair service's token; a pull request
#                           that account merged itself does not count. Required while step 0
#                           is on; "same-as-owner" when that token is your own account (then
#                           a warning on every run; nothing is pulled while it is unset)
#   AUTO_UPDATE_REQUIRE_PULL_REQUEST  false = skip step 0 (a repository not on GitHub)
#   AUTO_UPDATE_DEPLOY      command that puts the new code into service
#                           (default: make deploy: the stack, worker tokens for new adapters,
#                           and every courier's worker, so an adapter the AI wrote starts by itself)
#   AUTO_UPDATE_IMAGE_WAIT_S  longest wait for CI to publish a new commit's images (default: 1800,
#                           looking every COURIER_IMAGE_POLL_S, default 30)
#   COURIER_BUILD_LOCALLY   true = build the images on this device instead of pulling them, and
#                           wait for nothing (development; make deploy reads it too)
set -u

cd "$(dirname "$0")/.." || exit 1
BRANCH=${AUTO_UPDATE_BRANCH:-main}
INTERVAL=${AUTO_UPDATE_INTERVAL_S:-120}
FETCH_TIMEOUT=${AUTO_UPDATE_FETCH_TIMEOUT_S:-120}
CHECK=${AUTO_UPDATE_CHECK-make check-update}
DEPLOY=${AUTO_UPDATE_DEPLOY-make deploy}
IMAGE_WAIT=${AUTO_UPDATE_IMAGE_WAIT_S:-1800}
[[ $IMAGE_WAIT =~ ^[0-9]{1,6}$ ]] || { echo "AUTO_UPDATE_IMAGE_WAIT_S must be a number of seconds" >&2; exit 2; }
BUILD_LOCALLY=${COURIER_BUILD_LOCALLY:-false}
# CI publishes images for commits on main only: following another branch, every deploy would
# wait for images that never come. Said at the start instead of after a 30-minute wait.
if [ "$BRANCH" != main ] && [ -n "$DEPLOY" ] && [ "$BUILD_LOCALLY" != true ]; then
    echo "CI publishes images for main only: to follow '$BRANCH', build them here with" >&2
    echo "COURIER_BUILD_LOCALLY=true (infrastructure/test-stack/stack.sh follow does)" >&2
    exit 2
fi

# Set only by --approve below; one left in the environment (make exports its command-line
# variables) must not turn every round into an approval.
APPROVE=
APPROVE_COMMIT=

PENDING="$(git rev-parse --git-dir)/courier-auto-update-pending"
LOG="$(git rev-parse --git-dir)/courier-auto-update-check.log"
GATED="$(git rev-parse --git-dir)/courier-auto-update-gate-refused"
LOCK="$(git rev-parse --git-dir)/courier-auto-update.lock"
#: The commit deployed last: the checks of a pull request that changed one adapter only since
#: then run that adapter's checks only (deploy_gate.only_adapter; the owner's choice, 2026-12-06).
DEPLOYED="$(git rev-parse --git-dir)/courier-auto-update-deployed"
#: What goes into the images or decides how they are built and run.
BUILT=(courier-engine courier-adapters courier-contracts courier-ai-repair
       infrastructure Makefile .dockerignore)

say() { printf '%s  %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*"; }

# Two runs at once (the loop and a --once, say) could merge and deploy over each other: each
# round holds a lock in .git. $1: how many seconds to wait for a round that is under way.
locked() {
    local wait=$1
    shift
    (
        if ! flock -w "$wait" 9; then
            say "another automatic update is busy in this checkout; this one does nothing"
            exit 1
        fi
        "$@"
    ) 9>"$LOCK"
}

# Local changes or untracked files in what the images are built from. Ignored files (.venv,
# worker tokens) are not listed: they are not code.
local_changes() {
    git status --porcelain --untracked-files=all -- "${BUILT[@]}"
}

# The gate is the version in this checkout, not the one being pulled: new commits cannot
# change the rules they are checked by.
gate() {
    (cd courier-ai-repair && AUTO_UPDATE_BRANCH=$BRANCH \
        uv run --quiet --frozen python -m ai_repair.deploy_gate gate .. "$1" "$2" 9>&-)
}

# Whether CI published the images of commit $1 (infrastructure/images.sh). The first time it
# waits for them (AUTO_UPDATE_IMAGE_WAIT_S); after it gave up ($2 is "noimages:<commit>") every
# later look asks once, quietly, so that the loop still sees newer commits.
images_published() {
    local sha=$1 state=$2
    if [ "$state" = "noimages:$sha" ]; then
        infrastructure/images.sh exists "$sha" >/dev/null 2>&1 9>&- && return 0
        return 1
    fi
    COURIER_IMAGE_WAIT_S=$IMAGE_WAIT infrastructure/images.sh wait "$sha" 9>&- && return 0
    say "NO IMAGES: CI did not publish the images of $(git rev-parse --short=12 "$sha") in time (did its"
    say "tests fail? GitHub: Actions). Nothing was deployed; what is running stays as it was. Every"
    say "later look checks again; a newer merge brings images of its own. To build them here"
    say "instead: COURIER_BUILD_LOCALLY=true infrastructure/auto-update.sh --once"
    return 1
}

update_once() {
    if [ "$(git rev-parse --abbrev-ref HEAD)" != "$BRANCH" ]; then
        say "this checkout is not on '$BRANCH'; nothing is updated"
        return 1
    fi
    local here there changed fetched=1
    changed=$(local_changes)
    if [ -n "$changed" ]; then
        say "local changes in what the images are built from; nothing is pulled or deployed until"
        say "they are committed or removed (see: git status):"
        printf '%s\n' "$changed" | head -10 | sed 's/^/    /'
        return 1
    fi
    here=$(git rev-parse HEAD)
    if timeout "$FETCH_TIMEOUT" git fetch --quiet origin "$BRANCH" 2>/dev/null 9>&-; then
        there=$(git rev-parse "origin/$BRANCH")
    else
        # Nothing new is pulled, but a deployment that failed earlier is still tried again.
        say "GitHub could not be reached; trying again later"
        fetched=0
        there=$here
    fi
    if [ "${APPROVE:-}" = 1 ]; then
        approved "$here" "$there" "$fetched" || return 1
        # Approving failed checks: what GitHub has beyond this commit is not part of it.
        [ -s "$GATED" ] || there=$here
    fi
    if [ "$here" != "$there" ] && ! git merge-base --is-ancestor "$there" "$here"; then
        # (When this checkout is merely ahead, with commits not pushed yet, there is nothing to pull.)
        if ! git merge-base --is-ancestor "$here" "$there"; then
            say "this checkout and GitHub have gone different ways; update it by hand (git pull --rebase)"
            return 1
        fi
        if [ "$(cat "$GATED" 2>/dev/null)" = "$here $there" ] && [ "${APPROVE:-}" != 1 ]; then
            return 1   # refused already; wait for a person (--approve) or a different branch
        fi
        say "new on GitHub:"
        git --no-pager log --format='    %h %an: %s' "$here..$there"
        if [ "${APPROVE:-}" = 1 ]; then
            say "approved by hand: the gate is not asked about these commits"
        else
            gate "$here" "$there"
            case $? in
                0) ;;
                3)  say "GitHub could not say how these commits arrived; trying again later"
                    return 1 ;;
                4)  say "NOT CONFIGURED: set AUTO_UPDATE_AI_LOGIN in .env (above says how); nothing was pulled"
                    return 1 ;;
                1)  echo "$here $there" >"$GATED"
                    say "REFUSED: a commit did not come through a merged pull request, or a commit of the"
                    say "AI repair service changes something it may not (above). Nothing was pulled; what"
                    say "is running stays as it was. Approving takes every commit listed above as it is,"
                    say "without the gate's content check, so look at all of their changes first:"
                    say "    git log -p $(git rev-parse --short=12 "$here")..$(git rev-parse --short=12 "$there")"
                    say "then take exactly these commits with:"
                    say "    infrastructure/auto-update.sh --approve $(git rev-parse --short=12 "$there")"
                    return 1 ;;
                *)  # 2 or anything else: the gate could not run (a missing tool, a git error).
                    # Not a refusal: nothing is pulled, and it is tried again at the next look.
                    say "the new commits could not be checked (above); nothing was pulled; trying again later"
                    return 1 ;;
            esac
        fi
        rm -f "$GATED"
        if ! git merge --ff-only --quiet "$there" 2>/dev/null 9>&-; then
            say "could not update: local changes stand in the way of the new commits (see: git status)"
            return 1
        fi
        say "updated to $(git rev-parse --short HEAD)"
        git rev-parse HEAD >"$PENDING"
    fi
    # Pulled but not in service yet: this pull, or an earlier one whose deployment failed.
    [ -f "$PENDING" ] || return 0
    local head state
    head=$(git rev-parse HEAD)
    state=$(cat "$PENDING")
    if [ "$state" = "refused:$head" ]; then
        return 1   # its checks failed; wait for a newer commit instead of running them again
    fi
    # The checks and the deploy do not get the lock's descriptor: a process they leave running
    # (a worker started in the background) would hold the lock, and every later round would
    # find it busy (bug fixes 4a). The checks passed already when only the images were missing.
    if [ -n "$CHECK" ] && [ "$state" != "noimages:$head" ]; then
        say "checking: $CHECK"
        if ! DEPLOY_CHECK_SINCE=$(cat "$DEPLOYED" 2>/dev/null || true) bash -c "$CHECK" >"$LOG" 2>&1 9>&-; then
            say "CHECKS FAILED. The new code is in this folder but was NOT deployed; what is running"
            say "stays as it was. Details: $LOG"
            say "To run them again on this commit: infrastructure/auto-update.sh --approve $(git rev-parse --short=12 HEAD)"
            echo "refused:$(git rev-parse HEAD)" >"$PENDING"
            return 1
        fi
    fi
    if [ -n "$DEPLOY" ] && [ "$BUILD_LOCALLY" != true ] && ! images_published "$head" "$state"; then
        echo "noimages:$head" >"$PENDING"
        return 1
    fi
    if [ -n "$DEPLOY" ]; then
        say "deploying: $DEPLOY"
        if ! COURIER_TAG=$head bash -c "$DEPLOY" 9>&-; then
            say "DEPLOYING FAILED: some of the new code may be running (a worker that does not stay"
            say "up, say; see above). Nothing is rolled back; it is tried again at the next look"
            return 1
        fi
    fi
    rm -f "$PENDING"
    # Only a commit whose checks ran is a base to narrow them against (review).
    if [ -n "$CHECK" ]; then git rev-parse HEAD >"$DEPLOYED"; else rm -f "$DEPLOYED"; fi
    say "done: this device runs $(git rev-parse --short HEAD)"
}

# --approve COMMIT: whether the person approved exactly what was refused and shown (bug fixes
# 4a). The refusal records where this checkout was and what GitHub had ("here there"); COMMIT
# must be the one the refusal printed, and neither side may have moved since: otherwise the
# person would approve commits they were not shown (a newer refusal by the loop, a commit that
# arrived since, a revert of a refused commit left out). Or COMMIT is this checkout's commit
# whose checks failed: they run again. $1 here, $2 there, $3 whether GitHub could be reached.
approved() {
    local here=$1 there=$2 fetched=$3 named="" gated_here="" gated_there=""
    if [ "${#APPROVE_COMMIT}" -ge 7 ]; then
        named=$(git rev-parse --verify --quiet "${APPROVE_COMMIT}^{commit}" 2>/dev/null)
    fi
    if [ -z "$named" ]; then
        say "--approve needs the commit the refusal printed (at least 7 characters); nothing was approved"
        return 1
    fi
    if [ -s "$GATED" ]; then
        read -r gated_here gated_there <"$GATED"
    fi
    if [ -n "$gated_there" ] && [ "$named" = "$gated_there" ]; then
        if [ "$fetched" != 1 ]; then
            say "nothing was approved: GitHub must be reachable to see that nothing arrived since"
            return 1
        elif [ "$here" != "$gated_here" ]; then
            rm -f "$GATED"
            say "this checkout moved since the refusal; nothing was approved (the next look shows what is new)"
            return 1
        elif [ "$there" != "$gated_there" ]; then
            # Taking only the refused commits would leave out what came after them, such as a
            # person's revert of one of them; taking the newer ones too would approve what nobody
            # was shown. So neither: the next look checks them all again and shows them.
            say "newer commits arrived on GitHub since the refusal; nothing was approved. The next look"
            say "checks them all and shows them (now: infrastructure/auto-update.sh --once); approve then"
            return 1
        fi
        return 0
    fi
    if [ "$named" = "$here" ] && [ "$(cat "$PENDING" 2>/dev/null)" = "refused:$here" ]; then
        say "approved by hand: the checks of $(git rev-parse --short HEAD) run again"
        echo "$here" >"$PENDING"
        rm -f "$GATED"   # what GitHub has beyond this commit is checked at the next look
        return 0
    fi
    if [ -n "$gated_here" ] && [ -z "$gated_there" ]; then
        say "the refusal was recorded by an older version of this script; nothing was approved. The"
        say "next look refuses again and prints the commit to name (now: infrastructure/auto-update.sh --once)"
    elif [ -n "$gated_there" ]; then
        say "$APPROVE_COMMIT is not what was refused last (that is $(git rev-parse --short=12 "$gated_there"),"
        say "printed with the refusal); nothing was approved"
    else
        say "nothing was refused; there is nothing to approve"
    fi
    return 1
}

if [ "${1:-}" = "--approve" ]; then
    # A person looked at the refused commits and takes them; the checks still run, sandboxed.
    if [ $# -ne 2 ]; then
        say "usage: infrastructure/auto-update.sh --approve COMMIT   (the commit the refusal printed)"
        exit 2
    fi
    # Waits for a round of the loop that is under way (a deploy takes minutes; a wait for the
    # images of a new commit up to AUTO_UPDATE_IMAGE_WAIT_S).
    APPROVE=1 APPROVE_COMMIT=$2 locked $((IMAGE_WAIT + 1800)) update_once
    exit $?
fi
if [ "${1:-}" = "--once" ]; then
    locked 0 update_once
    exit $?
fi
say "following '$BRANCH' on GitHub every ${INTERVAL}s. Stop with Ctrl+C."
while true; do
    locked 0 update_once
    sleep "$INTERVAL"
done
