#!/usr/bin/env bash
# Gives every adapter worker in docker-compose.yml accounts of its own: on RabbitMQ (S3) and
# on Redis, the session store (bug fixes, B5).
#
#   make worker-accounts            (make up, up-ai, deploy and test-adapters run it)
#   worker-accounts.sh --files      only the files (make up-deps runs it before Redis starts)
#   worker-accounts.sh --keep       (make check-update) also keeps the accounts of workers that
#                                   have files but are not in the Compose file, and removes
#                                   nothing: a pulled Compose file is not checked yet (5a); nor
#                                   does it change a broker password that differs from its file
#                                   (another checkout on the same broker may use it)
#
# For adapter <key>, both accounts are named "adapter-<key>".
#   RabbitMQ: it may read only that adapter's queues (adapter.<key>.jobs, .resume, .control),
#     publish only to courier.events and there only the three worker events, and create
#     nothing. Its events carry the account as user_id, which RabbitMQ checks, and the Engine
#     accepts an event only from the account of the adapter the job belongs to.
#   Redis: it may touch only its own keys (courier:session:<key>:*, courier:resume:<key>:*)
#     with the few commands the SDK uses. Sessions hold the cookies of courier logins; they
#     are also encrypted with a session key of the worker's own.
# So one worker, even a broken or hostile one, can neither read another courier's jobs or
# sessions nor report on them.
#
# The passwords and the session key are random, made here once, and kept only in
# infrastructure/worker-accounts/<key>.env (readable by you alone, never in Git, never
# printed), from which Compose gives the worker its settings. They reach RabbitMQ on standard
# input, never on a command line; Redis gets only their SHA-256 hashes, in
# infrastructure/worker-accounts/redis-users.acl. Every run makes both match the files again,
# and removes the RabbitMQ accounts of workers no longer in the Compose file and the shared
# worker account of earlier versions.
set -euo pipefail
cd "$(dirname "$0")/.."
COMPOSE=${COMPOSE:-docker compose --env-file .env -f infrastructure/docker-compose.yml -p courier}
DIR=infrastructure/worker-accounts
ACL="$DIR/redis-users.acl"
files_only=0 keep=0
for arg in "$@"; do
    case "$arg" in
        --files) files_only=1 ;;
        --keep) keep=1 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done
. infrastructure/lib/dotenv.sh
dotenv_check .env
# One level of quotes is removed, as Compose does (bug fixes L49).
setting() { dotenv_get .env "$1" || true; }
# Passwords that are still the values published in .env.example: loudly, never shown (M1).
dotenv_warn_example_secrets .env .env.example || true
vhost=$(setting RABBITMQ_VHOST)
legacy=$(setting RABBITMQ_WORKER_USER)
redis_password=$(setting REDIS_PASSWORD)
# No default: a known password would open every worker's sessions (bug fixes 6d).
[ -n "$redis_password" ] || { echo "REDIS_PASSWORD is not set in .env" >&2; exit 1; }
[ "$redis_password" != dev_redis_password ] || {
    echo "REDIS_PASSWORD is the published example value; choose your own in .env" >&2; exit 1; }
[ -n "$vhost" ] || { echo "RABBITMQ_VHOST is not set in .env" >&2; exit 1; }

random() {  # $1 characters from the alphabet $2. A finite read: tr on /dev/urandom cut short
            # by head ends in SIGPIPE under pipefail.
    local value
    value=$(head -c 2000 /dev/urandom | LC_ALL=C tr -dc "$2" | cut -c "1-$1")
    [ "${#value}" -eq "$1" ] || { echo "could not make a random value" >&2; exit 1; }
    printf '%s' "$value"
}
hash() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
field() {  # file, pattern with one group; empty when the file does not exist yet
    [ -f "$1" ] || return 0
    sed -n "s#^$2\$#\\1#p" "$1" | head -1
}

keys=$(grep -oE '^  adapter-[a-z][a-z0-9_]{0,49}:' infrastructure/docker-compose.yml \
       | sed -E 's/^  adapter-([a-z0-9_]+):/\1/' | sort -u)
mkdir -p "$DIR"
chmod 700 "$DIR"
if [ "$keep" = 1 ]; then
    kept=$(find "$DIR" -maxdepth 1 -name '*.env' -printf '%f\n' 2>/dev/null \
           | sed -nE 's/^([a-z][a-z0-9_]{0,49})\.env$/\1/p')
    keys=$(printf '%s\n%s\n' "$keys" "$kept" | sed '/^$/d' | sort -u)
fi

# --------------------------------------------------------------------- the files
# The default user is what the Engine side, the tests and the health check use (REDIS_PASSWORD).
acl=$(printf 'user default on #%s ~* &* +@all\n' "$(hash "$redis_password")")
declare -A broker_password
for key in $keys; do
    user="adapter-$key"
    file="$DIR/$key.env"
    amqp=$(field "$file" "WORKER_AMQP_URL=amqp://$user:\([A-Za-z0-9]*\)@.*")
    store=$(field "$file" "WORKER_SESSION_STORE_URL=redis://$user:\([A-Za-z0-9]*\)@.*")
    session=$(field "$file" "WORKER_SESSION_KEY=\([0-9a-f]\{64\}\)")
    amqp=${amqp:-$(random 40 'A-Za-z0-9')}
    store=${store:-$(random 40 'A-Za-z0-9')}
    session=${session:-$(random 64 '0-9a-f')}
    broker_password[$key]=$amqp
    # Written every time, so a changed vhost reaches the worker; the secrets stay.
    (umask 077 && printf 'WORKER_AMQP_URL=amqp://%s:%s@rabbitmq:5672/%s\nWORKER_SESSION_STORE_URL=redis://%s:%s@redis:6379/0\nWORKER_SESSION_KEY=%s\n' \
        "$user" "$amqp" "$vhost" "$user" "$store" "$session" >"$file.new")
    mv "$file.new" "$file"
    acl+=$(printf '\nuser %s on #%s resetkeys ~courier:session:%s:* ~courier:resume:%s:* resetchannels -@all +get +set +del +exists +watch +unwatch +multi +exec +ping +client|setinfo' \
        "$user" "$(hash "$store")" "$key" "$key")
done
# Hashes only; Redis runs as its own user inside its container and must be able to read it
# (the folder itself stays closed to other users of this machine).
printf '%s\n' "$acl" >"$ACL.new"
chmod 644 "$ACL.new"
mv "$ACL.new" "$ACL"
[ "$files_only" = 1 ] && exit 0

# --------------------------------------------------------------------- Redis
# The password of the default user goes through the environment, never on a command line.
if ! REDISCLI_AUTH=$redis_password $COMPOSE exec -T -e REDISCLI_AUTH redis \
        redis-cli --no-auth-warning ACL LOAD | grep -qx OK; then
    echo "Redis did not load $ACL (is it running with it? make up-deps starts it so)" >&2
    exit 1
fi
echo "session store: one account per worker, each limited to its own keys"

# --------------------------------------------------------------------- RabbitMQ
rmq() { $COMPOSE exec -T rabbitmq rabbitmqctl -q "$@"; }
users=$(rmq list_users --no-table-headers | awk '{print $1}')
for key in $keys; do
    user="adapter-$key"
    if printf '%s\n' "$users" | grep -qx -- "$user"; then
        if [ "$keep" = 1 ]; then
            # The checks (--keep) change no password: an account whose password is not the one
            # in this folder may belong to another checkout using the same broker, whose workers
            # would be locked out (bug fixes 2026-12-06: a second checkout's checks did that).
            # make worker-accounts takes it over on purpose. Asked on standard input, too.
            if ! said=$(printf '%s\n' "${broker_password[$key]}" | rmq authenticate_user "$user" 2>&1); then
                case $said in
                    *"invalid credentials"*)
                        echo "$key: broker account $user has another password than $DIR/$key.env; left as it is" >&2
                        continue ;;
                    *)  # the broker could not answer: no guess either way
                        echo "$key: RabbitMQ could not check the account $user; stopping" >&2
                        exit 1 ;;
                esac
            fi
        else
            printf '%s\n' "${broker_password[$key]}" | rmq change_password "$user" >/dev/null
        fi
    else
        printf '%s\n' "${broker_password[$key]}" | rmq add_user "$user" >/dev/null
    fi
    rmq set_user_tags "$user" >/dev/null
    rmq set_permissions -p "$vhost" "$user" '^$' '^courier\.events$' "^adapter\\.$key\\.(jobs|resume|control)\$" >/dev/null
    rmq set_topic_permissions -p "$vhost" "$user" courier.events '^job\.(started|result|intervention_required)\.v1$' '^$' >/dev/null
    echo "$key: accounts adapter-$key ready (its settings are in $DIR/$key.env)"
done
# Accounts of workers that are no longer in the Compose file, and the old shared account.
[ "$keep" = 1 ] && exit 0
for user in $users; do
    case "$user" in
        adapter-*) printf '%s\n' "$keys" | grep -qx -- "${user#adapter-}" && continue ;;
        "$legacy") [ -n "$legacy" ] || continue ;;
        *) continue ;;
    esac
    rmq delete_user "$user" >/dev/null
    echo "removed the broker account $user (no worker uses it any more)"
done
