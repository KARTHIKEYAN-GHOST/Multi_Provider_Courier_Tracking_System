#!/usr/bin/env bash
# The images this machine runs, as CI published them to GitHub's container registry for a
# commit on main (.github/workflows/ci.yml, job "images"): pulled, never built here.
#
#   infrastructure/images.sh exists SHA   are all four images of that commit published?
#   infrastructure/images.sh wait SHA     waits until they are (./install.sh, auto-update.sh)
#   infrastructure/images.sh use SHA      pulls them and records them in infrastructure/images.env
#
# The images: <prefix>-engine, -adapters (every ordinary worker and the demo site),
# -browser-adapters (workers whose adapter uses a browser) and -ai-repair, each tagged with
# the full commit id. <prefix> is COURIER_IMAGES (environment or .env), else made from this
# checkout's GitHub address: ghcr.io/<owner>/<repository>, lowercase.
#
# infrastructure/images.env (not in Git, not secret) tells Compose which tag each service runs
# (docker-compose.yml, x-engine-image and the others; the Makefile reads it when it exists).
# An image whose content is the same as the one in use keeps its old tag, so `compose up`
# recreates only the services whose image changed. The file is written only when something
# changed, and only after every image was pulled: a failure changes nothing.
#
# Settings (environment):
#   COURIER_IMAGE_WAIT_S   longest `wait` waits, in seconds          (default: 1800)
#   COURIER_IMAGE_POLL_S   seconds between two looks at the registry  (default: 30)
#
# Exit status 0: done / published; 1: not published, or failed (said why).
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
DOCKER=${DOCKER:-docker}
FILE=infrastructure/images.env
NAMES=(engine adapters browser-adapters ai-repair)
WAIT=${COURIER_IMAGE_WAIT_S:-1800}
POLL=${COURIER_IMAGE_POLL_S:-30}
[[ $WAIT =~ ^[0-9]{1,6}$ && $POLL =~ ^[0-9]{1,4}$ ]] || { echo "COURIER_IMAGE_WAIT_S and COURIER_IMAGE_POLL_S are seconds" >&2; exit 2; }
TMP=
trap 'rm -f "${TMP:-}"' EXIT

say() { printf '%s\n' "$*"; }

# The registry and repository the images are under, without the image's own name.
prefix() {
    local value="${COURIER_IMAGES:-}" remote
    if [ -z "$value" ] && [ -f .env ]; then
        value=$(dotenv_get .env COURIER_IMAGES 2>/dev/null) || value=
    fi
    if [ -z "$value" ]; then
        remote=$(git remote get-url origin 2>/dev/null) || remote=
        if [[ $remote =~ github\.com[:/]([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)$ ]]; then
            value="ghcr.io/${BASH_REMATCH[1]}/${BASH_REMATCH[2]%.git}"
            value=${value,,}
        fi
    fi
    if ! [[ $value =~ ^[a-z0-9.-]+(:[0-9]+)?(/[a-z0-9._-]+)+$ ]]; then
        say "the images' address is not known: set COURIER_IMAGES in .env (for example ghcr.io/owner/repository)" >&2
        return 1
    fi
    printf '%s' "$value"
}

# The Compose setting that holds the tag of image $1: COURIER_<NAME>_TAG.
tag_key() { local name=${1^^}; printf 'COURIER_%s_TAG' "${name//-/_}"; }

commit_of() {
    if ! [[ ${1:-} =~ ^[0-9a-f]{40}$ ]]; then
        say "a full commit id (40 hexadecimal characters) is needed, not '${1:-}'" >&2
        return 1
    fi
    printf '%s' "$1"
}

# Status 0 when every image of commit $2 is in the registry under prefix $1. A registry that
# refuses to answer (a private package, or one not published yet) is said once.
HINTED=0
published() {
    local base=$1 sha=$2 name said
    for name in "${NAMES[@]}"; do
        if ! said=$($DOCKER manifest inspect "$base-$name:$sha" 2>&1 >/dev/null); then
            if [ "$HINTED" = 0 ] && [[ $said == *nauthorized* || $said == *denied* ]]; then
                HINTED=1
                say "the registry does not let this machine read $base-$name. If the packages are" >&2
                say "private: make them public on GitHub, or log in once: docker login ghcr.io" >&2
                say "(docs/install.md). If CI never published them yet, wait for it." >&2
            fi
            return 1
        fi
    done
}

cmd_exists() {
    local base sha
    base=$(prefix) && sha=$(commit_of "${1:-}") || return 1
    published "$base" "$sha"
}

cmd_wait() {
    local base sha deadline
    base=$(prefix) && sha=$(commit_of "${1:-}") || return 1
    deadline=$((SECONDS + WAIT))
    if published "$base" "$sha"; then return 0; fi
    say "waiting for CI to publish the images of ${sha:0:12} (at most $((WAIT / 60)) minutes; GitHub: Actions)"
    while [ "$SECONDS" -lt "$deadline" ]; do
        sleep "$POLL"
        if published "$base" "$sha"; then
            say "the images of ${sha:0:12} are published"
            return 0
        fi
    done
    say "the images of ${sha:0:12} were not published within $((WAIT / 60)) minutes" >&2
    return 1
}

cmd_use() {
    local base sha name key old new_id old_id changed=()
    base=$(prefix) && sha=$(commit_of "${1:-}") || return 1
    for name in "${NAMES[@]}"; do
        if ! $DOCKER pull --quiet "$base-$name:$sha" >/dev/null; then
            say "could not pull $base-$name:$sha; nothing was changed" >&2
            return 1
        fi
    done
    TMP=$(mktemp "$FILE.XXXXXX")
    {
        say "# Written by infrastructure/images.sh: the published image each service runs. Not secret."
        say "COURIER_IMAGES=$base"
    } >"$TMP"
    for name in "${NAMES[@]}"; do
        key=$(tag_key "$name")
        old=
        if [ -f "$FILE" ] && [ "$(dotenv_get "$FILE" COURIER_IMAGES 2>/dev/null)" = "$base" ]; then
            old=$(dotenv_get "$FILE" "$key" 2>/dev/null) || old=
        fi
        if [ -n "$old" ] && [ "$old" != "$sha" ] \
            && old_id=$($DOCKER image inspect --format '{{.Id}}' "$base-$name:$old" 2>/dev/null) \
            && new_id=$($DOCKER image inspect --format '{{.Id}}' "$base-$name:$sha" 2>/dev/null) \
            && [ -n "$old_id" ] && [ "$old_id" = "$new_id" ]; then
            say "$key=$old" >>"$TMP"   # the same image: its services are not restarted
            continue
        fi
        [ "$old" = "$sha" ] || changed+=("$name")
        say "$key=$sha" >>"$TMP"
    done
    if [ -f "$FILE" ] && cmp -s "$TMP" "$FILE"; then
        say "images: as before (${sha:0:12})"
        return 0
    fi
    chmod 644 "$TMP"
    mv "$TMP" "$FILE"
    say "images of ${sha:0:12} recorded in $FILE; new: ${changed[*]:-none}"
}

case "${1:-}" in
    exists) cmd_exists "${2:-}" ;;
    wait) cmd_wait "${2:-}" ;;
    use) cmd_use "${2:-}" ;;
    prefix) prefix && echo ;;
    *) say "usage: infrastructure/images.sh exists|wait|use COMMIT, or prefix" >&2; exit 2 ;;
esac
