#!/usr/bin/env bash
# Runs an adapter worker on this machine with that adapter's own accounts (make run-worker):
#
#   run-worker.sh [adapter]          default: dummy
#
# The accounts come from infrastructure/worker-accounts/<adapter>.env (make worker-accounts
# writes it; bug fixes M17), the same as its container gets. Those name the broker and the
# session store by their names inside Docker (rabbitmq, redis); here they are reached through
# the ports published on 127.0.0.1. The secrets go to the worker in its environment, never on
# a command line, and are not printed.
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
key=${1:-dummy}
[[ $key =~ ^[a-z][a-z0-9_]{0,49}$ ]] || { echo "not an adapter name: $key" >&2; exit 2; }
file=infrastructure/worker-accounts/$key.env
[ -f "$file" ] || { echo "$file does not exist: run make worker-accounts first (needs RabbitMQ: make up-deps)" >&2; exit 1; }
# From .env the worker gets only its own settings (WORKER_*, and <ADAPTER>_* such as
# DEMOSITE_BASE_URL); the other secrets there (database, master key, AI tokens) stay out of
# its environment. The two published ports are read, not exported.
dotenv_check .env
RABBITMQ_HOST_PORT=$(dotenv_get .env RABBITMQ_HOST_PORT || true)
REDIS_HOST_PORT=$(dotenv_get .env REDIS_HOST_PORT || true)
own=${key^^}_
while IFS= read -r line || [ -n "$line" ]; do
    name=${line%%=*}
    case "$name" in
        WORKER_*|"$own"*) [[ $name =~ ^[A-Z_][A-Z0-9_]*$ ]] && export "$name=$(dotenv_get .env "$name")" ;;
    esac
done <.env
unset line name own
amqp=$(dotenv_get "$file" WORKER_AMQP_URL) || { echo "$file has no WORKER_AMQP_URL" >&2; exit 1; }
store=$(dotenv_get "$file" WORKER_SESSION_STORE_URL || true)
WORKER_AMQP_URL=${amqp/@rabbitmq:5672\//@127.0.0.1:${RABBITMQ_HOST_PORT:-5672}/}
WORKER_SESSION_STORE_URL=${store/@redis:6379\//@127.0.0.1:${REDIS_HOST_PORT:-56379}/}
WORKER_SESSION_KEY=$(dotenv_get "$file" WORKER_SESSION_KEY || true)
export WORKER_AMQP_URL WORKER_SESSION_STORE_URL WORKER_SESSION_KEY
unset amqp store
cd courier-adapters
exec uv run python -m "adapters.$key"
