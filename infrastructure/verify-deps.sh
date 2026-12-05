#!/usr/bin/env bash
# Verifies the running PostgreSQL and RabbitMQ containers match what the project expects.
# Usage: verify-deps.sh [docker-command]     (run via: make verify-deps)
set -euo pipefail

DOCKER="${1:-docker}"
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
dotenv_load .env   # read, never run as shell code (bug fixes L49)
COMPOSE="$DOCKER compose --env-file .env -f infrastructure/docker-compose.yml -p courier"

fail() { echo "FAIL: $*" >&2; exit 1; }
ok()   { echo "ok:   $*"; }

# --- PostgreSQL ---------------------------------------------------------------
for db in "$POSTGRES_DB" "$POSTGRES_TEST_DB"; do
  $COMPOSE exec -T --interactive=false postgres psql -U "$POSTGRES_USER" -d "$db" -tAc 'select 1' | grep -qx 1 \
    || fail "database $db is not reachable"
  ok "database $db reachable"
done

# The Engine's own account (bug fixes M2): no superuser, cannot create roles or databases,
# owns the application database. Names reach psql as variables, on standard input.
ENGINE_DB_USER=${ENGINE_DB_USER:-courier_engine}
engine_role=$($COMPOSE exec -T postgres psql -X -tA -U "$POSTGRES_USER" -d "$POSTGRES_DB" \
    -v role="$ENGINE_DB_USER" -v db="$POSTGRES_DB" 2>/dev/null <<'SQL' || true
SELECT r.rolcanlogin AND NOT r.rolsuper AND NOT r.rolcreaterole AND NOT r.rolcreatedb
       AND d.datdba = r.oid
  FROM pg_roles r, pg_database d
 WHERE r.rolname = :'role' AND d.datname = :'db';
SQL
)
[ "$engine_role" = t ] \
  || fail "the Engine's database account $ENGINE_DB_USER is missing, too powerful or not the owner of $POSTGRES_DB (run: make rotate-passwords)"
ok "the Engine's database account $ENGINE_DB_USER is no superuser and owns $POSTGRES_DB"

# --- RabbitMQ -----------------------------------------------------------------
rmq() { $COMPOSE exec -T --interactive=false rabbitmq "$@"; }

rmq rabbitmqctl -q list_vhosts | grep -qx "$RABBITMQ_VHOST" || fail "vhost $RABBITMQ_VHOST missing"
ok "vhost $RABBITMQ_VHOST exists"

# The password goes in on standard input: on a command line, every user of this machine
# could read it in the process list while the check runs.
check_user() {
  printf '%s\n' "$2" | $COMPOSE exec -T rabbitmq rabbitmqctl -q authenticate_user "$1" >/dev/null \
    || fail "user $1 cannot authenticate"
  ok "user $1 authenticates"
}
check_user "$RABBITMQ_ADMIN_USER"  "$RABBITMQ_ADMIN_PASSWORD"
check_user "$RABBITMQ_ENGINE_USER" "$RABBITMQ_ENGINE_PASSWORD"

perms="$(rmq rabbitmqctl -q list_permissions -p "$RABBITMQ_VHOST")"
# The Engine declares the topology, so it may configure; but only the topology's own names,
# with or without the prefix of a test run (definitions.template.json; bug fixes L54).
engine_names='^([A-Za-z0-9_-]+\.)?(courier|adapter|engine)\.'
tab=$'\t'
printf '%s\n' "$perms" | grep -qxF "$RABBITMQ_ENGINE_USER$tab$engine_names$tab$engine_names$tab$engine_names" \
  || fail "the Engine's rights in the vhost are not exactly the topology's names (restart RabbitMQ to load definitions.template.json)"
ok "the Engine may configure, write and read only the topology's names"

# Each worker's own account (make worker-accounts): its password works, and it may read only
# its adapter's queues and publish only the worker events.
topics="$(rmq rabbitmqctl -q list_topic_permissions -p "$RABBITMQ_VHOST")"
accounts=0
for file in infrastructure/worker-accounts/*.env; do
  [ -e "$file" ] || break
  key=$(basename "$file" .env)
  user="adapter-$key"
  password=$(sed -n "s#^WORKER_AMQP_URL=amqp://$user:\([A-Za-z0-9]*\)@.*#\1#p" "$file")
  [ -n "$password" ] || fail "$file holds no URL for $user"
  check_user "$user" "$password"
  # Compared as exact text lines (awk -v would eat the backslashes of the patterns).
  printf '%s\n' "$perms" | grep -qxF "$user$tab^\$$tab^courier\\.events\$$tab^adapter\\.$key\\.(jobs|resume|control)\$" \
    || fail "permissions of $user are not exactly its own queues and courier.events"
  printf '%s\n' "$topics" | grep -qxF "$user${tab}courier.events$tab^job\\.(started|result|intervention_required)\\.v1\$$tab^\$" \
    || fail "$user may publish more than the worker events"
  [ "$(printf '%s\n' "$perms" | grep -c "^$user$tab")" -eq 1 ] && [ "$(printf '%s\n' "$topics" | grep -c "^$user$tab")" -eq 1 ] \
    || fail "$user has more than one set of rights"
  # Its session-store account: it logs in, and cannot read keys of other couriers.
  store=$(sed -n "s#^WORKER_SESSION_STORE_URL=redis://$user:\([A-Za-z0-9]*\)@.*#\1#p" "$file")
  [ -n "$store" ] || fail "$file holds no session store URL for $user"
  REDISCLI_AUTH=$store $COMPOSE exec -T -e REDISCLI_AUTH redis redis-cli --no-auth-warning --user "$user" ping \
    | grep -qx PONG || fail "session-store account $user cannot log in"
  REDISCLI_AUTH=$store $COMPOSE exec -T -e REDISCLI_AUTH redis redis-cli --no-auth-warning --user "$user" \
      get "courier:session:x${key}x:probe" | grep -q NOPERM || fail "session-store account $user reaches other couriers' keys"
  accounts=$((accounts + 1))
done
[ "$accounts" -gt 0 ] || fail "no worker accounts (run: make worker-accounts)"
ok "$accounts workers each have their own broker and session-store accounts, limited to their own queues and keys"

if echo "$perms" | awk '$1 !~ /^adapter-/ {print $1}' | grep -vxF -e "$RABBITMQ_ADMIN_USER" -e "$RABBITMQ_ENGINE_USER" -e user | grep -q .; then
  fail "an account other than the administrator, the Engine and the workers has rights in the vhost"
fi
ok "no other account has rights in the vhost"

if rmq rabbitmqctl -q list_users | awk '$1=="guest" {f=1} END {exit !f}'; then
  fail "default guest user exists"
fi
ok "no default guest user"

dotenv_warn_example_secrets .env .env.example \
  || fail "passwords published in .env.example are in use (run: make rotate-passwords)"
ok "no password is the value published in .env.example"

echo "all dependency checks passed"
