#!/usr/bin/env bash
# Sets up this machine as a server of the Courier Tracking System, or brings it up to date.
# The whole install (docs/install.md):
#
#   git clone https://github.com/<owner>/<repository>.git && cd <repository>
#   ./install.sh --admin-email you@example.com
#
# Nothing is built here: the images are the ones CI published for this commit (GitHub's
# container registry; infrastructure/images.sh). What it needs: Linux, Docker with Compose 2.24
# or newer usable by this user, git and openssl. It never runs sudo: what needs root once (the
# AI repair service's AppArmor profile) is printed for you to run.
#
# In order: .env (only if there is none: made from the committed template with fresh random
# secrets, never printed, readable by you alone); the images of this commit; PostgreSQL,
# RabbitMQ and Redis; the database migrations; each worker's own accounts and token (existing
# ones are kept as they are); the Engine and every courier's worker; the AI repair service when
# .env sets it up; and the first platform admin, only if there is none, whose API key is
# printed once and stored nowhere.
#
# Run it again at any time: it changes nothing that is in place. It never overwrites .env,
# never changes a password, key or token that exists, and never removes data or volumes.
# Updates afterwards: infrastructure/auto-update.sh (docs/install.md).
set -euo pipefail
umask 077
cd "$(dirname "$0")"

say() { printf 'install: %s\n' "$*"; }
fail() { printf 'install: %s\n' "$*" >&2; exit 1; }

EMAIL=${COURIER_ADMIN_EMAIL:-}
while [ $# -gt 0 ]; do
    case "$1" in
        --admin-email) [ $# -ge 2 ] || fail "--admin-email needs an address"; EMAIL=$2; shift 2 ;;
        --admin-email=*) EMAIL=${1#*=}; shift ;;
        -h|--help) sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) fail "unknown argument: $1 (usage: ./install.sh [--admin-email you@example.com])" ;;
    esac
done
if [ -n "$EMAIL" ] && ! [[ $EMAIL =~ ^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$ ]]; then
    fail "'$EMAIL' does not look like an email address"
fi

# --------------------------------------------------------------------------- what it needs
[ "$(uname -s)" = Linux ] || fail "this installs a Linux server"
for tool in git openssl docker; do
    command -v "$tool" >/dev/null || fail "$tool is not installed (docs/install.md)"
done
docker info >/dev/null 2>&1 \
    || fail "Docker does not answer this user. Start Docker, or let this user use it (as root, once: usermod -aG docker $USER; then log in again)"
compose=$(docker compose version --short 2>/dev/null) || fail "Docker Compose v2 is not installed (the docker-compose-plugin package)"
compose=${compose#v}
# The Compose file needs 2.24: env_file with required: false, and two --env-file.
if [ "$(printf '%s\n2.24.0\n' "$compose" | sort -V | head -1)" != 2.24.0 ]; then
    fail "Docker Compose $compose is too old: 2.24 or newer is needed"
fi
git rev-parse --verify --quiet HEAD >/dev/null || fail "run it inside a clone of the repository"
SHA=$(git rev-parse HEAD)

# --------------------------------------------------------------------------- .env
. infrastructure/lib/dotenv.sh
if [ ! -f .env ]; then
    infrastructure/make-env.sh --server
    say "back up .env somewhere safe: without its CREDENTIAL_MASTER_KEY the stored courier logins cannot be read"
else
    say ".env exists: kept as it is"
fi
dotenv_check .env || fail ".env has lines that are not KEY=value (above); nothing was changed"
setting() { dotenv_get .env "$1" 2>/dev/null || true; }
if [ "$(setting ENABLE_DUMMY_PROVIDER)" = true ]; then
    say "note: ENABLE_DUMMY_PROVIDER=true in .env offers the test couriers, which a server does not run"
fi

# --------------------------------------------------------------------------- the images
infrastructure/images.sh wait "$SHA" \
    || fail "the images of this commit are not published (docs/install.md: CI must have passed on main; private packages need a login)"
infrastructure/images.sh use "$SHA" || fail "the images could not be pulled; nothing was started"

COMPOSE="docker compose --env-file .env --env-file infrastructure/images.env -f infrastructure/docker-compose.yml -p courier"
export COMPOSE

# --------------------------------------------------------------------------- data stores
$COMPOSE pull --quiet postgres rabbitmq redis
# Redis starts with the workers' accounts, so their files first. --keep: an account that
# exists keeps its password, and nothing is removed.
infrastructure/worker-accounts.sh --keep --files
$COMPOSE up -d --wait postgres rabbitmq redis
infrastructure/worker-accounts.sh --keep

# --------------------------------------------------------------------------- the Engine
# The migrations run first (engine-migrate), and the Engine starts only after they succeeded.
say "database migrations and the Engine"
$COMPOSE up -d --no-build --wait
# Tokens of the workers that read one (only those that have none yet), then every worker.
infrastructure/worker-tokens.sh
$COMPOSE --profile couriers up -d --no-build --wait

# --------------------------------------------------------------------------- AI repair service
if [ -n "$(setting AI_REPAIR_GITHUB_REPO)" ]; then
    profile=$(setting AI_REPAIR_APPARMOR)
    loaded=unknown
    if [ -n "$profile" ] && [ "$profile" != courier-ai-repair ]; then
        loaded=yes   # another profile chosen in .env
    elif [ -r /sys/kernel/security/apparmor/profiles ]; then
        if grep -q '^courier-ai-repair ' /sys/kernel/security/apparmor/profiles; then loaded=yes; else loaded=no; fi
    fi
    apparmor="sudo sh -c 'install -m 644 $PWD/infrastructure/apparmor/courier-ai-repair /etc/apparmor.d/courier-ai-repair && apparmor_parser -r -W /etc/apparmor.d/courier-ai-repair'"
    if [ "$loaded" = no ]; then
        say "the AI repair service needs its AppArmor profile (AppArmor 4, Ubuntu 24.04 or newer). Run once, as root:"
        say "    $apparmor"
        say "then ./install.sh again. Everything else is running."
    elif $COMPOSE --profile ai up -d --no-build --wait ai-repair; then
        say "AI repair service: running"
    else
        say "the AI repair service did not start. If its AppArmor profile is not loaded yet, run once:"
        say "    $apparmor"
        say "then ./install.sh again (docker logs courier-ai-repair-1 says more)."
    fi
fi

# --------------------------------------------------------------------------- still up?
# shellcheck disable=SC2046  # one argument per service
infrastructure/deployed-ok.sh courier $($COMPOSE --profile couriers config --services)

# --------------------------------------------------------------------------- first admin
users=$($COMPOSE exec -T engine courier-engine admin list-users) || fail "the Engine could not list its users"
if printf '%s\n' "$users" | awk '$2 == "admin" { found = 1 } END { exit !found }'; then
    say "a platform admin exists already: no new one. Another API key for it:"
    say "    $COMPOSE exec engine courier-engine admin create-api-key --email ADMIN-EMAIL"
elif [ -z "$EMAIL" ]; then
    say "no platform admin yet. Run: ./install.sh --admin-email you@example.com"
    exit 1
else
    out=$($COMPOSE exec -T engine courier-engine admin create-user --email "$EMAIL" --admin) \
        || fail "the platform admin could not be created (a user with this email already exists? see above)"
    key=$(printf '%s\n' "$out" | sed -n 's/^api_key: //p')
    [ -n "$key" ] || fail "the Engine gave no API key"
    say "platform admin $EMAIL created. Its API key, shown this once and stored nowhere:"
    printf '\n    %s\n\n' "$key"
    say "keep it in a password manager now: it cannot be shown again"
fi

port=$(setting ENGINE_HOST_PORT)
say "done: this server runs $(git rev-parse --short=12 HEAD). The API: http://127.0.0.1:${port:-8080} (this machine only;"
say "put an https reverse proxy in front for the internet). Updates: docs/install.md"
say "the command-line tool: ./courier login   (paste an API key), then for example:"
say "    ./courier track \"Sky King\" AB123456789      ./courier list      ./courier help"
say "to use it from anywhere: sudo install -m 755 courier /usr/local/bin/courier"
