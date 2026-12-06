# Review_1, part 3: reliable repair, limits, richer results, browser adapters

Before this part, a repair's pause on a courier lifted on a timer whether or not the fix
worked; some failures were never counted; the AI's spending had a task count but no token
cap; a result had only events; and a courier whose tracking page is built by scripts could
not get an adapter. Now a repair is done only when the fix is seen working, every failure
counts towards an adapter's health, the AI's tokens are capped per day, a lookup brings the
ETA, origin, destination and weight, the AI proposes what unmapped status wordings mean, and
an adapter can read its courier in a real, fenced browser.

## 3a. Repairs that are proven

**A merged fix holds the courier until it is seen working.** When the pull request of a
repair is merged, the courier's lookups stay paused (as during the repair) and the Engine sends
*canary* lookups: one shipment of the courier, every 10 minutes (the first after 3), preferring
the shipments whose failures went into the repair, and moving on to another shipment when one
was asked in the last hour. The first telling result from an adapter version first seen after
the merge decides:

| The new version's result | Verification | What follows |
|---|---|---|
| `SUCCESS` | `passed` | the pause lifts, the failed lookups run again at once, alert `adapter_repaired` |
| `PARSE_ERROR`, `SCHEMA_DRIFT`, `INTERNAL`, `ADAPTER_TIMEOUT` | `failed` | the pause lifts, a person is told (`needs_person`, `repair_did_not_help`); a new repair may open |
| anything else (`NOT_FOUND`, the courier down, blocked, a login) | none yet | the next canary tries again, with another shipment |
| no new version within 6 hours | `timed_out` | the pause lifts, a person is told (`repair_not_verified`) |

`admin list-repairs` shows `merged, being checked`, `merged, works`, `merged, did not help`
or `merged, never seen working`.

**Every failure counts.** Failures while a fix is being checked open no new repair. A courier
with few lookups gets a repair too: three different shipments failing within 7 days, after the
version's last success. Every 24 hours of accepted runs (by the Engine's clock, not the
worker's) give each adapter's newest version a success rate; below 50 % over at least 10 runs raises `adapter_degraded` (once a day per
version). A user's own login refused, a challenge left unanswered or too many challenges do
not count against the adapter.

**A failure page too large for the message is cut, not dropped.** A failure's page over the
message limit used to be dropped, so the repair never saw it; it is cut to fit (at least 2,000
bytes, never less).

**Nothing waits for ever without someone knowing.** A task nobody picked up within 24 hours,
repairs used up, a fix that did not help or was never seen working: each raises
`needs_person` (once a day each, `details.reason` says which).

The intervals in the SQL come from the Rust constants (`VERIFY_WAIT_HOURS`,
`REPAIR_PAUSE_HOURS`, `LOW_VOLUME_*`); a test fails if they part.

## 3b. The AI's tokens are capped

The AI repair service reports the tokens every task used (its model's own counts: OpenRouter's
`usage`, Claude's input including its cache, and output) to
`POST /internal/v1/repairs/{id}/usage` with the task's claim token, before the task's result.
A repair counts for the platform; a new courier's build counts for the organization that
added the courier (the platform's when a platform admin added it); a site search uses no model.

| Setting (`.env`) | Default | Meaning |
|---|---|---|
| `AI_TOKENS_PER_DAY` | 20,000,000 | all AI tasks, last 24 hours; 0: no cap |
| `AI_TOKENS_PER_ORGANIZATION_PER_DAY` | 5,000,000 | one organization's builds, last 24 hours; 0: no cap |

A task is handed out only while tokens are left, with what is left as its budget; the service
stops the model once the budget is spent and the task fails with that reason. The caps are
counted, not reserved: the model's last answer may go past the budget, and a task whose
service is killed outright (out of memory) reports nothing, so a day can end somewhat over. A task waiting
for tokens shows `waiting: platform tokens used up` (or `organization`) in `admin
list-repairs`, and a person is told once a day per cap (`needs_person`,
`platform_tokens_used_up` / `organization_tokens_used_up`). The task starts by itself when
tokens are free again.

## 3c. Richer results

A successful lookup may describe the parcel (never the recipient):

```json
"shipment": {
  "eta": "2026-11-27T00:00:00Z",
  "origin": { "city": "Chennai", "country": "IN" },
  "destination": { "city": "Pune", "postal_code": "411001" },
  "weight": { "value": 1.25, "unit": "kg" }
}
```

Every field is optional; one left out keeps what an earlier lookup read. A date alone is given
as 00:00 UTC; an ETA more than a year away is a misread and not kept. Weights are in `kg`,
`g`, `lb` or `oz`. Adapters return it as the third argument of `TrackingResult`
(`ShipmentDetails`); the login is hidden in its text like in events.

`GET /v1/tracking-requests/{id}` (and the list) shows `eta`, `origin`, `destination` and
`weight`. Places, in events too, are typed: `city`, `state`, `country`, `postal_code` and
`raw` (the courier's own words), each a text or null, nothing else.

**The AI proposes what unmapped wordings mean; an admin decides.** Between tasks (every 30
minutes, `AI_REPAIR_MAPPING_CHECK_S`; 0: never) the service asks for up to 20 wordings events
carry but no mapping covers and nobody decided on, asks its model once (the wordings go to it
as data; never the events' descriptions, which often name the recipient), and sends back a
status for each, or "unsure". The tokens count for the platform's
cap. Nothing is mapped until a platform admin accepts:

| | API (platform admins) | Command line |
|---|---|---|
| list | `GET /v1/status-mappings/proposals[?status=proposed\|accepted\|rejected\|unsure]` | `admin list-mapping-proposals` |
| accept | `POST /v1/status-mappings/proposals/{id}/accept` | `admin accept-mapping-proposal <id>` |
| reject | `POST /v1/status-mappings/proposals/{id}/reject` | `admin reject-mapping-proposal <id>` |

Accepting maps the wording (source `ai`, audited as the admin) and updates the stored events
and shipments in the same transaction; a wording mapped by hand meanwhile (even at the same
moment) answers 409 and the hand-made mapping stays. A
rejected wording is not proposed again; an unsure one is asked again after a week. New
proposals raise `needs_person` (`mapping_proposed`, once a day). The AI's reason is shown as
its words, without control characters.

## 3d. Adapters that use a browser

For a courier whose tracking answer is built by the page's scripts, an adapter says
`uses_browser: ClassVar[bool] = True` (literally; the AI's code may not set it any other way)
and reads the page with `page = await ctx.browser()`, keeping it with `ctx.keep_page(html)`
before reading it. The page is narrow: `goto`, `fill`, `click`, `press`, `select_option`,
`wait_for_selector`, `wait_for_load_state`, `text`, `content` and `url`, text in and text out;
never Playwright's own objects, from which a browser outside the fence could be started (the
guard refuses those names in the AI's code too).

- **Its own image.** Such a worker runs `courier-adapters/Dockerfile.browser` (Chromium,
  bubblewrap); every other worker keeps the small image. The AI repair service moves a
  courier's worker to it in `infrastructure/docker-compose.yml` when its adapter uses a browser.
  It needs the same profiles as the AI repair service: load the AppArmor profile once with
  `sudo make apparmor` (`BROWSER_WORKER_APPARMOR`, `BROWSER_WORKER_MEM_LIMIT`, default 1 GB).
- **No network of its own.** Chromium runs in an empty network namespace: it cannot connect to
  anything, whatever runs in it. Every request of a page is handed to the worker, which sends it
  with the adapter's fenced HTTP transport, as `ctx.http()` would: only the adapter's own hosts,
  names resolved and checked when connecting. The worker follows redirects (at most 5), every
  hop checked the same way. WebSockets and anything else find no network. A page opens only
  `http` and `https` addresses (never `file://`), and may have at most 200 requests fetched, 6
  at a time.
- **Contained.** Chromium runs inside bubblewrap with an empty environment, a read-only file
  system but for a small `/tmp`, a PID namespace and `/proc` of its own (the worker's broker
  account is out of its reach) and the seccomp filter the AI repair service uses. Each lookup
  gets a fresh browser context. Without bubblewrap there is no browser.
- **Tried live first.** The AI's trial runs a browser adapter in the sandbox with a browser of
  its own; the sandbox has no network, so every request of the page is handed to the service,
  which answers it like the adapter's HTTP requests (approved hosts only, the login filled in
  outside). Pictures, media and fonts are not fetched. What the page asks for by itself on other
  hosts is refused without failing the adapter. Such a trial gets a larger address-space limit
  (Chromium reserves 256 GB of address space; not memory), and four times the requests.

A slow page is a network timeout and an unreachable one a connection error, as for HTTP.
