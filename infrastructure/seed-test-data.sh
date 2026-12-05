#!/usr/bin/env bash
# Puts the organizations, users and shipments of infrastructure/test-data.sql into the
# development database and gives each test user an API key (make seed-test-data).
#
# A user who already has an active API key keeps it and gets no new one (bug fixes L56):
# keys are shown once, so running this again says that the existing key is kept. To get a
# new key for such a user, revoke the old one first:
#   cd courier-engine && cargo run -- admin revoke-api-key --prefix <prefix>
set -euo pipefail
cd "$(dirname "$0")/.."
. infrastructure/lib/dotenv.sh
dotenv_load .env
COMPOSE=${COMPOSE:-docker compose --env-file .env -f infrastructure/docker-compose.yml -p courier}
# The Engine's admin commands run as the Engine's own database account (bug fixes M2).
DATABASE_URL=$(dotenv_engine_url)
export DATABASE_URL
EMAILS="asha@acme.example.com ravi@acme.example.com meena@globex.example.com arun@globex.example.com ops@platform.example.com"

$COMPOSE exec -T postgres psql -X -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" \
    <infrastructure/test-data.sql

for email in $EMAILS; do
    active=$($COMPOSE exec -T postgres psql -X -tA -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" \
        -v email="$email" <<'SQL'
SELECT count(*) FROM api_keys k JOIN users u ON u.id = k.user_id
 WHERE u.email = :'email' AND k.revoked_at IS NULL;
SQL
)
    if [ "$active" != 0 ]; then
        printf '%-28s existing API key kept (shown only when it was made)\n' "$email"
        continue
    fi
    printf '%-28s ' "$email"
    (cd courier-engine && cargo run --quiet -- admin create-api-key --email "$email" --name test-data) \
        | sed -n 's/^api_key: //p'
done
