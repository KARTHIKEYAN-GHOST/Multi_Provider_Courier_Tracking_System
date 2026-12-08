#!/usr/bin/env bash
# Creates .env, once (make env; every target that needs .env runs it).
#
# The template is .env.example as committed (git show HEAD:.env.example), never the file in the
# working tree: a checkout's own copy may hold real keys someone typed into it, and they must
# not spread into another .env.
#
# Every secret gets a fresh random value, so no setup runs with a value published in
# .env.example (bug fixes M1): PostgreSQL, the RabbitMQ administrator and Engine accounts, Redis,
# the Engine's own database account (ENGINE_DB_USER / ENGINE_DB_PASSWORD, which
# infrastructure/postgres/init.sh creates in a new database; M2), the credential master key
# (64 hexadecimal characters, as the Engine reads it), the AI repair service's token and the
# demo website's test account. The connection URLs that carry one of them (DATABASE_URL,
# ENGINE_AMQP_URL) get the new value too. Any other key, token or password of the template
# (a model's API key, a GitHub token, a webhook secret) is left empty: you fill in your own.
# Nothing is printed; the file is readable by you alone.
#
# --server (./install.sh): for a production server, also with the test couriers switched off
# (ENABLE_DUMMY_PROVIDER=false; make up-test switches them on for itself).
#
# An existing .env is left alone. To change the passwords of a running setup, use
# make rotate-passwords (infrastructure/rotate-passwords.sh). Back up .env: without its
# CREDENTIAL_MASTER_KEY the stored courier logins cannot be read.
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh

server=0
case "${1:-}" in
    --server) server=1 ;;
    "") ;;
    *) echo "usage: infrastructure/make-env.sh [--server]" >&2; exit 2 ;;
esac
[ -f .env ] && exit 0
umask 077
tmp=$(mktemp .env.new.XXXXXX)
trap 'rm -f "$tmp"' EXIT
chmod 600 "$tmp"
if ! git show HEAD:.env.example >"$tmp" 2>/dev/null; then
    echo "make-env: .env.example is not in this checkout's last commit (git show HEAD:.env.example); .env was not created" >&2
    exit 1
fi
dotenv_check "$tmp"

hex() { head -c "$1" /dev/urandom | od -An -tx1 | tr -d ' \n'; }  # $1 random bytes, as hex

# Every other secret of the template empty first, in examples that are commented out too; the
# ones made here are set below.
sed -i -E 's/^([[:space:]]*#[[:space:]]*[A-Za-z_][A-Za-z0-9_]*(PASSWORD|SECRET|TOKEN|_KEY))=.*/\1=/' "$tmp"
while IFS= read -r key; do
    dotenv_set "$tmp" "$key" ""
done < <(sed -nE 's/^([A-Za-z_][A-Za-z0-9_]*(PASSWORD|SECRET|TOKEN|_KEY))=.*/\1/p' "$tmp" | sort -u)

for key in $DOTENV_SECRETS; do
    dotenv_set "$tmp" "$key" "$(dotenv_random)"
done
dotenv_get "$tmp" ENGINE_DB_USER >/dev/null || dotenv_set "$tmp" ENGINE_DB_USER courier_engine
dotenv_set "$tmp" CREDENTIAL_MASTER_KEY "$(hex 32)"
dotenv_set "$tmp" ENGINE_REPAIR_TOKEN "$(hex 32)"
dotenv_set "$tmp" DEMO_SITE_SECURE_PASSWORD "Demo-$(hex 10)"
dotenv_set "$tmp" DEMO_SITE_API_KEY "dk_$(hex 16)"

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
[ "$server" = 0 ] || dotenv_set "$tmp" ENABLE_DUMMY_PROVIDER false

mv "$tmp" .env
trap - EXIT
echo "created .env from the committed .env.example, with random secrets (never printed); back it up"
