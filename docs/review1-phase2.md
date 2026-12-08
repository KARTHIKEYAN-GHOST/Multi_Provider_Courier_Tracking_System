# Review_1, part 2: people in the loop

> Since removed (2026-12-07): the human interface (the web page at port 8088) is gone; the system is a server only, and challenges are listed and answered through the API (`GET /v1/interventions`, `POST /v1/interventions/{id}/response`).

Before this part, a courier could ask for a one-time code or a CAPTCHA, and only platform
admins could answer. Now a courier can also ask for a login, a fresh login or a session; the
organization whose login it is answers its own challenges; a webhook tells someone when one
waits; a login is reused across lookups; and the AI building an adapter can stop and ask a
person.

## Challenges and their answers

| Kind | Answer | Asked by |
|---|---|---|
| `otp`, `captcha` | one text value (`{"response": "424242"}`), as before | adapters, the AI build |
| `login` | the values the challenge lists (`{"answer": {"username": "...", "password": "..."}}`) | adapters (`login_required`), the AI build |
| `relogin` | the same, when the courier ended a session | the worker, for an adapter with `relogin_fields` |
| `session` | the same, e.g. a cookie the person copies from their browser | adapters (`session_required`) |

A challenge that takes values lists them as `fields`: 1 to 8, each with a `name` (lower-case
letters, digits, underscores), a `label`, and optionally `secret` (default true: a password
input, never shown back), `optional` (default false) and `max_length` (default 256, at most
4096). The Engine refuses an answer that has other keys, misses a needed value, holds a value
that is not text, too long or with control characters, has no value at all, or is over 16 KiB.
A label may not hold control or text-direction characters. Values are kept as
typed (a password may start with a space). Answers are stored encrypted with the master key,
handed to the worker over the internal API only, and deleted once used.

While a login, relogin or session challenge waits, the job's status is `WAITING_FOR_OTP` (a
CAPTCHA: `WAITING_FOR_CAPTCHA`); the challenge's `kind` says what is asked.

## Who answers

- A **platform admin**: every challenge.
- An **organization's admin**: the challenges on the organization's own login for that
  courier (its shipments' scope is `org:<id>`).
- The **user whose lookup hit it**: the same, for their own lookup.
- Everyone else does not see it: the list leaves it out, and the challenge answers 404, like
  one that does not exist. A challenge on a lookup of the platform's own shipments (scope
  `platform`, which uses the platform's login) is the platform admins' only: its codes go to the
  platform. A lookup of an organization's shipment never uses the platform's login.
- A question of the AI build: platform admins, and the admins of the organization whose
  login the build uses.

Every answer is audited (`intervention.answered`: who and which challenge, never the value).

The human interface (`make run-human-interface`) now lets every user sign in; each sees what
they may answer. A challenge with fields shows one input per field (password inputs for
secret ones).

## Webhooks

When a challenge starts to wait, the Engine posts to:

- the organization's webhook, for a challenge on its own login. An organization's admin sets it:
  `PUT /v1/webhook {"url": "https://..."}` answers the signing secret **once**;
  `GET /v1/webhook` shows the address; `DELETE /v1/webhook` removes it. A new `PUT` makes a new
  secret;
- the platform's webhook, for a challenge on the platform's login or a question of the AI
  build that uses it: `ENGINE_WEBHOOK_URL` and `ENGINE_WEBHOOK_SECRET` (32 characters or more)
  in `.env`. The Engine refuses to start with only one of them, or with an address that is not a
  public https name.

The call carries identifiers only, never the prompt, the picture or a tracking number:

```json
{"event": "challenge.waiting", "challenge_id": "…", "kind": "otp", "purpose": "lookup",
 "courier": "acme", "expires_at": "2026-12-05T10:15:00Z",
 "answer_url": "https://courier.example.com/v1/interventions/…"}
```

`answer_url` is `{ENGINE_PUBLIC_URL}/v1/interventions/{id}`, the challenge in the Engine's API
(`ENGINE_PUBLIC_URL`: an https address with a public name; unset: null). It replaced
`ENGINE_ANSWER_LINK_BASE`, the human interface's address, when the interface was removed.
Headers: `X-Courier-Delivery` (an id, the same on every try), `X-Courier-Timestamp` (Unix
seconds) and `X-Courier-Signature: sha256=<hex>`, the HMAC-SHA256 of `<timestamp>.<body>` with
the secret. Check the signature, and refuse a timestamp more than a few minutes old.

Notices about a courier (Phase 7.6) go to the same webhooks, signed the same way: the courier
went live (`courier.live`), its build failed (`courier.failed`), or it has no online tracking
(`courier.no_online_tracking`). Each organization whose users wait on the courier, and that has
a webhook, is told, with the ids of its own waiting requests; the platform's webhook is told of
every change, with none. Nobody else is: a notice would tell a stranger the courier exists.
They are made by a database trigger on the courier's status (migration 0060), so every path
sends them. `reason` is a fixed word (`live`, `no_online_tracking`, `site_not_found`,
`build_failed`, `needs_login`, `login_refused`); `retry_at` is when the courier is tried again
(the next automatic build round, or the re-check), or null. Never the courier's name, a number
or the failure's text, which can hold a courier page's words:

```json
{"event": "courier.failed", "courier": "azeemtransport", "reason": "build_failed",
 "request_ids": ["0193a1b2-…"], "retry_at": "2026-12-09T08:00:00Z"}
```

Sending is fenced, because the address is chosen by someone else: https only; the name is
resolved first and every address must be public (no loopback, private, link-local, shared,
unique-local, multicast or documentation range, also none embedded in an IPv6 address); the
connection goes to that checked address only; no redirects; 10 seconds at most; the answer is not
read; port 443 or 8443 only. Calls go out side by side, so a slow receiver delays no one else. A
failed call is tried again after 10 s, 30 s, 1, 2 and 5 minutes (six tries), and only while the
challenge still waits (a notice: while its courier exists). Settled deliveries are deleted after a week. Setting or deleting a webhook
is audited (`webhook.set`, `webhook.delete`, with the address's host only).

## Logins reused, and a session that ended

`ctx.saved_login` lets an adapter keep what signing in gave it (cookies, a token) for the next
lookups: `load()`, `save(data, ttl_s=1800)`, `forget()`. It is kept in Redis, encrypted with
`WORKER_SESSION_KEY`, under a name made from the login's reference and its values, so another
organization's login never finds it and a changed password starts afresh. Only a stored login is
kept this way; one a person typed is not (it could be any organization's).

When the adapter raises `AuthExpired` after using a saved login, the worker forgets it and runs
the lookup once more (the adapter signs in afresh). If that fails too, or nothing was saved, and
the adapter sets `relogin_fields`, the worker asks a person with a `relogin` challenge instead of
failing; the answer reaches the adapter's `resume` as a dict. An adapter without
`relogin_fields` fails with `AUTH_EXPIRED` as before. The provider's `max_challenges` bounds
how often one lookup asks.

The dummy adapter shows both: `DUMMY-LOGIN-…` asks for a login (demo / demo-pass) and
`DUMMY-RELOGIN-…` ends its session.

## The AI build asks a person

While it explores a courier's site, the agent may use `ask_person` for a code the site sent, a
CAPTCHA, or a sign-in the stored login cannot give: at most 3 times per task, waiting at most 15
minutes each (never past the task's own time). The question raises the `challenge_waiting`
alert and the webhook like any other. The agent never sees the answer: it writes
`{{answer.code}}` or `{{answer.<name>}}`, which is filled in when a request is sent and hidden in
everything it reads back. A CAPTCHA question shows the person a picture of the CAPTCHA's element
only (never the whole page, which could show a login typed into it; `html`, `body` and elements
larger than 600 × 300 pixels are refused). Values a person typed into a lookup's login are hidden
from evidence and failure texts like a stored login, and a wrong one fails only that lookup: it
never marks the organization's stored login refused. The page that answers a
build question warns that the AI wrote it after reading the courier's site: answer only what
that courier itself asks for.

Internal API (the AI repair service's token, and the claim token in `X-Claim-Token`):

- `POST /internal/v1/repairs/{id}/questions` → 201 `{"id", "expires_at"}`; 404: no running
  build or repair under this claim (a site search never asks); 409 `too_many_questions`; 422.
- `POST /internal/v1/repairs/{id}/questions/{question}/answer` → `{"status": "pending" |
  "answered" | "expired" | "closed"}`, with `response` or `answer` once: the answer is then
  deleted. Unanswered questions expire; those of a task that ended are closed.

## Settings

| Setting | Where | What |
|---|---|---|
| `ENGINE_WEBHOOK_URL`, `ENGINE_WEBHOOK_SECRET` | `.env` | the platform's webhook (both or neither) |
| `ENGINE_PUBLIC_URL` | `.env` | the Engine's public https address, for the link in webhook calls, e.g. `https://courier.example.com` |
| `ENGINE_NO_TRACKING_RECHECK_DAYS` | `.env` | days before a courier with no online tracking is looked at again while somebody waits on it (default 60, 30-365; the Engine refuses to start otherwise) |
| `ENGINE_BUILD_JOBS` | `.env` | compile jobs of the Engine image (default 1; each takes about a gigabyte) |

Every AI-written worker now gets the Engine's internal address and a worker token (also the four
written before: demoexpress, demoparcel, democargo, demopost), so a courier without a login
can still be resumed after a code. Run `make worker-tokens` once after updating.

`make deploy` (and the automatic update) now updates the AI repair service first when it runs,
so a new Engine never hands its tasks to an old service. Restarting it stops a build in
progress (the task is picked up again after its claim times out): deploy when no build runs.

## Updating

Migration 0041 runs when the Engine starts. Deploy the adapters' workers and the AI repair
service with the Engine: an older worker cannot read an `{"answer": {...}}` and an older service
has no `ask_person`, but neither breaks anything that worked before.

## Tested

- `courier-engine/tests/phase2_people.rs` (14 tests): who sees and answers (organization admin,
  requester, colleague, another organization, the platform's login), JSON answers and their
  refusals, fields that do not fit the kind, the build's questions (once-only answer, claim,
  limit, expiry, closing), the webhook API, signed deliveries, retries and drops, the settings.
  Unit tests: the field and answer rules, public addresses, URL rules, the signature.
- `courier-adapters/tests/test_people_in_the_loop.py` and `test_sessions.py`: the new kinds,
  saved logins (isolation, typed logins not kept, a changed password), relogin.
- `courier-human-interface/tests/test_app.py`: sign-in for every user, field forms, the
  warning on build questions.
- `courier-ai-repair/tests/test_ask_person.py`: asking, waiting, hiding, the CAPTCHA picture of
  its element only, the Engine client; `test_scaffold.py`: every worker gets its token.
- `courier-contracts`: the new kinds and fields, valid and invalid fixtures.
- `tests-e2e/test_interventions.py`: platform-login challenges stay with platform admins.
