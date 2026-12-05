#!/usr/bin/env bash
# Removes what tests and removed couriers left behind in the RabbitMQ vhost of the stack
# (make cleanup-test-leftovers). Run it while no test suite and no test stack is running.
#
#   1. every queue and exchange whose name starts with "test-" (Engine and SDK tests) or
#      "manual." (infrastructure/test-stack); a prefix that still has a consumer on any of
#      its queues is in use and is skipped whole;
#   2. the queues and exchanges of couriers that were removed: adapter.<key>.* for abt,
#      balaji, delhivery, dhl, professional, safexpress and skyking; each only when it has
#      no consumer;
#   3. only with --purge-events-dlq: engine.events.dlq is purged. It is the live queue of
#      events the Engine refused, and this script cannot tell a test's forged event from a
#      real one: look at its messages first (management UI, Get messages, "Nack requeue").
#      The purge is refused when more messages arrived after the listing.
#
#   cleanup-test-leftovers.sh [--yes] [--purge-events-dlq]
#      --yes: no question before removing
#
# It shows what it will remove (names and message counts only, never message bodies or
# secrets) and asks first. Safe to run again: what is gone is simply not listed. Queues are
# removed with rabbitmqctl inside the RabbitMQ container; exchanges through the management
# API, with the administrator's password from .env in a temporary file readable by you alone
# (never on a command line).
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh

DOCKER=${DOCKER:-docker}
CONTAINER=${RABBITMQ_CONTAINER:-courier-rabbitmq-1}
REMOVED_COURIERS="abt balaji delhivery dhl professional safexpress skyking"
DLQ=engine.events.dlq
yes=0 purge_dlq=0
for arg in "$@"; do
    case "$arg" in
        --yes|-y) yes=1 ;;
        --purge-events-dlq) purge_dlq=1 ;;
        *) echo "unknown argument: $arg (only --yes, --purge-events-dlq)" >&2; exit 2 ;;
    esac
done

dotenv_check .env
setting() { dotenv_get .env "$1" || true; }
VHOST=$(setting RABBITMQ_VHOST); VHOST=${VHOST:-courier}
ADMIN=$(setting RABBITMQ_ADMIN_USER)
MGMT_PORT=$(setting RABBITMQ_MGMT_HOST_PORT); MGMT_PORT=${MGMT_PORT:-15672}
[ -n "$ADMIN" ] || { echo "RABBITMQ_ADMIN_USER is not set in .env" >&2; exit 1; }

rmq() { $DOCKER exec "$CONTAINER" rabbitmqctl -q "$@" </dev/null; }
rmq status >/dev/null 2>&1 || { echo "RabbitMQ ($CONTAINER) is not running; nothing was changed" >&2; exit 1; }

# The management API's credentials, for the exchanges: in a curl config file of this user's.
AUTH=$(umask 077 && mktemp)
trap 'rm -f "$AUTH"' EXIT
password=$(setting RABBITMQ_ADMIN_PASSWORD)
case "$ADMIN$password" in
    *[!A-Za-z0-9_-]*) echo "RabbitMQ administrator name or password has unexpected characters" >&2; exit 1 ;;
esac
printf 'user = "%s:%s"\n' "$ADMIN" "$password" >"$AUTH"
unset password
api() {  # method, path
    curl -sS --fail -K "$AUTH" -X "$1" "http://127.0.0.1:$MGMT_PORT/api$2"
}
encode() { python3 -I -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""))' "$1"; }

# ------------------------------------------------------------------ what there is
queues=$(rmq list_queues -p "$VHOST" --no-table-headers name consumers messages)
exchanges=$(rmq list_exchanges -p "$VHOST" --no-table-headers name)

# Prefixes (test-xxx., manual.) that a consumer still uses: a running test or test stack.
busy=$(printf '%s\n' "$queues" | awk -F'\t' '$2 > 0 && ($1 ~ /^test-/ || $1 ~ /^manual\./) {
    sub(/\..*/, "", $1); print $1 "." }' | sort -u)
in_busy_prefix() {
    local prefix
    for prefix in $busy; do
        case "$1" in "$prefix"*) return 0 ;; esac
    done
    return 1
}
removed_courier() {  # name -> status 0 when it belongs to a removed courier
    local key
    for key in $REMOVED_COURIERS; do
        case "$1" in "adapter.$key."*) return 0 ;; esac
    done
    return 1
}

delete_queues=() delete_exchanges=() skipped=()
while IFS=$'\t' read -r name consumers messages; do
    [ -n "$name" ] || continue
    case "$name" in
        test-*|manual.*)
            if in_busy_prefix "$name"; then skipped+=("$name (its test run is still connected)")
            else delete_queues+=("$name	$messages"); fi ;;
        adapter.*)
            removed_courier "$name" || continue
            if [ "$consumers" -gt 0 ]; then skipped+=("$name ($consumers consumer(s))")
            else delete_queues+=("$name	$messages"); fi ;;
    esac
done <<<"$queues"
while IFS= read -r name; do
    [ -n "$name" ] || continue
    case "$name" in
        test-*|manual.*)
            if in_busy_prefix "$name"; then skipped+=("exchange $name (its test run is still connected)")
            else delete_exchanges+=("$name"); fi ;;
        adapter.*)
            removed_courier "$name" && delete_exchanges+=("$name") ;;
    esac
done <<<"$exchanges"
dlq_messages=$(printf '%s\n' "$queues" | awk -F'\t' -v q="$DLQ" '$1 == q {print $3}')

# ------------------------------------------------------------------ show, ask
echo "RabbitMQ vhost $VHOST:"
echo "  queues to delete: ${#delete_queues[@]}"
for item in "${delete_queues[@]}"; do printf '    %s (%s messages)\n' "${item%%	*}" "${item##*	}"; done
echo "  exchanges to delete: ${#delete_exchanges[@]}"
for name in "${delete_exchanges[@]}"; do printf '    %s\n' "$name"; done
if [ -n "$dlq_messages" ] && [ "$dlq_messages" -gt 0 ] && [ "$purge_dlq" = 1 ]; then
    echo "  queue to purge: $DLQ ($dlq_messages messages, all of them)"
else
    if [ -n "$dlq_messages" ] && [ "$dlq_messages" -gt 0 ]; then
        echo "  $DLQ holds $dlq_messages messages: kept (look at them, then --purge-events-dlq)"
    fi
    dlq_messages=0
fi
if [ "${#skipped[@]}" -gt 0 ]; then
    echo "  left alone, in use:"
    for item in "${skipped[@]}"; do printf '    %s\n' "$item"; done
fi
if [ "${#delete_queues[@]}" -eq 0 ] && [ "${#delete_exchanges[@]}" -eq 0 ] && [ "$dlq_messages" -eq 0 ]; then
    echo "nothing to remove"
    exit 0
fi
if [ "$yes" != 1 ]; then
    read -r -p "Remove all of the above? [y/N] " answer
    case "$answer" in y|Y|yes|YES) ;; *) echo "nothing was changed"; exit 1 ;; esac
fi

# ------------------------------------------------------------------ remove
failed=0
for item in "${delete_queues[@]}"; do
    name=${item%%	*}
    # Checked again just before: a consumer that came meanwhile keeps its queue.
    consumers=$(rmq list_queues -p "$VHOST" --no-table-headers name consumers \
                | awk -F'\t' -v q="$name" '$1 == q {print $2}')
    [ -n "$consumers" ] || continue   # already gone
    if [ "$consumers" -gt 0 ]; then echo "kept queue $name: it has a consumer now"; continue; fi
    if rmq delete_queue -p "$VHOST" "$name" >/dev/null; then echo "deleted queue $name"
    else echo "could not delete queue $name" >&2; failed=1; fi
done
for name in "${delete_exchanges[@]}"; do
    if api DELETE "/exchanges/$(encode "$VHOST")/$(encode "$name")" >/dev/null 2>&1; then
        echo "deleted exchange $name"
    elif ! rmq list_exchanges -p "$VHOST" --no-table-headers name | grep -qxF -- "$name"; then
        echo "exchange $name was already gone"
    else
        echo "could not delete exchange $name (is the management API on 127.0.0.1:$MGMT_PORT?)" >&2
        failed=1
    fi
done
if [ "$dlq_messages" -gt 0 ]; then
    # Counted again just before: an event parked after the listing was not looked at.
    now=$(rmq list_queues -p "$VHOST" --no-table-headers name messages \
          | awk -F'\t' -v q="$DLQ" '$1 == q {print $2}')
    if [ -n "$now" ] && [ "$now" -gt "$dlq_messages" ]; then
        echo "kept $DLQ: it holds $now messages now, more than the $dlq_messages listed; look and run again" >&2
        failed=1
    elif rmq purge_queue -p "$VHOST" "$DLQ" >/dev/null; then echo "purged $DLQ"
    else echo "could not purge $DLQ" >&2; failed=1; fi
fi
[ "$failed" = 0 ] && echo "done" || { echo "some items were not removed (above); run again" >&2; exit 1; }
