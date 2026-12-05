#!/usr/bin/env bash
# Rotates the passwords of a running setup (make rotate-passwords; bug fixes M1, M2):
#
#   * PostgreSQL: the superuser POSTGRES_USER, and the Engine's own account ENGINE_DB_USER
#     (default courier_engine), which is created here if it does not exist yet: no superuser,
#     no CREATEDB, no CREATEROLE. The application database and every table, sequence, view,
#     type and function in it are handed over to that account, so the Engine runs (and
#     migrates) as it and never as the superuser.
#   * RabbitMQ: the administrator (RABBITMQ_ADMIN_USER) and the Engine (RABBITMQ_ENGINE_USER).
#
# The new passwords are changed inside the running postgres and rabbitmq containers, then
# written to .env (with DATABASE_URL and ENGINE_AMQP_URL). Afterwards run `make up`: the
# containers still hold the old values until they are re-created with the new .env.
# Redis and the workers' own accounts are not touched (worker-accounts.sh makes those).
#
# Nothing secret is printed or put on a command line: values reach psql and rabbitmqctl on
# standard input. Safe to run again: each run rotates once more, and a run that was
# interrupted is continued with the same new values (kept meanwhile in .env.rotate-pending,
# readable by you alone) on the next run.
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
COMPOSE=${COMPOSE:-docker compose --env-file .env -f infrastructure/docker-compose.yml -p courier}
PENDING=.env.rotate-pending
umask 077

[ -f .env ] || { echo "no .env here (make env creates one)" >&2; exit 1; }
dotenv_check .env
get() { dotenv_get .env "$1" || true; }
pg_user=$(get POSTGRES_USER) pg_db=$(get POSTGRES_DB)
admin_user=$(get RABBITMQ_ADMIN_USER) engine_user=$(get RABBITMQ_ENGINE_USER)
engine_db_user=$(get ENGINE_DB_USER)
engine_db_user=${engine_db_user:-courier_engine}
for name in pg_user pg_db admin_user engine_user engine_db_user; do
    value=${!name}
    [ -n "$value" ] || { echo "a required setting is empty in .env ($name)" >&2; exit 1; }
    # Names reach SQL and JSON: the alphabet the RabbitMQ entrypoint also insists on.
    case "$value" in *[!A-Za-z0-9_-]*) echo "$name in .env may hold only letters, digits, - and _" >&2; exit 1 ;; esac
done
[ "$engine_db_user" != "$pg_user" ] || { echo "ENGINE_DB_USER must differ from POSTGRES_USER" >&2; exit 1; }

# The Compose file requires ENGINE_DB_PASSWORD, which a setup from before M2 does not have
# yet: a stand-in lets Compose read the file for ps and exec (it changes no container).
if [ -z "$(get ENGINE_DB_PASSWORD)" ]; then
    export ENGINE_DB_PASSWORD=not-yet-rotated
fi

# Both containers must be running before anything is changed.
running=$($COMPOSE ps --status running --services 2>/dev/null || true)
for service in postgres rabbitmq; do
    printf '%s\n' "$running" | grep -qx "$service" \
        || { echo "the $service container is not running (start it with: make up-deps); nothing was changed" >&2; exit 1; }
done

# Both RabbitMQ users must exist before PostgreSQL is changed: a run that stopped between the
# two would leave .env out of step until the broker was fixed.
users=$($COMPOSE exec -T rabbitmq rabbitmqctl -q list_users --no-table-headers 2>/dev/null | cut -f1) \
    || { echo "could not list the RabbitMQ users; nothing was changed" >&2; exit 1; }
for user in "$admin_user" "$engine_user"; do
    printf '%s\n' "$users" | grep -qxF -- "$user" \
        || { echo "RabbitMQ has no user $user (named in .env); nothing was changed" >&2; exit 1; }
done

# ------------------------------------------------------------------ the new values
if [ -s "$PENDING" ]; then
    echo "continuing the rotation that was interrupted (new values from $PENDING)"
else
    tmp=$(mktemp "$PENDING.XXXXXX")
    printf 'POSTGRES_PASSWORD=%s\nENGINE_DB_PASSWORD=%s\nRABBITMQ_ADMIN_PASSWORD=%s\nRABBITMQ_ENGINE_PASSWORD=%s\n' \
        "$(dotenv_random)" "$(dotenv_random)" "$(dotenv_random)" "$(dotenv_random)" >"$tmp"
    mv "$tmp" "$PENDING"
fi
pending() {
    local value
    value=$(dotenv_get "$PENDING" "$1") || true
    [[ $value =~ ^[0-9a-f]{48}$ ]] || { echo "$PENDING is damaged ($1); delete it and run again" >&2; exit 1; }
    printf '%s' "$value"
}
pg_password=$(pending POSTGRES_PASSWORD)
engine_db_password=$(pending ENGINE_DB_PASSWORD)
admin_password=$(pending RABBITMQ_ADMIN_PASSWORD)
engine_password=$(pending RABBITMQ_ENGINE_PASSWORD)

# Error messages may quote a statement: secrets in them are blanked before they are shown.
redact() {
    sed -e "s/$pg_password/***/g" -e "s/$engine_db_password/***/g" \
        -e "s/$admin_password/***/g" -e "s/$engine_password/***/g" >&2
}

# ------------------------------------------------------------------ PostgreSQL
# The handover locks every table until it commits: a running Engine would queue behind it (its
# API and relay frozen) or deadlock with it. It must be re-created with the new .env anyway.
if printf '%s\n' "$running" | grep -qx engine; then
    echo "stopping the Engine for the handover (make up starts it again)"
    $COMPOSE stop engine >/dev/null
fi
# Through the container's local socket as the superuser (no password needed there). The SQL,
# with the values as psql variables, goes in on standard input.
if ! $COMPOSE exec -T postgres psql -X -q -v ON_ERROR_STOP=1 -U "$pg_user" -d "$pg_db" \
        >/dev/null 2> >(redact) <<SQL
-- A failing statement would otherwise be written to the server log with its password.
SET log_min_error_statement = panic;
SET log_statement = 'none';
-- A lock that is not granted in time fails the run (nothing changed; run it again).
SET lock_timeout = '10s';
\\set admin '$pg_user'
\\set app_db '$pg_db'
\\set engine '$engine_db_user'
\\set admin_password '$pg_password'
\\set engine_password '$engine_db_password'
BEGIN;
SELECT format('CREATE ROLE %I', :'engine')
 WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'engine') \\gexec
ALTER ROLE :"engine" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
    PASSWORD :'engine_password';
ALTER ROLE :"admin" PASSWORD :'admin_password';
ALTER DATABASE :"app_db" OWNER TO :"engine";
SELECT set_config('courier.engine_role', :'engine', true);
-- Everything in the schema "public" that the Engine's migrations made goes to its account.
-- Objects of extensions, and sequences that belong to a table column (they follow the
-- table), are left out.
DO \$\$
DECLARE
    target name := current_setting('courier.engine_role');
    item record;
BEGIN
    IF (SELECT pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname = 'public')
           NOT IN (target, 'pg_database_owner') THEN
        EXECUTE format('ALTER SCHEMA public OWNER TO %I', target);
    END IF;
    FOR item IN
        SELECT c.oid::regclass::text AS name,
               CASE c.relkind WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW'
                              WHEN 'S' THEN 'SEQUENCE' WHEN 'f' THEN 'FOREIGN TABLE'
                              ELSE 'TABLE' END AS kind
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public'
           AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
           AND pg_get_userbyid(c.relowner) <> target
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
                            WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                              AND d.deptype IN ('a', 'i', 'e'))
    LOOP
        EXECUTE format('ALTER %s %s OWNER TO %I', item.kind, item.name, target);
    END LOOP;
    FOR item IN
        SELECT t.oid::regtype::text AS name,
               CASE t.typtype WHEN 'd' THEN 'DOMAIN' ELSE 'TYPE' END AS kind
          FROM pg_type t
          JOIN pg_namespace n ON n.oid = t.typnamespace
         WHERE n.nspname = 'public'
           AND (t.typtype IN ('e', 'd', 'r')
                OR (t.typtype = 'c' AND (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c'))
           AND pg_get_userbyid(t.typowner) <> target
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
                            WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
    LOOP
        EXECUTE format('ALTER %s %s OWNER TO %I', item.kind, item.name, target);
    END LOOP;
    FOR item IN
        SELECT p.oid::regprocedure::text AS name,
               CASE p.prokind WHEN 'a' THEN 'AGGREGATE' ELSE 'ROUTINE' END AS kind
          FROM pg_proc p
          JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = 'public'
           AND pg_get_userbyid(p.proowner) <> target
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
                            WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
    LOOP
        EXECUTE format('ALTER %s %s OWNER TO %I', item.kind, item.name, target);
    END LOOP;
END
\$\$;
COMMIT;
SQL
then
    echo "PostgreSQL: changing the passwords failed (above, with secrets blanked); .env is unchanged" >&2
    exit 1
fi
echo "PostgreSQL: new passwords for $pg_user and $engine_db_user; $engine_db_user owns database $pg_db and its objects"

# ------------------------------------------------------------------ RabbitMQ
rabbit_password() {  # user, password
    if ! printf '%s\n' "$2" | $COMPOSE exec -T rabbitmq rabbitmqctl -q change_password "$1" >/dev/null 2> >(redact); then
        echo "RabbitMQ: changing the password of $1 failed; run this again (it continues with the same values)" >&2
        exit 1
    fi
}
rabbit_password "$admin_user" "$admin_password"
rabbit_password "$engine_user" "$engine_password"
echo "RabbitMQ: new passwords for $admin_user and $engine_user"

# ------------------------------------------------------------------ .env
url=$(get DATABASE_URL)
if [ -n "$url" ]; then
    if new=$(dotenv_url_password "$url" "$pg_user" "$pg_password"); then
        dotenv_set .env DATABASE_URL "$new"
    else
        echo "note: DATABASE_URL in .env does not name $pg_user; it was left as it is" >&2
    fi
fi
url=$(get ENGINE_AMQP_URL)
if [ -n "$url" ]; then
    if new=$(dotenv_url_password "$url" "$engine_user" "$engine_password"); then
        dotenv_set .env ENGINE_AMQP_URL "$new"
    else
        echo "note: ENGINE_AMQP_URL in .env does not name $engine_user; it was left as it is" >&2
    fi
fi
dotenv_set .env POSTGRES_PASSWORD "$pg_password"
dotenv_set .env ENGINE_DB_USER "$engine_db_user"
dotenv_set .env ENGINE_DB_PASSWORD "$engine_db_password"
dotenv_set .env RABBITMQ_ADMIN_PASSWORD "$admin_password"
dotenv_set .env RABBITMQ_ENGINE_PASSWORD "$engine_password"
rm -f "$PENDING"
echo ".env updated (POSTGRES_PASSWORD, ENGINE_DB_USER, ENGINE_DB_PASSWORD, RABBITMQ_ADMIN_PASSWORD,"
echo "RABBITMQ_ENGINE_PASSWORD, DATABASE_URL, ENGINE_AMQP_URL). The running containers still use the old"
echo "values: run  make up  now (the Engine reconnects as $engine_db_user). Until then a restart of"
echo "the rabbitmq container (or of this machine) sets its old passwords back; make up fixes that."
