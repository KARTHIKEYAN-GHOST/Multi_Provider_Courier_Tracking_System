#!/usr/bin/env bash
# Creates .env from .env.example, once (make env; every target that needs .env runs it).
#
# Every password is replaced by a random one, so no setup runs with a value published in
# .env.example (bug fixes M1): PostgreSQL, the RabbitMQ administrator and Engine accounts,
# Redis, and the Engine's own database account (ENGINE_DB_USER / ENGINE_DB_PASSWORD, which
# infrastructure/postgres/init.sh creates in a new database; M2). The connection URLs that
# carry one of them (DATABASE_URL, ENGINE_AMQP_URL) get the new value too. Nothing is printed.
#
# An existing .env is left alone. To change the passwords of a running setup, use
# make rotate-passwords (infrastructure/rotate-passwords.sh).
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh

[ -f .env ] && exit 0
umask 077
tmp=$(mktemp .env.new.XXXXXX)
trap 'rm -f "$tmp"' EXIT
cp .env.example "$tmp"
chmod 600 "$tmp"
dotenv_check "$tmp"

for key in POSTGRES_PASSWORD RABBITMQ_ADMIN_PASSWORD RABBITMQ_ENGINE_PASSWORD REDIS_PASSWORD ENGINE_DB_PASSWORD; do
    dotenv_set "$tmp" "$key" "$(dotenv_random)"
done
dotenv_get "$tmp" ENGINE_DB_USER >/dev/null || dotenv_set "$tmp" ENGINE_DB_USER courier_engine

# The URLs that name these accounts: the same new password. (DATABASE_URL stays the
# superuser's: the Engine's tests on this machine create databases of their own with it.)
swap() {  # url key, user key, password key
    local url
    url=$(dotenv_get "$tmp" "$1") || return 0
    if url=$(dotenv_url_password "$url" "$(dotenv_get "$tmp" "$2")" "$(dotenv_get "$tmp" "$3")"); then
        dotenv_set "$tmp" "$1" "$url"
    fi
}
swap DATABASE_URL POSTGRES_USER POSTGRES_PASSWORD
swap ENGINE_AMQP_URL RABBITMQ_ENGINE_USER RABBITMQ_ENGINE_PASSWORD

mv "$tmp" .env
trap - EXIT
echo "created .env from .env.example, with random passwords (never printed)"
