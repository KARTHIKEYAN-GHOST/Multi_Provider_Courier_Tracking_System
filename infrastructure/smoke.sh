#!/usr/bin/env bash
# Checks the containerized test stack started by `make up-test` (make smoke starts it): creates
# a user, tracks one dummy shipment and one demo-site (scraped) shipment through the real Engine
# and worker containers, and expects both to be delivered. make up-test switches the test
# couriers on (ENABLE_DUMMY_PROVIDER=true); a production stack has neither them nor their workers.
# The user and shipments it creates stay in the development database.
set -euo pipefail

DOCKER="${1:-docker}"
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
dotenv_load .env   # read, never run as shell code (bug fixes L49)
COMPOSE="$DOCKER compose --env-file .env -f infrastructure/docker-compose.yml -p courier"
BASE="http://127.0.0.1:${ENGINE_HOST_PORT:-8080}"

echo "1. Engine is ready (database and RabbitMQ reachable)"
curl -fsS "$BASE/readyz" >/dev/null

echo "2. Create a user of the smoke-test organization"
EMAIL="smoke-$(date +%s)@example.com"
$COMPOSE exec -T --interactive=false engine courier-engine admin create-organization --name "Smoke test" >/dev/null
KEY=$($COMPOSE exec -T --interactive=false engine courier-engine admin create-user --email "$EMAIL" --organization "Smoke test" | sed -n 's/^api_key: //p')
test -n "$KEY"
# The key goes to curl in a file of this user's alone, never on its command line, where every
# user of this machine could read it in the process list (bug fixes L50).
AUTH=$(umask 077 && mktemp)
trap 'rm -f "$AUTH"' EXIT
printf 'Authorization: Bearer %s\n' "$KEY" >"$AUTH"

echo "3. Track a dummy shipment"
NUMBER="DUMMY-OK-SMOKE$(date +%s)"
ID=$(curl -fsS -H @"$AUTH" -H 'content-type: application/json' \
     -d "{\"provider_code\":\"dummy\",\"tracking_number\":\"$NUMBER\"}" \
     "$BASE/v1/tracking-requests" | sed -E 's/^\{"id":"([^"]+)".*/\1/')

echo "4. Wait for the worker's result"
for _ in $(seq 1 40); do
    BODY=$(curl -fsS -H @"$AUTH" "$BASE/v1/tracking-requests/$ID")
    case "$BODY" in
        *'"shipment_status":"DELIVERED"'*) echo "OK: $NUMBER is DELIVERED (user $EMAIL)"; DONE=1; break ;;
    esac
    sleep 0.5
done
if [ -z "${DONE:-}" ]; then
    echo "FAILED: shipment did not reach DELIVERED. Last response:" >&2
    echo "$BODY" >&2
    exit 1
fi

echo "5. Scrape the demo courier website through the demo-site worker"
NUMBER="DEMO-OK-SMOKE$(date +%s)"
ID=$(curl -fsS -H @"$AUTH" -H 'content-type: application/json' \
     -d "{\"provider_code\":\"demosite\",\"tracking_number\":\"$NUMBER\"}" \
     "$BASE/v1/tracking-requests" | sed -E 's/^\{"id":"([^"]+)".*/\1/')
for _ in $(seq 1 40); do
    BODY=$(curl -fsS -H @"$AUTH" "$BASE/v1/tracking-requests/$ID")
    case "$BODY" in
        *'"shipment_status":"DELIVERED"'*) echo "OK: $NUMBER is DELIVERED"; exit 0 ;;
    esac
    sleep 0.5
done
echo "FAILED: scraped shipment did not reach DELIVERED. Last response:" >&2
echo "$BODY" >&2
exit 1
