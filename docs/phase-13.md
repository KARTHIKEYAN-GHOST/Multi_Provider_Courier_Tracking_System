# Phase 13: a new courier needs only what its users have

Whoever adds a courier (an organization's admin or a platform admin; any organization user
before bug fixes 4c1) usually does not know whether the courier offers an API for programs
or only a website, and cannot say for every courier whether its owner permits automatic lookups. They know its name, its address and the login or
API key the courier or their own organization gave them. Since Phase 13 that is all they give.

## What changed

1. **No method.** `method` is optional in `POST /v1/providers` and `admin add-provider`
   (usually left out). The courier is stored with an empty method.
2. **The AI finds out.** The task tells the agent that nobody said how the courier is
   tracked: start at the address, look for an API; if the stored login is an API key or a
   token, the courier most likely has one; otherwise read its tracking page. Its `finish`
   must say what it built, `"method": "api"` or `"scrape"`; without it the work is sent back.
3. **The adapter's migration records it.** The migration is written after the agent's answer:
   the provider and adapter rows get that method and the courier becomes `live` with it.
   The commit message says "tracked through its API" or "... its website".
4. **No permission.** The `permitted` field and `admin set-scraping-authorized` are gone; the
   Engine no longer refuses a website courier for lack of a recorded permission. (An older
   caller that still sends `permitted` is accepted; the value is ignored.)
5. **The login is whatever the courier gave**, as before: `{"api_key": "..."}`,
   `{"email": "...", "password": "..."}`, `{"customer_id": "...", "token": "..."}`. It is
   stored encrypted; the agent and the trial run see only placeholders.

## Adding a courier now

```bash
curl -s -X POST http://127.0.0.1:8080/v1/providers \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{
        "name": "Shree Courier",
        "tracking_url": "https://www.shreecourier.example/",
        "login": { "api_key": "the key Shree Courier sent you" }
      }'
# 202 {"code": "shreecourier", "status": "building"}
```

`admin list-providers` shows the method as `?` until the adapter is built.

## Files

- Engine: `services/onboarding.rs` (method optional, permission removed), `api/providers.rs`,
  `services/repairs.rs` (`NewProvider.method` optional), `db/providers.rs` (no permission
  gate; `tracking_method` may be empty in the list), `cli.rs` (`add-provider` without
  `--method`/`--permitted`; `set-scraping-authorized` removed), migration
  `0029_method_found_by_the_ai.sql`.
- AI repair service: `scaffold.py` (`write_migration` after the agent's answer; the migration
  sets `tracking_method`), `agent/tools.py` (`finish` with `method`), `prompts.py` (find out
  how the courier is tracked), `service.py`.

## Docker

A worker reaches the courier at the adapter's own address, or at `<KEY>_BASE_URL` if that is
set in `.env` (every generated worker service has it). The demo couriers point at the
`demo-site` container. The demo site's test account and API key come from
`DEMO_SITE_SECURE_PASSWORD` and `DEMO_SITE_API_KEY` in `.env`; without them those demo couriers
answer 503. A courier the AI should build from a page inside Docker is given by the page's IP
address (`docker inspect courier-demo-site-1`), never a container name: the agent refuses
private addresses written as names.

## Responsibility

The system no longer records whether a courier's website may be queried automatically. Each
organization should add only couriers it is allowed to track this way (by its contract with
the courier, the API access it was given, or the courier's terms). Lookups stay polite: the
per-courier rate limits, the agent's request allowance and the trial run's allowance are
unchanged, and CAPTCHAs and one-time codes are still answered only by a person.
