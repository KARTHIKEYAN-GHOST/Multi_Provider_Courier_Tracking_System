#!/usr/bin/env bash
# Changes the master key that encrypts the stored logins (DAF Phase 18; docs/secrets.md):
#
#   make rotate-master-key          puts a new key in .env and keeps the old one beside it.
#                                   Then `make up`: the Engine reads with both and moves every
#                                   stored value to the new key when it starts.
#   make rotate-master-key-finish   asks the running Engine whether anything still needs the old
#                                   key, and removes it from .env when nothing does.
#
# Nobody types a login again. No key is printed or put on a command line. .env is written once, as
# a whole: an interrupted run leaves the old file.
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
COMPOSE=${COMPOSE:-docker compose --env-file .env -f infrastructure/docker-compose.yml -p courier}
umask 077

[ -f .env ] || { echo "no .env here (make env creates one)" >&2; exit 1; }
dotenv_check .env
get() { dotenv_get .env "$1" || true; }
current=$(get CREDENTIAL_MASTER_KEY) previous=$(get CREDENTIAL_MASTER_KEY_PREVIOUS)
version=$(get CREDENTIAL_KEY_VERSION)
version=${version:-1}

tmp=
trap 'rm -f ${tmp:+"$tmp"}' EXIT
new_file() {
    tmp=$(mktemp .env.rotate.XXXXXX)
    chmod --reference=.env "$tmp"
    cat .env >"$tmp"
}

case "${1:-}" in
"")
    if [ -n "$previous" ]; then
        echo "a change of the master key is already under way: make up, then make rotate-master-key-finish" >&2
        exit 1
    fi
    [[ $current =~ ^[0-9a-fA-F]{64}$ ]] \
        || { echo "CREDENTIAL_MASTER_KEY in .env is not set to a key; there is nothing to change (make master-key makes a first one)" >&2; exit 1; }
    [[ $version =~ ^[1-9][0-9]{0,8}$ ]] \
        || { echo "CREDENTIAL_KEY_VERSION in .env is not a whole number from 1" >&2; exit 1; }
    new=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
    [[ $new =~ ^[0-9a-f]{64}$ ]] || { echo "no random key could be made; nothing was changed" >&2; exit 1; }
    new_file
    dotenv_set "$tmp" CREDENTIAL_MASTER_KEY_PREVIOUS "$current"
    dotenv_set "$tmp" CREDENTIAL_MASTER_KEY "$new"
    dotenv_set "$tmp" CREDENTIAL_KEY_VERSION "$((version + 1))"
    mv "$tmp" .env
    echo "A new master key (version $((version + 1))) is in .env; the old one is kept beside it."
    echo "1. Back up .env somewhere safe, and keep the old backup for as long as you keep database backups from before."
    echo "2. make up                          (the Engine moves everything to the new key when it starts)"
    echo "3. make rotate-master-key-finish    (removes the old key once nothing needs it)"
    ;;
--finish)
    [ -n "$previous" ] || { echo "no change of the master key is under way"; exit 0; }
    # What the running Engine holds is asked, not .env: it may still be the one from before.
    if ! $COMPOSE exec -T engine sh -c '[ -n "$CREDENTIAL_MASTER_KEY_PREVIOUS" ] && [ "$CREDENTIAL_KEY_VERSION" = "$1" ]' sh "$version"; then
        echo "the Engine is not running with the new key yet: make up, then run this again; nothing was changed" >&2
        exit 1
    fi
    if ! $COMPOSE exec -T engine courier-engine admin check-secrets; then
        echo "the old key stays in .env; nothing was changed" >&2
        exit 1
    fi
    new_file
    dotenv_set "$tmp" CREDENTIAL_MASTER_KEY_PREVIOUS ""
    mv "$tmp" .env
    echo "The old master key is out of .env. Run make up, so that the Engine forgets it too."
    ;;
*)
    echo "usage: rotate-master-key.sh [--finish]" >&2
    exit 2
    ;;
esac
