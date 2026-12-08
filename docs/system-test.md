# Whole-system test (live, with Claude)

> Since removed (2026-12-07): the human interface (the web page at port 8088) is gone; the system is a server only, and challenges are listed and answered through the API (`GET /v1/interventions`, `POST /v1/interventions/{id}/response`).

The whole system was run from top to bottom five times (2026-11-27, twice, and 2026-11-30, three times) on this machine: the real Engine,
real workers, PostgreSQL, RabbitMQ, Redis, the demo courier website, the AI repair service
with Claude (`claude-code`, `claude-opus-5-5`) pushing to GitHub, and the automatic update
pulling, checking and deploying. Nothing was simulated.

The stack used its own database (`courier_systest`), its own queue prefix (`systest.`) and
its own ports (Engine 18080/18081, human interface 18088), so the development stack and its
database were not touched. Users: an organization user (`user@systest.example`, organization
"Systest Traders") and an admin (`ops@systest.example`).

# First run

## Results

| # | Scenario | Result |
|---|---|---|
| 1 | The adapter exists and works | passed |
| 2 | The courier asks for a one-time code or a CAPTCHA; a person answers | passed |
| 3 | The adapter exists but breaks; the AI repairs it by itself | passed |
| 4 | The courier has no adapter; the AI builds it by itself | passed |

### 1. The adapter exists and works

The Engine reads the courier and its adapter from the database and sends the job to the
adapter's queue; the worker fetches the data; the Engine stores it.

| Number | Courier | Job | Shipment | Raw answers | Events |
|---|---|---|---|---|---|
| DUMMY-OK-SYS1 | dummy (API-like) | COMPLETED | DELIVERED | 1 (JSON) | 3 |
| DEMO-OK-SYS1 | demosite (website) | COMPLETED | DELIVERED | 1 (HTML) | 5 |
| DEMO-TRANSIT-SYS1 | demosite | COMPLETED | IN_TRANSIT | 1 (HTML) | 3 |

Both forms are stored: `raw_tracking_responses` keeps the courier's answer exactly as
received (the whole HTML page), and `tracking_events` the formatted events (time, the
courier's own status text, the normalized status, the parsed place).

### 2. A person answers the one-time code and the CAPTCHA

- `DEMO-OTP-SYS2` and `DEMO-CAPTCHA-SYS3` stopped in `WAITING_FOR_OTP` / `WAITING_FOR_CAPTCHA`.
- The organization user is refused the challenge list (403); only the admin sees it.
- The admin (the project owner, at the human interface) read the code from the demo site's
  pretend phone and the digits from the picture, and answered both.
- Both lookups then completed (`SUCCESS`, IN_TRANSIT, 1 raw page and 3 events each). Each
  answer was fetched by the worker once and audited (`intervention.resolve`).
- In between, the workers were restarted by a deploy: the lookups continued from their
  saved sessions instead of starting over.

### 3. The adapter breaks; the AI repairs it

| Time | What happened |
|---|---|
| 17:01 | Three different shipments (`DEMO-NEWLAYOUT-SYS1..3`) get the redesigned page: `SCHEMA_DRIFT` |
| 17:02 | The Engine opens a repair task for `demosite` by itself (third shipment in 24 hours) |
| 17:02–17:05 | Claude reads the adapter and the failing pages, rewrites the parser to read the new timeline layout as well as the old table, raises the version to 0.2.1, adds tests; the sandbox runs them |
| 17:05 | The AI service pushes `d71f99b` to `main`; no permission was asked |
| 17:05 | The automatic update pulls it, runs the contract and adapter checks, rebuilds, migrates and restarts the Engine and the workers |
| 17:06 | A refresh of `DEMO-NEWLAYOUT-SYS1` and a new `DEMO-NEWLAYOUT-SYS5` complete (IN_TRANSIT, raw page and 3 events each) |

### 4. The courier has no adapter; the AI builds it

| Time | What happened |
|---|---|
| 17:01 | "Demo Express" is inserted straight into `providers` (status `building`, a tracking address, notes on how to track) |
| 17:01 | The organization user tracks `DEMO-TRANSIT-SYS4` with it: accepted, `provider_status: building`, no job yet |
| 17:01 | The Engine opens a `new_provider` task by itself |
| 17:05–17:22 | Claude opens the site in the browser, saves pages as fixtures (consignment numbers removed), writes the adapter, its parser and tests; the scaffold adds the queues, the worker service and the migration `0021_provider_demoexpress.sql`; the sandbox runs the checks |
| 17:22 | The AI service pushes `fbf0678` to `main` |
| 17:22 | The automatic update pulls it, checks, migrates (the courier becomes `live`) and starts the new `demoexpress` worker with its own token |
| 17:23 | The waiting request starts by itself and completes: IN_TRANSIT, the raw HTML page and 3 events |

## Problems found, and what was done

1. **GitHub's checks failed on the AI's repair commit `d71f99b`** (AI repair service and
   end-to-end), although the repair itself was right. Two older tests assumed the demo-site
   adapter would never change:
   - an AI-service test needed the adapter at exactly version 0.2.0 and replaced the
     adapter's repair-test file; after the real repair the code rules rightly refused that
     (a repair may never remove tests). It now raises whatever version the adapter has and
     keeps the earlier repair's tests.
   - an end-to-end test used the redesigned page as its example of an unreadable page, which
     the repaired adapter now reads. The demo site has a new page, `DEMO-SCRAMBLED-*`, that
     no adapter version knows; the test uses it for `SCHEMA_DRIFT` and checks that the
     redesigned page now succeeds.

   Why it got deployed anyway: the automatic update runs the contract and adapter checks and
   the sandbox runs the adapter's tests; the AI-service and end-to-end suites run only on
   GitHub. The deployed adapter was correct; the failing checks were in the tests.
2. **A repair task can be left `running` with nobody on it** when the AI service stops in the
   middle (here: the test stack's deploy script stopped it; on the Docker stack it does not,
   since `make deploy` does not restart the AI service). The Engine hands such a task out
   again after 2 hours (`CLAIM_TIMEOUT_HOURS`). Recovery worked as designed; the task then
   finished on its second try.

## The automated suites afterwards

1005 tests pass on the code after the two AI commits and the fixes: 99 contract, 210 Engine,
456 adapter (30 more: Demo Express's and the demo site's repair tests), 31 human interface,
150 AI repair service, 59 end-to-end. The end-to-end test of a courier added by a user failed
once in a full run (it waits on the 60-second recheck of waiting requests) and passed in
every run since.

# Second run: adapters removed, so the agent does the work again

Before the second run, the AI-built code was taken out of `main` (`e4774bd`): Demo Express
was deleted entirely (adapter, tests, queues, worker, migration) and the demo-site adapter was
rolled back to 0.2.0, as before the AI's repair. A new demo courier was added to the demo
site, **Demo Secure**, whose tracking page needs a sign-in (form with a one-time token,
session cookie, its own page layout), so the agent had to build an adapter that logs in.

Fresh stack: database `courier_systest2`, queue prefix `systest2.`, its own demo site on port
18090 (current code; the Demo Secure password random, only in a private file).

## Results

| # | Scenario | Result |
|---|---|---|
| 1 | Existing adapters (dummy, demo site; also "not found") | passed |
| 2a | CAPTCHA answered by a person | passed |
| 2b | One-time code answered by a person | not passed: every answer was wrong (see below) |
| 3 | The adapter breaks; the AI repairs it | passed |
| 4 | No adapter (Demo Express, put into the database); the AI builds it | passed on its third try (two system problems found and fixed on the way) |
| 5 | No adapter and a login (Demo Secure); the AI builds it with the login | passed |
| 6 | Couriers with local tracking addresses through the API | refused (422) |

### Timeline

| Time | What happened |
|---|---|
| 17:55 | Three redesigned pages: `SCHEMA_DRIFT`; the Engine opens a repair of `demosite` |
| 17:55 | Demo Express inserted into the database; a user's request waits (a refresh gets `adapter_being_built`); its build task opens |
| 17:58 | Demo Secure inserted (stopped), its login stored by the organization user through `PUT /v1/providers/demosecure/login` (encrypted, the organization's own), `admin retry-provider` starts the build; a request waits |
| 17:58 | Claude's repair of the demo site published (`3c99248`), deployed 17:59; the failed shipment and a new one complete |
| 18:02 | Demo Express try 1 fails: GitHub cut the AI service's clone off (`early EOF`), not retried |
| 18:08 | Claude's Demo Secure adapter published (`79ba431`): it signs in with `{{login.email}}`/`{{login.password}}` while building, and with `ctx.credentials()` in the adapter. Deployed 18:09; the waiting request completes 11 seconds later |
| 18:16 | Demo Express try 2 fails at the push: `main` had moved meanwhile (a fix pushed by the operator) |
| 18:20 | AI service restarted with the fixes below |
| 18:36 | Demo Express try 3 published (`bf3183d`), deployed 18:41; the request that waited since 17:55 completes (IN_TRANSIT, raw page, 3 events) |

All AI commits of this run passed every GitHub check.

### The login was never exposed

- The password is in no commit, no file of the checkout, no AI log or working folder, and no
  database table (raw pages included); the AI even replaced the account's email by a
  placeholder in the saved pages.
- Audited: `credential.set` (by the user), `credential.agent_use` (the AI, once, while its
  task ran), `credential.resolve` (the worker).
- The lookup used the organization's own login; the shipment is shared only inside that
  organization (`access_scope = org:...`).

### The one-time code

Four OTP lookups failed: each new challenge was answered with a wrong code within 2 to 13
seconds of being created, three times in a row (then `CHALLENGE_LIMIT_EXCEEDED`), from the
admin's key. The system's side was checked: the deployed adapter gets the tracking page with
the right code and the "try again" page with a wrong one, the pretend phone shows the code
the site expects, and the CAPTCHA (same path) was answered and completed. The answers came
faster than a person reads and types a code; the cause was outside the system and is to be
retried. Wrong answers were handled as they should be: a new challenge saying the previous
answer was not accepted, and a stop after three.

## Problems found, and what was done

1. **Security: the agent could be pointed at this machine** (`e4774bd`). For a new courier
   the agent may reach the exact tracking address even on this machine, assumed to be set
   only by the operator. But any API user can register a public-looking name that resolves
   to 127.0.0.1, with any port (the Engine's internal API, for example). Now the exception
   holds only for an address written as a local one (IP, `localhost`), which the API refuses.
2. **A refused login was reported as `SCHEMA_DRIFT`** by the adapter the AI wrote (tested
   live with a wrong stored password). Three of those would send a working adapter to be
   repaired. Cause: the agent's rules never said what a refused login is. They now say
   `AuthInvalid`, and ask the agent to try a wrong password once while building (`16e4ece`).
   The adapter was fixed by hand (`1dbbeed`, 0.1.1): it raised before keeping the page, so no
   sample was stored and no repair task could be opened for it. Live again: wrong password
   `AUTH_INVALID`, right password data.
3. **A finished adapter was thrown away because `main` moved during the task** (Demo Express
   try 2). Now the work is replayed on top of what was pushed meanwhile, checked again and
   pushed, never forced; a conflict, a migration number taken meanwhile or failing checks
   still fail the task (`b65d427`).
4. **A clone cut off by GitHub was not retried** (Demo Express try 1: "unexpected disconnect",
   "early EOF" were not recognized as network trouble). Now they are (`b65d427`).
5. **With the demo-site adapter rolled back, an end-to-end test paused the courier for the
   tests after it**: its third unreadable shipment opened a repair. The test no longer uses
   the page whose result depends on the adapter's version (`e4774bd`).
6. The test stack's deploy no longer stops the AI service (the first run's stuck task).

## The automated suites after the second run

1033 tests pass: 99 contract, 210 Engine, 474 adapter, 31 human interface, 160 AI repair
service, 59 end-to-end.

# Third run: all AI-built code removed again

On 2026-11-30 all AI-built code was taken out of `main` again (`bbc48b1`): Demo Express and
Demo Secure deleted entirely (adapters, tests, fixtures, queues, workers, migrations 0021 and
0022), the demo-site adapter rolled back to 0.2.0. The agent's rules and the fixes from the
second run stayed. Fresh stack: database `courier_systest3`, prefix `systest3.`, new secrets.

## Results

| # | Scenario | Result |
|---|---|---|
| 1 | Existing adapters (dummy, demo site; "not found") | passed |
| 2 | One-time code and CAPTCHA answered by a person | passed (each answered once, accepted at the first try) |
| 3 | The adapter breaks; the AI repairs it | passed |
| 4 | No adapter (Demo Express); the AI builds it | passed, first try |
| 5 | No adapter and a login (Demo Secure); the AI builds it | passed, first try; a refused login is `AUTH_INVALID` |
| 6 | Couriers with local tracking addresses through the API | refused (422) |

### Timeline

| Time | What happened |
|---|---|
| 10:03 | Three redesigned pages: `SCHEMA_DRIFT`; the repair task opens. Demo Express (database) and Demo Secure (its login stored by the organization user through the API, then `retry-provider`) get their build tasks; their requests wait |
| 10:07 | Claude's repair of the demo site published (`229f673`), deployed 10:08; the failed shipment and a new one complete |
| 10:08 | An OTP and a CAPTCHA lookup wait; a minute later both still unanswered (nothing answers automatically) |
| 10:11 | The admin answers both once at the human interface; both lookups complete (raw page and 3 events each) |
| 10:11 | Claude's Demo Express adapter published (`6977a99`), deployed 10:12; the request waiting since 10:03 completes 25 seconds later |
| 10:15 | Claude's Demo Secure adapter published (`0adc61c`): "treats a refused login as AuthInvalid", the rule added in the second run; deployed 10:16; the waiting request completes with the organization's login |
| 10:17 | Live: a wrong stored password gives `AUTH_INVALID` (not retried, no repair), the right one data again |

Every task succeeded on its first try, no person did anything but answer the code and the
CAPTCHA, and every commit passed all GitHub checks. The password of Demo Secure is in no
commit, file, AI log or working folder, raw page, failure sample, audit row or task; the AI
fetched it once (audited) and replaced the account's email by a placeholder in its saved pages.

The one-time code, which failed in the second run, passed: answered once, accepted at the
first try. The second run's failures came from answers given within seconds of each challenge
from outside the system.

## The automated suites after the third run

1025 tests pass: 99 contract, 210 Engine, 466 adapter, 31 human interface, 160 AI repair
service, 59 end-to-end. The end-to-end test of rate-limited couriers (calls at least 0.6 s
apart) failed once while the live test stack and the AI service ran on the same machine; it
passed three times on its own and in the next full run.

# Fourth run: only the test couriers ship

On 2026-11-30 the hand-written courier adapters were removed (`719e46e`: DHL, Delhivery,
Safexpress, ABT, Balaji Roadlines, The Professional Couriers, and what remained of Demo
Express and Demo Secure); migration 0021 removes their rows, and the demo-site adapter is back
at 0.2.0. Only `dummy` and `demosite` ship. The agent's example adapter, shown when it writes
a new one, is now `demosite` (it was Delhivery or Balaji).

The stack was started with the committed test-stack script (`infrastructure/test-stack/`,
docs/manual-test.md): database `courier_systest4`, prefix `systest4.`, ports 18180/18181
(Engine), 18188 (human interface), 18190 (demo site), next to the owner's own manual stack.
The fresh database held only `demosite` and `dummy`.

## Results

| # | Scenario | Result |
|---|---|---|
| 1 | Existing adapters (dummy, demo site, "not found"): raw answer and formatted events stored | passed |
| 2 | The adapter breaks (three redesigned pages, `SCHEMA_DRIFT`); the AI repairs it | passed, `a80198c` (0.2.1) |
| 3 | No adapter (Demo Express, inserted into the database); the AI builds it | passed, first try, `12115c1` |
| 4 | No adapter and a login (Demo Secure; the organization's login stored through the API) | passed, first try, `0ef89ac` |
| 5 | One-time code and CAPTCHA answered by a person | passed (answered once each, accepted) |

- Every waiting request completed by itself after its deploy; refreshing a request for a
  courier being built is refused (409).
- Demo Secure: the lookup used the organization's login (`access_scope org:...`); a wrong
  stored password gives `AUTH_INVALID` (not retried, no repair), the right one data. The
  password is in no commit, file, log, working folder, raw page, sample, audit row or task;
  audited: `credential.set` (user), `credential.agent_use` (AI, once), `credential.resolve`.
- The organization user is refused the challenge list (403); each answer was fetched once
  and audited.
- All four commits passed every GitHub check (8 of 8).

## Problems found, and what was done

1. **A stalled connection to GitHub stopped the automatic update for good.** One `git fetch`
   connected and then hung for 12 minutes; the loop waited on it, so the repair and Demo
   Express were not deployed. The fetch now gives up after `AUTO_UPDATE_FETCH_TIMEOUT_S`
   (default 120 s) and is tried at the next look. Later in the run GitHub was unreachable
   once more and the loop carried on by itself.
2. **Two test stacks could not run side by side**: the script's ports were fixed.
   `TEST_STACK_PORT_OFFSET` moves them.

## The automated suites after the fourth run

922 tests pass on the code with the AI's three commits: 99 contract, 205 Engine, 378 adapter,
31 human interface, 156 AI repair service, 53 end-to-end. (Before them, on the removal
commit: 884. Fewer than after the third run because the removed adapters' tests went with
them; the Engine tests use a test courier that needs a key in place of DHL.)

# Fifth run: answers that are not a broken adapter

Also on 2026-11-30. Before it, the system was changed so that a wrong password, a wrong
one-time code or CAPTCHA, a rate limit, a block or a maintenance page never reaches the AI
(`0a47616`, docs/phase-12.md "What is not a broken adapter"):

- `AUTH_INVALID` no longer opens a repair. The login is marked refused (migration 0024);
  lookups, refreshes and polls with it stop with `409 login_refused` until a new login is
  stored.
- The agent can report that the courier refuses the login it was given; a courier being
  built then waits for a new login without spending its tries, and storing one starts the
  build again.
- At most three repairs per adapter in 24 hours; `NOT_FOUND` counts only for unfinished
  shipments with news in the last 30 days.
- The agent's rules name the exception for rate limits, blocks, maintenance pages and ended
  sessions, and say that a rejected one-time code is asked again.

The demo-site repair was reverted (`91090ba`) so that the agent had something to repair; the
AI-built Demo Express and Demo Secure stayed. The owner's checkout had uncommitted changes
in `topology.yaml` and `docker-compose.yml`, so the stack ran from a separate clone of
`main` (database `courier_systest5`, prefix `systest5.`, ports 18280/18281, 18288, 18290).
Two new couriers were inserted for the agent: Demo Parcel (public pages) and Demo Vault
Logistics (behind the sign-in, given a wrong password first).

## Results

| # | Scenario | Result |
|---|---|---|
| 1 | Existing adapters (dummy, demo site, "not found") | passed |
| 2 | A wrong stored password (Demo Secure): `AUTH_INVALID`, login marked refused, no repair task, no sample; a new lookup and a refresh get `409 login_refused`; the right login stored: both complete | passed |
| 3 | The adapter breaks (three redesigned pages); the AI repairs it | passed, first try, `cb127b7` (3 minutes); pulled, checked, deployed; the broken shipment refreshed and a new one complete |
| 4 | No adapter (Demo Parcel); the AI builds it | passed, first try, `3841d21`; the waiting request completed by itself |
| 5 | No adapter and a wrong login (Demo Vault) | the agent signed in with the stored login, saw the sign-in form come back and reported `login_refused` (1 minute); the login was marked refused, the courier `failed` with `waiting_for_login`, requests answered `409 login_refused`, no try spent |
| 6 | The right login stored for Demo Vault | the build started again within seconds; `f40798c` published first try, deployed; the waiting request completed by itself |
| 7 | One-time code and CAPTCHA answered by a person | passed (each answered once and accepted) |

- The demo password is in none of the three commits, the logs, the tasks, samples, raw
  answers, the audit log or the refusal reasons.
- All three commits passed every GitHub check (8 of 8).
- Not shown live this time: a wrong one-time code (the person answered right the first
  time). The Engine's interventions tests cover it: a wrong answer gives a new challenge,
  and after three the lookup ends; neither reaches the AI.

## The automated suites after the fifth run

942 tests pass on the code with the AI's three commits: 99 contract, 210 Engine, 389 adapter,
31 human interface, 160 AI repair service, 53 end-to-end.

## Sixth run: the trial run before publishing (2026-12-01)

On a fresh stack (`TEST_STACK_NAME=systest6`, ports 18380+), with the AI model
`claude-opus-5-5`, the agent's work was tried against the demo site before each push:

| Task | Trial | Published | Afterwards |
|---|---|---|---|
| Repair demoparcel (3 × `DEMO-NEWLAYOUT-*` failed with SCHEMA_DRIFT) | first attempts sent back (the adapter crashed when the courier could not be reached); then 4 numbers passed | `1164907` (0.1.1) | `DEMO-NEWLAYOUT-1` read again: SUCCESS |
| New courier Demo Locker (behind a sign-in, stored login) | trial number 1: 3 events; trial number 2: 5 events (signed in with placeholders) | `db33963` | the waiting request: IN_TRANSIT, 3 events |
| New courier Demo Cargo (public) | 3 events; 5 events; not found | `0dc3e47` | the waiting request: IN_TRANSIT, 3 events |

Each commit message carries a line "Tried live before publishing: ...". The stored password
is in no commit and no log. GitHub's checks passed on the commits.

The gate was also run by hand on the old and the repaired Demo Parcel against the live site,
with `DEMO-NEWLAYOUT-1` as a shipment read before: 0.1.0 was rejected ("SchemaDrift: the page
has no history table"), 0.1.1 passed (3 events; 5 events; not found).

Found and fixed during the run: the trial reached the courier at the adapter's own address,
while the test stack's workers use another one (`<KEY>_BASE_URL`); the trial now uses the
same (`AI_REPAIR_TRIAL_BASE_URL` for all adapters). And an HTTP client network failure
counted as a crash of the adapter; it is now "inconclusive", as the worker treats it.

## Seventh run: couriers added without a method or a permission (2026-12-01)

Same stack (`systest6`), with Phase 13. The AI service and the automatic update worked against
a local copy of the repository, so the new code was tried by the whole chain before it went
to GitHub. Two couriers were added the way a user now adds one: name, address (the demo
site's home page) and whatever login they have; no method, no permission.

| Courier | Given | The agent built | Recorded | Waiting request |
|---|---|---|---|---|
| Demo Freight | the API key "the courier sent us" | an adapter for the documented JSON API, with `X-Api-Key` | `api` (migration 0030) | IN_TRANSIT, 3 events |
| Demo Post | nothing | an adapter for the tracking page ("the API needs a key and none is stored") | `scrape` | IN_TRANSIT, 3 events |

`admin list-providers` showed `?` while they were built, then `api` and `scrape`. The trial
runs passed (3 and 5 events; 3 events and not found). The API key is in no commit and no log.
A website courier whose old `scraping_authorized` flag is false was looked up all the same,
and `admin set-scraping-authorized` no longer exists.

Found and fixed: the method was appended to the agent's summary, which is cut at 300
characters, so it followed half a sentence; it now has its own line in the commit message.

## Eighth run: the real Docker stack (2026-12-01)

The owner's Docker stack (built 27 November, database at migration 19) was brought up to date
with `make deploy`, exactly as the automatic update does. The database was backed up first.

- Migrations 20 to 31 applied without errors; all ten courier workers started; the four that
  need a login got their worker tokens. The six real couriers without shipments were removed
  (migration 0021, by design).
- **Found:** every AI-built demo courier failed with NETWORK_CONNECT. Their adapters default to
  the test stack's `127.0.0.1` address, which inside a container is the container itself.
  **Fixed** (`b1b8b81`): every generated worker service has `<KEY>_BASE_URL` (empty: the
  adapter's own address); the demo couriers point at `demo-site`; the demo site gets its
  optional test account and API key from `DEMO_SITE_SECURE_PASSWORD` / `DEMO_SITE_API_KEY`.
- After the fix, one lookup per courier through the public API: all eleven answered on the
  first attempt (dummy, demosite, demoexpress, demoparcel on the redesigned page, democargo,
  demopost, the three behind a login, the API courier demofreight; an unknown number gave
  NOT_FOUND).
- **Found:** `make check-ai` passed the demo site by name, which the agent refuses since the
  address rule was tightened (a private address only when written as an IP). **Fixed:** it
  passes the demo site's IP.
- The whole chain in Docker: a courier "Demo Trans" was added with only an address and an API
  key. The AI container (publishing switched on for this run) found the API, the trial run
  passed (3 and 5 events), it pushed `417065d` ("Tracked through its API"), and
  `make auto-update` pulled, checked and deployed it; the user's waiting lookup started by
  itself and completed (IN_TRANSIT, 3 events). GitHub's checks passed; the key is in no commit
  or log.
- The deploy failed three times on network errors (Docker Hub and the Rust download server
  could not be reached); the update loop tried again by itself and deployed on the fourth try.

## Not covered by these runs

- The Docker parts were run on the owner's stack only in the eighth run.
- No real courier website was scraped (that needs its owner's permission); the AI built and
  repaired adapters for the demo site.
- The automatic update deploys what it pulls; a commit made in the same checkout is already
  there and is deployed with `make deploy` by hand.

## Repeating it

Step by step, with the commands: [manual-test.md](manual-test.md). On the
demo site: `DEMO-OK-*`, `DEMO-TRANSIT-*` (work), `DEMO-OTP-*`, `DEMO-CAPTCHA-*` (a person
answers; the code is at `http://127.0.0.1:8090/inbox?number=...`), `DEMO-NEWLAYOUT-*` (the
redesigned page; read once an AI repair taught the adapter), `DEMO-SCRAMBLED-*` (unreadable by
any version). Demo Secure: `/secure/track?number=` behind `/secure/login`, with the account in
`DEMO_SITE_SECURE_EMAIL` and `DEMO_SITE_SECURE_PASSWORD` (without a password it answers 503).
