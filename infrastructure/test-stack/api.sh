# shellcheck shell=bash
# Short commands for testing the stack of stack.sh by hand (docs/manual-test.md).
# Load them into your shell:   . infrastructure/test-stack/api.sh
#
#   track CODE NUMBER        a tracking request as the organization user; prints the answer
#   show ID                  the request: courier status, job, outcome, shipment status
#   events ID                the formatted events of the request's shipment
#   refresh ID               look the shipment up again
#   stored NUMBER            what the database holds for a number: raw answers and events
#   tasks                    the AI's tasks (new adapters, repairs)
#   sql "SELECT ..."         a query against this stack's database
#   secure_login right|wrong stores the organization's Demo Secure login through the API
#
# Keys and secrets are read from run/<name>/ and never printed. TEST_STACK_NAME and
# TEST_STACK_PORT_OFFSET choose the stack, as for stack.sh.

_TS_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
_TS_RUN=$_TS_HERE/run/${TEST_STACK_NAME:-manual}
E=http://127.0.0.1:$((18080 + ${TEST_STACK_PORT_OFFSET:-0}))/v1
# The database URL without its password; the password goes to psql in PGPASSWORD, never on
# its command line (bug fixes L50). .env is read, never run (L49).
. "$_TS_HERE/../lib/dotenv.sh"
_TS_URL=$(dotenv_get "$_TS_HERE/../../.env" DATABASE_URL)
_TS_URL=${_TS_URL%/*}/courier_${TEST_STACK_NAME:-manual}
DB=$(printf '%s' "$_TS_URL" | sed -E 's#^([a-z]+://[^:@/]+):[^@/]*@#\1@#')
_TS_PW=$(printf '%s' "$_TS_URL" | sed -nE 's#^[a-z]+://[^:@/]+:([^@/]*)@.*#\1#p')
unset _TS_URL

_ts_key() { cat "$_TS_RUN/$1.key"; }
# curl gets the user's key in a header file of this user's alone (-H @file), never on its
# command line (L50). Prints the file's name; the caller removes it.
_ts_auth() {
    local file
    file=$(umask 077 && mktemp)
    printf 'Authorization: Bearer %s\n' "$(_ts_key user)" >"$file"
    printf '%s' "$file"
}
_ts_curl() {  # curl arguments..., with the user's key
    local auth status
    auth=$(_ts_auth)
    curl -H @"$auth" "$@"
    status=$?
    rm -f "$auth"
    return "$status"
}
_ts_json() { python3 -I -c 'import json,sys; print(json.dumps(json.load(sys.stdin), indent=2))'; }

track() {
    _ts_curl -s -X POST "$E/tracking-requests" \
        -H 'Content-Type: application/json' \
        -d "{\"provider_code\":\"$1\",\"tracking_number\":\"$2\"}" | _ts_json
}

show() {
    _ts_curl -s "$E/tracking-requests/$1" | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
if "latest_job" not in d:
    print(json.dumps(d, indent=2)); sys.exit()
j = d["latest_job"] or {}
print("number:          ", d.get("tracking_number"))
print("courier status:  ", d.get("provider_status"))
print("job:             ", j.get("status"), "| attempt", j.get("attempt"), "| outcome", j.get("outcome"),
      "| error", j.get("last_error_class"))
print("shipment status: ", d.get("shipment_status"))'
}

events() {
    _ts_curl -s "$E/tracking-requests/$1/events" | _ts_json
}

refresh() {
    _ts_curl -s -o /dev/null -w "refresh: HTTP %{http_code}\n" -X POST "$E/tracking-requests/$1/refresh"
}

sql() { PGPASSWORD=$_TS_PW psql -P pager=off "$DB" -c "$1"; }
# A query with one value, given to psql as the variable :'v' (never pasted into the SQL).
_ts_sql_with() {  # value, SQL that names :'v'
    PGPASSWORD=$_TS_PW psql -P pager=off -v v="$1" "$DB" <<<"$2"
}

stored() {
    _ts_sql_with "$1" "SELECT s.tracking_number, p.code AS courier, s.current_status AS status,
                (SELECT count(*) FROM raw_tracking_responses r WHERE r.shipment_id = s.id) AS raw_answers,
                (SELECT count(*) FROM tracking_events e WHERE e.shipment_id = s.id) AS events
           FROM shipments s JOIN providers p ON p.id = s.provider_id
          WHERE s.tracking_number = :'v'"
    _ts_sql_with "$1" "SELECT e.occurred_at, e.raw_status, e.normalized_status, e.location
           FROM tracking_events e JOIN shipments s ON s.id = e.shipment_id
          WHERE s.tracking_number = :'v' ORDER BY e.occurred_at"
    _ts_sql_with "$1" "SELECT r.created_at AS received_at, r.content_type, length(r.body::text) AS size, left(r.body::text, 70) AS starts_with
           FROM raw_tracking_responses r JOIN shipments s ON s.id = r.shipment_id
          WHERE s.tracking_number = :'v' ORDER BY r.created_at"
}

tasks() {
    sql "SELECT kind, adapter_key, status, attempts, left(commit_sha, 7) AS commit,
                to_char(created_at, 'HH24:MI:SS') AS opened, left(coalesce(summary, failure_reason), 90) AS result
           FROM repair_tasks ORDER BY created_at"
}

# The demo site's account is ops@demo-secure.example with the password in run/<name>/secrets.
secure_login() {
    python3 -I -c '
import json, sys
pw = [l.split("=", 1)[1].strip() for l in open(sys.argv[1]) if l.startswith("SECURE_PW=")][0]
if sys.argv[2] == "wrong":
    pw += "-old"
sys.stdout.write(json.dumps({"login": {"email": "ops@demo-secure.example", "password": pw}}))' \
        "$_TS_RUN/secrets" "${1:-right}" \
    | _ts_curl -s -o /dev/null -w "store the ${1:-right} login: HTTP %{http_code}\n" -X PUT \
        "$E/providers/demosecure/login" -H 'Content-Type: application/json' --data-binary @-
}
