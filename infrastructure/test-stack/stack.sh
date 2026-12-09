#!/usr/bin/env bash
# A separate live stack for testing the whole system by hand (docs/manual-test.md).
#
# It runs the real Engine, workers, demo courier website and AI repair service as processes on this machine, on its own database (courier_manual), its own queue
# prefix (manual.) and its own ports, so the development stack and its database are not
# touched. PostgreSQL, RabbitMQ and Redis come from the Docker stack (make up-deps).
#
#   stack.sh start     demo site, Engine, workers (in the background)
#   stack.sh users     the organization "Manual Traders", a user and an admin (keys in run/)
#   stack.sh ai        the AI repair service, in this terminal (Ctrl+C stops it); it opens
#                      real pull requests unless TEST_STACK_AI_DRY_RUN=true (everything but
#                      the push and the pull request)
#   stack.sh follow    the automatic update from GitHub, in this terminal (Ctrl+C stops it)
#   stack.sh deploy    rebuild, migrate, restart the Engine and the workers (follow runs this)
#   stack.sh status    what is running, and the couriers
#   stack.sh stop      stop everything this stack started (the database is kept)
#   stack.sh admin ... the Engine's admin commands against this stack's database
#
# TEST_STACK_NAME=other makes a second, independent stack (database courier_other, ...);
# TEST_STACK_PORT_OFFSET=100 moves its ports (18180, 18181, 18190) so both can run.
# Every process it starts carries TEST_STACK=<name>-<part> in its environment; stop and
# deploy only ever stop processes with that mark.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
NAME=${TEST_STACK_NAME:-manual}
RUN=$HERE/run/$NAME
LOGS=$HERE/logs/$NAME
mkdir -p "$RUN" "$LOGS"
chmod 700 "$HERE/run" "$RUN" "$HERE/logs" "$LOGS"   # keys, tokens and logs: yours alone
OFFSET=${TEST_STACK_PORT_OFFSET:-0}
ENGINE_PORT=$((18080 + OFFSET)) INTERNAL_PORT=$((18081 + OFFSET))
SITE_PORT=$((18090 + OFFSET))
SITE=http://127.0.0.1:$SITE_PORT

# This stack's own secrets, made once and kept in run/<name>/secrets (never printed).
if [ ! -f "$RUN/secrets" ]; then
    (umask 077; printf 'MASTER=%s\nREPAIR=%s\nSESSION=%s\nSECURE_PW=%s\n' \
        "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" \
        "Demo-$(openssl rand -hex 10)" >"$RUN/secrets")
fi
. "$RUN/secrets"
# The demo courier's API key (Phase 13); added to an older secrets file if it has none.
if [ -z "${API_KEY:-}" ]; then
    (umask 077; printf 'API_KEY=%s\n' "dk_$(openssl rand -hex 16)" >>"$RUN/secrets")
    . "$RUN/secrets"
fi
# The Demo Portal's account password and its pretend phone's key (2026-12-09, test 6b).
if [ -z "${PORTAL_PW:-}" ]; then
    (umask 077; printf 'PORTAL_PW=%s\nPORTAL_INBOX=%s\n' "Portal-$(openssl rand -hex 10)" \
        "$(openssl rand -hex 16)" >>"$RUN/secrets")
    . "$RUN/secrets"
fi

# Processes of this stack carrying the mark $1 (exact line in their environment).
ours() {
    grep -lxzF "TEST_STACK=$NAME-$1" /proc/[0-9]*/environ 2>/dev/null | cut -d/ -f3 || true
}
stop_part() {
    local pids; pids=$(ours "$1")
    [ -z "$pids" ] && return 0
    kill $pids 2>/dev/null || true
    for _ in $(seq 100); do [ -z "$(ours "$1")" ] && return 0; sleep 0.2; done
    echo "the $1 did not stop in 20 s"; return 1
}

# Whether an adapter's worker uses this stack's demo site: a demo courier, whose own address is
# a local or demo-site one. A real courier's adapter keeps its own address (2026-12-09: the
# demo site's address for every adapter sent SkyKing's trial to the demo site).
on_demo_site() {  # key
    grep -Eqs '^DEFAULT_BASE_URL = "http://(127\.0\.0\.1|localhost|demo-site)[:/"]' \
        "$REPO/courier-adapters/adapters/$1/adapter.py"
}
# NAME_BASE_URL=<demo site> for each adapter that uses it.
demo_site_env() {
    local dir key
    for dir in "$REPO"/courier-adapters/adapters/*/; do
        key=$(basename "$dir")
        on_demo_site "$key" && echo "$(echo "$key" | tr a-z A-Z)_BASE_URL=$SITE"
    done
    return 0
}

case ${1:-} in
    # These two run without the Engine's settings: the AI service reads its own (model,
    # GitHub) from .env and gets only the Engine's address and its repair token.
    ai)
        cd "$REPO/courier-ai-repair"
        mapfile -t site_env < <(demo_site_env)
        env TEST_STACK="$NAME-ai" "${site_env[@]}" \
            AI_REPAIR_ENGINE_URL="http://127.0.0.1:$INTERNAL_PORT" ENGINE_REPAIR_TOKEN="$REPAIR" \
            AI_REPAIR_DRY_RUN="${TEST_STACK_AI_DRY_RUN:-false}" AI_REPAIR_POLL_S=10 \
            AI_REPAIR_WORK_DIR="$RUN/ai-work" \
            AI_REPAIR_ADAPTERS_VENV="$REPO/courier-adapters/.venv" \
            uv run python -m ai_repair 2>&1 | tee -a "$LOGS/ai-repair.log"
        exit ;;
    # This stack runs processes built from the checkout, never images: the update must not wait
    # for images, which CI publishes for commits on main only (live-test has none).
    follow)
        cd "$REPO"
        exec env AUTO_UPDATE_INTERVAL_S="${AUTO_UPDATE_INTERVAL_S:-30}" COURIER_BUILD_LOCALLY=true \
            AUTO_UPDATE_DEPLOY="$HERE/stack.sh deploy" infrastructure/auto-update.sh "${@:2}" ;;
esac

# The rest needs the database and broker settings of .env, read without running it as shell
# code (bug fixes L49).
. "$REPO/infrastructure/lib/dotenv.sh"
dotenv_load "$REPO/.env"
BASE=${DATABASE_URL%/*}
DEV_DB=$DATABASE_URL   # only to create this stack's database; never changed
export DATABASE_URL="$BASE/courier_$NAME"
export ENGINE_HTTP_ADDR=127.0.0.1:$ENGINE_PORT ENGINE_INTERNAL_ADDR=127.0.0.1:$INTERNAL_PORT
export ENGINE_TOPOLOGY_PREFIX=$NAME. CREDENTIAL_MASTER_KEY=$MASTER ENGINE_REPAIR_TOKEN=$REPAIR
export ENABLE_DUMMY_PROVIDER=true LOG_FORMAT=json
ENGINE=$REPO/courier-engine/target/debug/courier-engine
PY=$REPO/courier-adapters/.venv/bin/python
REDIS_URL="redis://:${REDIS_PASSWORD:?set REDIS_PASSWORD in .env}@127.0.0.1:${REDIS_HOST_PORT:-56379}/0"

admin() { (cd "$REPO/courier-engine" && "$ENGINE" admin "$@"); }
# psql with the password of a database URL in PGPASSWORD, never on its command line, where
# every user of this machine could read it in the process list (bug fixes L50).
pg() {  # url, psql arguments...
    local url=$1 password; shift
    [[ $url =~ ^([A-Za-z]+://[^:@/]+):([^@/]*)@(.*)$ ]] || { echo "unexpected database URL" >&2; return 1; }
    password=${BASH_REMATCH[2]}
    PGPASSWORD=$password psql "${BASH_REMATCH[1]}@${BASH_REMATCH[3]}" "$@"
}
# Starts a process in the background, in its own session, with only the environment given
# (plus PATH and HOME) and its output in a log. "exec" leaves no shell behind that would
# hold this terminal's output open.
launch() {  # directory, mark, log, NAME=value... command...
    local dir=$1 mark=$2 log=$3; shift 3
    (cd "$dir" && exec setsid env -i PATH="$PATH" HOME="$HOME" TEST_STACK="$NAME-$mark" "$@") \
        </dev/null >>"$log" 2>&1 &
}
started() {  # url, what
    for _ in $(seq 150); do curl -sf -o /dev/null "$1" && { echo "$2 is up"; return 0; }; sleep 0.2; done
    echo "$2 did not start (see $LOGS)"; return 1
}

start_site() {
    [ -n "$(ours site)" ] && return 0
    launch "$REPO/courier-adapters" site "$LOGS/demo-site.log" DEMO_SITE_PORT=$SITE_PORT \
        DEMO_SITE_SECURE_EMAIL=ops@demo-secure.example DEMO_SITE_SECURE_PASSWORD="$SECURE_PW" \
        DEMO_SITE_API_KEY="$API_KEY" DEMO_SITE_PORTAL_EMAIL=ops@demo-portal.example \
        DEMO_SITE_PORTAL_PASSWORD="$PORTAL_PW" DEMO_SITE_PORTAL_INBOX_KEY="$PORTAL_INBOX" "$PY" -m demo_site
    started "$SITE/healthz" "demo site ($SITE)"
}

start_engine() {
    (cd "$REPO/courier-engine" && cargo build --quiet && "$ENGINE" migrate >"$LOGS/migrate.log" 2>&1) </dev/null \
        || { tail -5 "$LOGS/migrate.log"; exit 1; }
    # The Engine is the one part that gets the settings of .env (database, broker).
    (cd "$REPO/courier-engine" && TEST_STACK="$NAME-engine" exec setsid "$ENGINE" serve) \
        </dev/null >>"$LOGS/engine.log" 2>&1 &
    started "http://127.0.0.1:$ENGINE_PORT/readyz" "Engine (http://127.0.0.1:$ENGINE_PORT)"
}

# Every adapter of the checkout that has a row in the database gets a worker and a token.
start_workers() {
    for dir in "$REPO"/courier-adapters/adapters/*/; do
        key=$(basename "$dir")
        [ -f "$dir/__main__.py" ] || continue
        [ "$(pg "$DATABASE_URL" -qtA -v key="$key" <<<"SELECT count(*) FROM adapters WHERE key = :'key'")" = 1 ] || continue
        if [ ! -s "$RUN/$key.token" ]; then
            (umask 077; admin create-worker-token --adapter "$key" --name "$NAME-stack" 2>/dev/null \
                | sed -n 's/^worker_token: //p' >"$RUN/$key.token")
        fi
        upper=$(echo "$key" | tr a-z A-Z)
        site=()
        on_demo_site "$key" && site=("${upper}_BASE_URL=$SITE")
        launch "$REPO/courier-adapters" worker "$LOGS/worker-$key.log" \
            WORKER_AMQP_URL="$ENGINE_AMQP_URL" WORKER_TOPOLOGY_PREFIX="$NAME." WORKER_ID="$NAME-$key" \
            WORKER_CONCURRENCY=2 WORKER_ENGINE_INTERNAL_URL="http://127.0.0.1:$INTERNAL_PORT" \
            WORKER_TOKEN="$(cat "$RUN/$key.token")" WORKER_SESSION_STORE_URL="$REDIS_URL" \
            WORKER_SESSION_KEY="$SESSION" "${site[@]}" LOG_FORMAT=json \
            "$PY" -m "adapters.$key"
        echo "worker $key started"
    done
}

case ${1:-} in
    start)
        pg "$DEV_DB" -qtA -v db="courier_$NAME" <<<"SELECT 1 FROM pg_database WHERE datname = :'db'" | grep -q 1 \
            || { pg "$DEV_DB" -q -v db="courier_$NAME" <<<'CREATE DATABASE :"db"' && echo "database courier_$NAME created"; }
        start_site
        [ -n "$(ours engine)" ] || start_engine
        [ -n "$(ours worker)" ] || start_workers ;;
    deploy)   # what the automatic update runs after a pull (the AI service keeps running)
        stop_part worker; stop_part engine
        start_engine; start_workers ;;
    users)
        admin create-organization --name "Manual Traders" >/dev/null 2>&1 || true
        for who in user admin; do
            [ -s "$RUN/$who.key" ] && { echo "$who key exists already (run/$NAME/$who.key)"; continue; }
            if [ $who = user ]; then args=(--email user@manual.example --organization "Manual Traders")
            else args=(--email ops@manual.example --admin); fi
            (umask 077; admin create-user "${args[@]}" 2>/dev/null | grep -oE 'ctk_[A-Za-z0-9_]+' >"$RUN/$who.key")
            [ -s "$RUN/$who.key" ] && echo "$who created (key in run/$NAME/$who.key)" || echo "creating the $who failed"
        done
        # The user stores the organization's courier logins (secure_login), which only an
        # organization's admin may (audit 2026-12-04 M4).
        admin set-role --email user@manual.example --role org-admin --organization "Manual Traders" >/dev/null 2>&1 \
            || echo "making the user the organization's admin failed" ;;
    status)
        for part in site engine worker ai; do
            printf '%-8s %s\n' "$part" "$([ -n "$(ours $part)" ] && echo running || echo stopped)"
        done
        echo; admin list-providers 2>/dev/null | grep -v '^{' || true ;;
    stop)
        # "ui": the human interface of earlier versions (since removed), still stopped if it
        # was started before the update. Drop it from this list in the next release.
        for part in ai worker engine ui site; do stop_part $part; done
        echo "stopped; the database courier_$NAME is kept" ;;
    admin) shift; admin "$@" ;;
    *) sed -n '2,/^[^#]/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 2 ;;
esac
