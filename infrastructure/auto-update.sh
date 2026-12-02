#!/usr/bin/env bash
# Keeps this device in step with GitHub: when the branch has new commits (for example an
# adapter of the AI repair service whose pull request a person merged), pull them, check them
# and redeploy.
#
#   make auto-update                 # runs until stopped with Ctrl+C
#   infrastructure/auto-update.sh --once
#   infrastructure/auto-update.sh --approve   # after a person looked at refused commits
#
# It only ever fast-forwards. It never discards local work, never merges, never pushes:
# if this checkout has commits or changes that stand in the way, it says so and waits.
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
#      the tracked files only: no network, no .env, no worker tokens.
#
# Settings (environment):
#   AUTO_UPDATE_BRANCH      branch to follow                    (default: main)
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
set -u

cd "$(dirname "$0")/.." || exit 1
BRANCH=${AUTO_UPDATE_BRANCH:-main}
INTERVAL=${AUTO_UPDATE_INTERVAL_S:-120}
FETCH_TIMEOUT=${AUTO_UPDATE_FETCH_TIMEOUT_S:-120}
CHECK=${AUTO_UPDATE_CHECK-make check-update}
DEPLOY=${AUTO_UPDATE_DEPLOY-make deploy}

PENDING="$(git rev-parse --git-dir)/courier-auto-update-pending"
LOG="$(git rev-parse --git-dir)/courier-auto-update-check.log"
GATED="$(git rev-parse --git-dir)/courier-auto-update-gate-refused"

say() { printf '%s  %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*"; }

# The gate is the version in this checkout, not the one being pulled: new commits cannot
# change the rules they are checked by.
gate() {
    (cd courier-ai-repair && AUTO_UPDATE_BRANCH=$BRANCH \
        uv run --quiet --frozen python -m ai_repair.deploy_gate gate .. "$1" "$2")
}

update_once() {
    if [ "$(git rev-parse --abbrev-ref HEAD)" != "$BRANCH" ]; then
        say "this checkout is not on '$BRANCH'; nothing is updated"
        return 1
    fi
    if ! timeout "$FETCH_TIMEOUT" git fetch --quiet origin "$BRANCH" 2>/dev/null; then
        say "GitHub could not be reached; trying again later"
        return 1
    fi
    local here there
    here=$(git rev-parse HEAD)
    there=$(git rev-parse "origin/$BRANCH")
    if [ "$here" != "$there" ] && ! git merge-base --is-ancestor "$there" "$here"; then
        # (When this checkout is merely ahead, with commits not pushed yet, there is nothing to pull.)
        if ! git merge-base --is-ancestor "$here" "$there"; then
            say "this checkout and GitHub have gone different ways; update it by hand (git pull --rebase)"
            return 1
        fi
        if [ "$(cat "$GATED" 2>/dev/null)" = "$there" ] && [ "${APPROVE:-}" != 1 ]; then
            return 1   # refused already; wait for a person (--approve) or a different branch
        fi
        say "new on GitHub:"
        git log --format='    %h %an: %s' "$here..$there"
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
                *)  echo "$there" >"$GATED"
                    say "REFUSED: a commit did not come through a merged pull request, or a commit of the"
                    say "AI repair service changes something it may not (above). Nothing was pulled; what"
                    say "is running stays as it was. After looking at the commits, take them with:"
                    say "    infrastructure/auto-update.sh --approve"
                    return 1 ;;
            esac
        fi
        rm -f "$GATED"
        if ! git merge --ff-only --quiet "$there" 2>/dev/null; then
            say "could not update: local changes stand in the way of the new commits (see: git status)"
            return 1
        fi
        say "updated to $(git rev-parse --short HEAD)"
        git rev-parse HEAD >"$PENDING"
    fi
    # Pulled but not in service yet: this pull, or an earlier one whose deployment failed.
    [ -f "$PENDING" ] || return 0
    if [ "$(cat "$PENDING")" = "refused:$(git rev-parse HEAD)" ]; then
        return 1   # its checks failed; wait for a newer commit instead of running them again
    fi
    if [ -n "$CHECK" ]; then
        say "checking: $CHECK"
        if ! bash -c "$CHECK" >"$LOG" 2>&1; then
            say "CHECKS FAILED. The new code is in this folder but was NOT deployed; what is running"
            say "stays as it was. Details: $LOG"
            echo "refused:$(git rev-parse HEAD)" >"$PENDING"
            return 1
        fi
    fi
    if [ -n "$DEPLOY" ]; then
        say "deploying: $DEPLOY"
        if ! bash -c "$DEPLOY"; then
            say "DEPLOYING FAILED; it is tried again at the next look"
            return 1
        fi
    fi
    rm -f "$PENDING"
    say "done: this device runs $(git rev-parse --short HEAD)"
}

if [ "${1:-}" = "--approve" ]; then
    # A person looked at the refused commits and takes them; the checks still run, sandboxed.
    APPROVE=1 update_once
    exit $?
fi
if [ "${1:-}" = "--once" ]; then
    update_once
    exit $?
fi
say "following '$BRANCH' on GitHub every ${INTERVAL}s. Stop with Ctrl+C."
while true; do
    update_once
    sleep "$INTERVAL"
done
