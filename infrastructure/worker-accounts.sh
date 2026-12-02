#!/usr/bin/env bash
# Gives every adapter worker in docker-compose.yml a RabbitMQ account of its own (S3).
#
#   make worker-accounts            (make up and make deploy run it before the workers start)
#
# The account of adapter <key> is "adapter-<key>". It may
#   - read only that adapter's queues (adapter.<key>.jobs, .resume, .control),
#   - publish only to courier.events, and there only the three worker events,
#   - create or change nothing.
# Its events carry the account as user_id, which RabbitMQ checks, and the Engine accepts an
# event only from the account of the adapter the job belongs to. So one worker, even a broken
# or hostile one, can neither read another courier's jobs nor report on them.
#
# The password is random, made here once, and kept only in
# infrastructure/worker-accounts/<key>.env (readable by you alone, never in Git, never
# printed), from which Compose gives the worker its broker URL. It reaches RabbitMQ on standard
# input, never on a command line. Every run makes the broker match the files again (after a
# reset of RabbitMQ's volume, too), and removes the shared worker account of earlier versions.
set -euo pipefail
cd "$(dirname "$0")/.."
COMPOSE=${COMPOSE:-docker compose --env-file .env -f infrastructure/docker-compose.yml -p courier}
DIR=infrastructure/worker-accounts
vhost=$(sed -n 's/^RABBITMQ_VHOST=//p' .env | tail -1)
legacy=$(sed -n 's/^RABBITMQ_WORKER_USER=//p' .env | tail -1)
[ -n "$vhost" ] || { echo "RABBITMQ_VHOST is not set in .env" >&2; exit 1; }

rmq() { $COMPOSE exec -T rabbitmq rabbitmqctl -q "$@"; }

keys=$(grep -oE '^  adapter-[a-z][a-z0-9_]{0,49}:' infrastructure/docker-compose.yml \
       | sed -E 's/^  adapter-([a-z0-9_]+):/\1/' | sort -u)
mkdir -p "$DIR"
chmod 700 "$DIR"
users=$(rmq list_users --no-table-headers | awk '{print $1}')
for key in $keys; do
    user="adapter-$key"
    file="$DIR/$key.env"
    password=""
    if [ -s "$file" ]; then
        password=$(sed -n "s#^WORKER_AMQP_URL=amqp://$user:\([A-Za-z0-9]*\)@.*#\1#p" "$file")
    fi
    if [ -z "$password" ]; then
        # A finite read: tr on /dev/urandom cut short by head ends in SIGPIPE under pipefail.
        password=$(head -c 600 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c 1-40)
        [ "${#password}" -eq 40 ] || { echo "$key: could not make a password" >&2; exit 1; }
    fi
    # Written every time, so a changed vhost reaches the worker; the password stays.
    (umask 077 && printf 'WORKER_AMQP_URL=amqp://%s:%s@rabbitmq:5672/%s\n' "$user" "$password" "$vhost" >"$file.new")
    mv "$file.new" "$file"
    if printf '%s\n' "$users" | grep -qx -- "$user"; then
        printf '%s\n' "$password" | rmq change_password "$user" >/dev/null
    else
        printf '%s\n' "$password" | rmq add_user "$user" >/dev/null
    fi
    rmq set_user_tags "$user" >/dev/null
    rmq set_permissions -p "$vhost" "$user" '^$' '^courier\.events$' "^adapter\\.$key\\.(jobs|resume|control)\$" >/dev/null
    rmq set_topic_permissions -p "$vhost" "$user" courier.events '^job\.(started|result|intervention_required)\.v1$' '^$' >/dev/null
    echo "$key: broker account $user ready (its URL is in $file)"
done
# Accounts of workers that are no longer in the Compose file, and the old shared account.
for user in $users; do
    case "$user" in
        adapter-*) printf '%s\n' "$keys" | grep -qx -- "${user#adapter-}" && continue ;;
        "$legacy") [ -n "$legacy" ] || continue ;;
        *) continue ;;
    esac
    rmq delete_user "$user" >/dev/null
    echo "removed the broker account $user (no worker uses it any more)"
done
