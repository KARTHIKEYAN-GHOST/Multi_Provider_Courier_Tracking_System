# Testing the whole system by hand

This runs the real Engine, the workers, the demo courier website, the
AI repair service (with Claude) and the automatic update from GitHub on this machine, on a
separate database (`courier_<name>`), queue prefix (`<name>.`) and ports, so the development
stack and its database are not touched. `infrastructure/test-stack/stack.sh` starts and stops
the processes; `infrastructure/test-stack/api.sh` has short commands for the checks. Every
step below was run on 2026-12-06 (live test of Review_1 part 3) unless it says otherwise.

| Address | What |
|---|---|
| http://127.0.0.1:18080 | the Engine's API (internal API on 18081) |
| http://127.0.0.1:18090 | the demo courier website (`/track`, `/inbox`, `/secure/login`) |

The couriers on `main` are demo couriers on this machine: `dummy` and `demosite` (written by
people), and two the AI built in earlier tests: `democargo` (broken and repaired in test 8)
and `demosecure` (the login test 7). The other demo couriers the AI built were removed on
2026-12-07 (migrations 0047 and 0050). The tests below add new couriers under new codes, so
nothing has to be reverted first.

**The AI's pull requests never go into `main`.** Each run uses a temporary branch,
`live-test`: the AI opens its pull requests into it, you merge them there, and the automatic
update deploys from it. Afterwards the branch is deleted and `main` is as before. (Merging the
test couriers into `main` is how `demonova` and `demoshield` got there on 2026-12-07.)

## Part A: before every test run

1. Nothing else may use the ports 18080, 18081 and 18090 (`ss -ltn | grep -E
   ':180(80|81|90)'` prints nothing). An earlier test stack: `TEST_STACK_NAME=<its name>
   infrastructure/test-stack/stack.sh stop`.
2. A temporary branch that is exactly GitHub's `main`, on GitHub too; the checkout stays on
   it during the run (the automatic update follows the branch the checkout is on). Paste the
   lines one by one; each is safe to run again:

   ```bash
   git stash push -m live-test-env -- .env.example      # your own .env.example, set aside (never shown)
   git switch main && git pull --ff-only
   git push --force origin origin/main:refs/heads/live-test   # GitHub's main, never your local main
   git fetch origin
   git switch -C live-test origin/live-test
   ref=$(git stash list --format='%gd %s' | awk '/live-test-env/ {print $1; exit}'); [ -z "$ref" ] || git stash pop "$ref"
   [ "$(git log -1 --format=%H)" = "$(git rev-parse origin/main)" ] && echo "OK: live-test is origin/main" || echo "STOP: live-test is not origin/main"
   ```

   The last line must say `OK`. `git pull --ff-only` refuses when your local `main` has
   commits GitHub's has not: then nothing was changed; ask before going on. The stash line
   says "No local changes to save" when `.env.example` is unchanged; the line that brings it
   back then does nothing. A `live-test` left from an earlier run is replaced by the push.
3. Once, in `.env`: `AI_REPAIR_MODEL_SUPPLIER=claude-code`, `CLAUDE_CODE_OAUTH_TOKEN`,
   `AI_REPAIR_GITHUB_REPO`, `AI_REPAIR_GITHUB_TOKEN`, `AUTO_UPDATE_AI_LOGIN` (`same-as-owner`
   when the token is your own account). `TAVILY_API_KEY` is optional (Phase 9): without it the
   site of a new courier is found through Wikidata, domains made from its name and the keyless
   search. No value may start with a space (the scripts skip such a line). A daily cap on the AI's tokens:
   `AI_TOKENS_PER_DAY`.
4. `make down` (stops the development stack, its AI service and its demo workers included;
   the data is kept), then `make up-deps` (PostgreSQL, RabbitMQ, Redis); `make setup-browser`
   once.
5. Do not run `make auto-update`, `make up` or the Docker AI service at the same time.
6. Use a new `TEST_STACK_NAME` for every run: a database of an earlier run may hold
   migrations that no longer exist. Another stack can run beside this one with
   `export TEST_STACK_PORT_OFFSET=100` (ports 18180, 18181, 18190; use 18190 in the
   courier addresses below).

## Part B: four terminals

In **every** terminal, T4 included (without it, T4's commands use the stack named `manual`),
first. Paste only the command lines, not the explanations around them:

```bash
cd ~/courier-tracking-system
export TEST_STACK_NAME=manual3
export CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0   # the Engine is built with little memory
```

| Terminal | Command | What you see |
|---|---|---|
| T1 | `infrastructure/test-stack/stack.sh start` then `infrastructure/test-stack/stack.sh users` | site, Engine and every courier's worker "is up"; "user created" (an admin of the organization "Manual Traders") and "admin created" (a platform admin) |
| T2 | `AI_REPAIR_PUSH_BRANCH=live-test AI_REPAIR_MAPPING_CHECK_S=120 infrastructure/test-stack/stack.sh ai` (one line; add `TEST_STACK_AI_DRY_RUN=true` for a run without push or pull request) | `repair_service_started … supplier=claude-code`, then the agent's steps |
| T3 | `AUTO_UPDATE_BRANCH=live-test infrastructure/test-stack/stack.sh follow` (one line) | "following 'live-test' on GitHub", then pull, check and deploy (built from the checkout: CI publishes images for main only) |
| T4 | `. infrastructure/test-stack/api.sh`, then `export COURIER_URL=http://127.0.0.1:18080 COURIER_API_KEY=$(cat infrastructure/test-stack/run/$TEST_STACK_NAME/user.key)` | nothing: it loads the test commands, and points `./courier` at this stack as the user (without the export it talks to the development stack on 8080) |
| T5 | the same with `admin.key` | the platform admin (the service's staff): answers what only the staff may (`./courier answer <request id>`), and reads the demo portal's password and pretend phone (`portal_password`, `portal_inbox`) |

`stack.sh status` lists the processes and the couriers (all `live`). Then paste into T4 once:

```bash
id_of() { grep -m1 '"id"' | cut -d'"' -f4; }
admin() { infrastructure/test-stack/stack.sh admin "$@"; }
tdb() { PGPASSWORD=$_TS_PW psql -v ON_ERROR_STOP=1 "$DB" "$@"; }   # the test database, with its password
store_login() {  # store_login CODE right|wrong: the organization's login, encrypted, never shown
  python3 -I -c '
import json, sys
pw = [l.split("=", 1)[1].strip() for l in open(sys.argv[1]) if l.startswith("SECURE_PW=")][0]
if sys.argv[2] == "wrong": pw += "-old"
sys.stdout.write(json.dumps({"login": {"email": "ops@demo-secure.example", "password": pw}}))' "$_TS_RUN/secrets" "$2" \
  | _ts_curl -s -o /dev/null -w "store the $2 login for $1: HTTP %{http_code}\n" -X PUT "$E/providers/$1/login" \
      -H 'Content-Type: application/json' --data-binary @-
}
```

Paste an SQL block whole, with its last line `SQL`.

## Part C: the tests (in T4)

### 1. Lookups; the Engine keeps the raw answer and the formatted events

```bash
A=$(track dummy DUMMY-OK-1 | id_of)
B=$(track demosite DEMO-TRANSIT-1 | id_of)
C=$(track demosite DEMO-NOPE-1 | id_of)
sleep 10; show $A; show $B; show $C
stored DEMO-TRANSIT-1
events $B | head -20
```

Expected: A and B `COMPLETED | SUCCESS` (DELIVERED, IN_TRANSIT), C `NOT_FOUND`; `stored` shows
raw answers 1 and events 3, the events (Booked → CREATED, …) and the raw HTML; `events` shows
each place split into city and country.

### 2. A person answers a one-time code and a CAPTCHA

```bash
O=$(track demosite DEMO-OTP-1 | id_of)
K=$(track demosite DEMO-CAPTCHA-1 | id_of)
sleep 8; show $O; show $K                          # WAITING_FOR_OTP / WAITING_FOR_CAPTCHA
challenges                                         # both, each with its id; the CAPTCHA has a picture
picture <captcha id>                               # saves the picture under run/; open it
answer <otp id> <code>
answer <captcha id> <5 digits>
```

There is no web page any more: the challenges are answered through the API. The code is at
http://127.0.0.1:18090/inbox?number=DEMO-OTP-1 (the courier's pretend phone); the CAPTCHA's 5
digits are in its picture. Each answer says `HTTP 202`; `show $O; show $K` are `COMPLETED`.

The same with the `courier` tool, as a user does it (2026-12-09), each in one command:

```bash
courier track demosite DEMO-CAPTCHA-2   # shows the picture and asks "Answer:"; then prints the history
courier track demosite DEMO-OTP-2       # asks "Answer:"; the code is at /inbox?number=DEMO-OTP-2
courier track dummy DUMMY-LOGIN-2       # asks username (visible) and password (hidden); try a wrong one
                                        # first: the new challenge is asked at once, then the result
```

Nothing tells you to run another command; a wrong picture answer brings a new picture in the
same command, to you, up to three wrong answers at one courier within an hour (then the staff
answer: T5). The picture is drawn as wide as it is when the terminal has room, and saved too
("Hard to read? Open the picture: challenge-....png"). A one-time code is yours to type even when the lookup uses the service's own
account (2026-12-09), up to the job's own challenge limit; after 3 wrong codes by you, or 10 by
everyone, at one courier within an hour, the next codes there go to the staff (2026-12-10); a sign-in on the service's own account (no organization's) is the
staff's ("Demo Portal asks the service's staff to sign in; the lookup goes on by itself once
they do."): `courier track` says so once and keeps waiting; answer it from another
terminal as the platform admin, `courier answer <request id>` (a platform admin reads and
answers every request, and the start of its id is enough).

### 3. A person signs in for a lookup

```bash
G=$(track dummy DUMMY-LOGIN-1 | id_of); sleep 6; show $G   # waiting
challenges                                                  # a "login" challenge: username, password
answer <id> username=demo password=wrong                    # HTTP 202; then a new challenge asks again
challenges
answer <new id> username=demo password=demo-pass
```

The lookup shows `WAITING_FOR_OTP`: a sign-in waits in the same state as a one-time code
(anything a person types). After the right password `show $G` is `COMPLETED`. The courier
ending a session:

```bash
R=$(track dummy DUMMY-RELOGIN-1 | id_of); sleep 6; show $R
challenges                                                  # a "relogin" challenge
answer <id> username=demo password=demo-pass
```

`show $R` is `COMPLETED`.

### 4. An unknown status: the AI proposes a meaning, an admin decides

```bash
Q=$(track dummy DUMMY-ODD-1 | id_of); sleep 6; show $Q   # CREATED
stored DUMMY-ODD-1                                       # PKG_HELD_AT_CUSTOMS → UNKNOWN
```

Within about two minutes T2 shows `mappings_proposed`. Then:

```bash
admin list-mapping-proposals                    # "PKG_HELD_AT_CUSTOMS" -> EXCEPTION, with the AI's reason
admin accept-mapping-proposal <proposal id>     # or reject-mapping-proposal
show $Q; stored DUMMY-ODD-1                     # EXCEPTION; the stored event changed too
sql "SELECT input_tokens, output_tokens, recorded_at FROM ai_usage"
```

### 5. A courier added by its name: the system finds its site and proves it (Phase 9)

Nobody approves a site any more. The repair service sends up to five candidates; the Engine
checks each from its address alone and chooses the first that passes; the build proves it.
Written 2026-12-08, not yet run live.

```bash
admin add-provider --name "Example Transport"
sleep 60; courier candidates exampletransport   # the chosen site (by auto, not proven yet), the
                                                # other candidates, and why others were dropped
```

Nothing is built until a request with a number waits (the number proves the site), so this
step builds nothing for a real courier. To stop it, as an override: `courier reject
exampletransport` (the next candidate is chosen, or the search starts again).

How a site is chosen (the Engine's rules, from the address only):

1. No IP address and no look-alike (punycode, `xn--`) name.
2. Not a public suffix, shared hosting, a paste site or a file host.
3. The courier's name is in the domain: its name run together, or every distinctive word of
   it ("Azeem Transport" is not `besttransport.com`).
4. Not within two edits of another live courier's domain (`skyklng.co` beside `skyking.co`).
5. Then the proof, by the build: a made-up number of the same shape is asked first and last
   and must be "not found", and the requester's own number must give events. A failed proof
   moves to the next candidate without counting a try (the failed site is only left out for
   that round, never rejected for good); none left: the courier tries again by itself after 1,
   3 and 7 days, except when the AI found no tracking on every candidate of the round: then
   the courier has no online tracking (looked at again later). A requester's login reaches the
   site only once a lookup of a requester's own number proved it, and only on a site that an
   independent source (Wikidata or a search) names too: one found only by guessing its domain
   waits for a platform admin's `courier approve`; the strong checks (exactly the name or Wikidata's own website, the name on
   its page, a form, no bot wall) are only a hint, as whoever runs a site can fake them. A link
   a requester gives is only a hint too: the site is still searched for, and the link only
   puts first a found candidate of its domain that Wikidata or the exact name also points to.

### 5b. A user names a courier and gives what it gave them (Phase 3)

The same intake the `courier` tool uses: a name in any spelling, the number, and extras.

```bash
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_name":"Demo  SITE","tracking_number":"DEMO-OK-7"}' | _ts_json   # demosite, any spelling
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_name":"Demosiet","tracking_number":"DEMO-OK-7"}' | _ts_json     # 409 did_you_mean: demosite
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_code":"dummy","tracking_number":"sk-live-0123456789abcdef"}' | _ts_json  # 422: a key, not a number
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_code":"dummy","tracking_number":"dummy-ok-7 (LR)"}' | _ts_json   # 201: DUMMY-OK-7, number_type LR
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_code":"dummy","tracking_number":"AB\u202e12"}' | _ts_json        # 422: names the rule, not the value
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_name":"Pigeon Post","tracking_number":"PP123456"}' | _ts_json
# 409 unknown_courier: "No courier named Pigeon Post is known yet. Add it as a new courier?"
# The API starts nothing without new_courier; the courier tool sends it by itself (2026-12-10:
# no y/N question; it says "Pigeon Post is a new courier: the system finds its website ..."):
_ts_curl -s -X POST "$E/tracking-requests" -H 'Content-Type: application/json' \
  -d '{"provider_name":"Pigeon Post","tracking_number":"PP123456","new_courier":true,
       "extras":{"api_key":"demo-key-1","link":"https://pigeon.example/track?t=SECRET"}}' | _ts_json
# stage looking_up, secrets_held ["api_key","link_full"]; nothing of the values anywhere.
# pigeon.example does not carry the name "Pigeon Post": the checks drop the link and the
# site is searched for by the name (Phase 9); the key stays held:
sql "SELECT discovery, site_approved_by FROM providers WHERE code = 'pigeonpost'"   # searching |
sql "SELECT origin, held_at IS NOT NULL FROM provider_credentials WHERE provider_id = (SELECT id FROM providers WHERE code = 'pigeonpost')"
_ts_curl -s "$E/tracking-requests?scope=organization" | _ts_json   # the admin of the organization: every member's, with requested_by
```

The search for the made-up "Pigeon Post" finds no site carrying its name; the courier fails
for now and would try again by itself after a day (the test stack is thrown away first).

A name nearly like a known courier's ("Demo Sitte", "Dumy Couer") answers 409 `did_you_mean`
with the couriers it may be, live ones first, each with its `status`; a courier that failed or
has no online tracking is offered only on its exact name. Sending the pick back with the typed
name (`provider_code` and `provider_name`) remembers that spelling for your organization: the
next time anyone of it types it, it is that courier, without asking. The `courier` tool does
this for you (`courier track "Demo Sitte" DEMO-OK-7`, pick 1).

The user's stage is plain (`looking_up`, `first_result`, `tracked`, `not_available` ...);
only a platform admin also gets `detail_stage` (`searching_site`, `building`,
`waiting_review` ...).

There is no daily limit on new couriers any more; the optional AI token caps bound the cost.

### 6. A courier without an adapter: the agent builds it

Add the courier **before** tracking it: tracking a code the system does not know adds that
courier by itself and searches the web for its site (as in test 5), which finds nothing for a
made-up name.

```bash
tdb <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized, permission_recorded_at)
VALUES (gen_random_uuid(), 'demorapid', 'Demo Rapid', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'building', 'http://127.0.0.1:18090/track?number=DEMO-OK-1', '{127.0.0.1}',
  'Website on this machine (port 18090). GET /track?number=<number> returns an HTML page with the scans in a table. Test numbers: DEMO-OK-1 (delivered), DEMO-TRANSIT-1 (in transit), DEMO-NOPE-1 (not found).',
  true, now());
SQL
X=$(track demorapid DEMO-TRANSIT-2 | id_of)
show $X      # "Looking up your parcel at Demo Rapid." (users never see backend steps; about 3-4 minutes later the first result)
sleep 30; tasks   # new_provider | demorapid | running
```

The address of a courier on this machine can only be set in the database: the API and
`admin add-provider` refuse local addresses on purpose. A site set this way (its
`site_approved_by` stays empty), or one a platform admin approved, needs no proof: the build
tries no made-up number, and the trial's result for the waiting user's number is shown to the
user at once, before the pull request is merged. A site a search found (test 5) is still proved
first, and an address an organization typed in itself gets no result before the merge.

1. In T2 the agent explores the site, writes the adapter, its tests and a fixture, runs them
   in the sandbox and tries the adapter on the numbers (`trial_run … ok=True`, about 3–4
   minutes). Right after a passing trial T2 logs `first_result_sent`, and `show $X` turns
   `first_result` with the 3 events of DEMO-TRANSIT-2 ("First result; it is checked again by
   itself."). Then the agent opens a pull request; `tasks` shows `published` and the commit.
   The agent works from the branch on GitHub (`live-test`, set by `AI_REPAIR_PUSH_BRANCH`),
   not from this checkout.
2. Review and merge the pull request on GitHub: its base is `live-test`, never `main`.
3. T3: "new on GitHub", "checking: make check-update" (about 4 minutes), "deploying", "done:
   this device runs …".
4. `show $X` turns `COMPLETED` by itself; `stored DEMO-TRANSIT-2` shows the raw page and the
   events.

With `TEST_STACK_AI_DRY_RUN=true` the agent stops after step 1 (T2: `dry_run_not_pushed`;
`tasks`: `dry run`), and the first result is shown all the same. A dry run is no failed try:
the courier stays `building`, nothing is built again by itself and the user is not told that
a try did not work. To build it again (after turning the dry run off, say):
`admin retry-provider --code demorapid`.

### 6b. A new courier behind a login and a code (2026-12-09)

The courier's tracking sits behind an e-mail and password sign-in and then a one-time code
texted to the account's phone. Nobody stored a login: the build asks the requester for it, as
it asks for a tracking number, and then for the code. The demo site's portal
(`/portal/login` → `/portal/otp` → `/portal/track`) is that courier; its account is
`ops@demo-portal.example`, its password (`PORTAL_PW`) and its pretend phone's key
(`PORTAL_INBOX`) are made for this stack in `run/<name>/secrets`. Test numbers: PORTAL-OK-1
(delivered), PORTAL-TRANSIT-1 (in transit), PORTAL-NOPE-1 (not found).

```bash
tdb <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized,
  permission_recorded_at, site_approved_by, added_by_organization)
VALUES (gen_random_uuid(), 'demoportal', 'Demo Portal', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'building', 'http://127.0.0.1:18090/portal/track', '{127.0.0.1}',
  'Courier website on this machine (port 18090). Its tracking page GET /portal/track?number=<number> is shown only to a signed-in account.',
  true, now(), 'admin', (SELECT id FROM organizations WHERE name = 'Manual Traders'));
SQL
courier track demoportal PORTAL-OK-1      # one command: everything below is asked in it
```

Keep a fifth terminal open in the same folder with `. infrastructure/test-stack/api.sh`
(and `export TEST_STACK_NAME=...` as in every terminal): T4 is busy with `courier track`, and
the passwords and codes are read in T5.

1. The agent finds the sign-in and stops. `courier track` says `Demo Portal needs your login
   (email or username, password). The lookup starts by itself once it is given.` and asks for
   it right there: `Username / email:` (typed visibly) and `Password (hidden):`. `portal_password`
   in T5 prints this stack's demo password to paste. "Stored encrypted."; the build starts again
   by itself (T2: a new task), signs in with the placeholders and meets the code step.
   `courier track` keeps waiting; a line every minute says it is still working.
2. The build asks for the code: `courier track` says `Demo Portal asks for a one-time code sent
   to you.`, shows the question with the warning that the AI wrote it, and asks `Answer:`.
   Read the code on the portal's pretend phone (`portal_inbox` in T5, the newest first) and
   type the 6 digits.
3. The agent goes on with `{{answer.code}}` (it never sees the code), writes the adapter, and
   the trial signs in again: a new code is texted, and `courier track` asks once more (T2:
   `trial_asked_a_person`). Answer it the same way. The first result is printed by itself:
   `first_result` with the five scans, the status said as provisional until the new adapter's
   mappings are in (`Status: delivered (provisional: Demo Portal says "delivered"; ...)`), and
   the history. Nothing else is to be run. Merge the pull request as in test 6.
4. Ctrl+C while it waits stops only the waiting; `courier show <id>` shows where it stands and
   `courier answer <id>` / `courier login-for <id>` (its `Next` line) answer from another
   terminal, then wait for the result the same way.
5. Nowhere in plain text: `git show <commit> | grep -c "$(portal_password)"` gives 0; the
   codes are not in T2's log, the agent's prompts, the commit or the database (`tdb -c
   "SELECT count(*) FROM human_interventions WHERE prompt LIKE '%<code>%'"` gives 0; the
   answer column is encrypted and wiped once the build took it).

A picture check during a build, with a courier anyone may track after a CAPTCHA (no login):

```bash
tdb <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized,
  permission_recorded_at, site_approved_by, added_by_organization)
VALUES (gen_random_uuid(), 'demoportalpic', 'Demo Portal Check', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'building', 'http://127.0.0.1:18090/portal/track', '{127.0.0.1}',
  'Courier website on this machine (port 18090). GET /portal/track?number=<number> asks for the digits of a picture first.',
  true, now(), 'admin', (SELECT id FROM organizations WHERE name = 'Manual Traders'));
SQL
courier track demoportalpic PORTAL-CAPTCHA-1
```

`courier track` says `Demo Portal Check asks for a picture check.`, shows the picture (in the
terminal, or saved and opened) and asks for the 5 digits right there. The trial asks once more
with its own picture, also in the same command; a wrong answer brings a new picture, asked
too. Then the result is printed. Covered automatically by
`courier-ai-repair/tests/test_first_build_behind_login.py` (the AI service with a scripted
model against the real portal) and `courier-engine/tests/first_build_asks_the_requester.rs`
(the Engine's API: the pause, the questions to the requester, another organization refused).

### 6c. Kinds of number, and the full history behind a mobile number and a code (2026-12-10)

Delhivery tracks an LRN apart from an AWB, and shows its full history only after the mobile
number given at booking and a code then texted to it. Demo Freight does the same on this
machine: `/freight/track?number=&kind=awb|lrn` (FR-AWB-n is known only as an AWB, FR-LRN-n only
as an LRN; asked as the other kind it says "Please enter a valid waybill number"), two scans
for anyone, and the full history (five scans) after the mobile number `9000000001` and the code
sent to it (its pretend phone: http://127.0.0.1:18090/freight/inbox?mobile=9000000001; no code
exists before the number is sent).

```bash
tdb <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized,
  permission_recorded_at, site_approved_by, added_by_organization)
VALUES (gen_random_uuid(), 'demofreight', 'Demo Freight', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'building', 'http://127.0.0.1:18090/freight/track', '{127.0.0.1}',
  'Courier website on this machine (port 18090). Its tracking page is /freight/track.',
  true, now(), 'admin', (SELECT id FROM organizations WHERE name = 'Manual Traders'));
SQL
./courier track demofreight FR-LRN-1   # no kind: most users do not know it
```

1. The build finds the kind selector, tries the number under each kind and finds it as an LRN;
   the first result has the two scans. A user who knows the kind may give it
   (`"FR-LRN-1 (LRN)"`, `LRN FR-LRN-1`, `AWB ...`): that kind is tried first.
2. While it explores, the agent may ask you for the mobile number, alone ("Mobile number given
   at booking (optional: press Enter to skip)"): type `9000000001`. Only then is a code sent;
   the next question asks for it: read it on the pretend phone.
3. After the merge (test 6), `./courier track demofreight FR-LRN-2`: the basic result (two
   scans) is printed first, without a question. Then: "Demo Freight shows more details (the
   full history) after the mobile number given at booking and a code it sends to it. Get them
   now? [y/N]". `y`: the mobile number is asked alone; the code only after the courier sent it
   (read it on the pretend phone); then the full history (five scans). Enter at the mobile
   number skips. `N`: "Later, if you like: courier details <id>", which does the same later.
   A courier that shows everything to anyone asks nothing more; the automatic re-checks never
   ask, and never take away the scans the details brought.
4. `./courier track demofreight FR-AWB-3`: the other kind, also without saying so. Had the
   courier said it does not know a number, `./courier show` says how to send it with its kind
   (optional), and sending it again with the kind looks it up again.

### 7. A courier that needs a login

The build may use only the platform's login or that of the organization that added the
courier (bug fixes 6a), so the row names the organization. Run live on 2026-12-07.

```bash
tdb <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized,
  permission_recorded_at, requires_credential, build_failure, added_by_organization)
VALUES (gen_random_uuid(), 'demoguard', 'Demo Guard Logistics', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'failed', 'http://127.0.0.1:18090/secure/track?number=DEMO-OK-1', '{127.0.0.1}',
  'Courier website on this machine (port 18090). GET /secure/track?number=<number> redirects to /secure/login when not signed in; the form posts email, password and a hidden one-time form_token and answers with a session cookie. Scans newest first, India Standard Time. Test numbers: DEMO-OK-1, DEMO-TRANSIT-1, DEMO-NOPE-1. Use the stored login.',
  true, now(), true, 'waiting for its login',
  (SELECT id FROM organizations WHERE name = 'Manual Traders'));
SQL
store_login demoguard right                 # HTTP 204
admin retry-provider --code demoguard
Y=$(track demoguard DEMO-TRANSIT-3 | id_of)
show $Y                                      # building
```

The courier goes in as `failed` so that its login is stored before the agent starts. The agent
signs in through placeholders and never sees the password; its trial fails an adapter that
never sends the stored login (T2: "the adapter never sent it"), so it cannot settle for a
public page. Merge its pull request as in test
6: `show $Y` turns `COMPLETED`. Without a login the build may use, the task fails at once
("needs a login, and none this build may use is stored") and the courier waits for one:
storing it starts the build again.

Right and wrong passwords, with `demosecure` (already on `main`):

```bash
secure_login right; S1=$(track demosecure DEMO-OK-1 | id_of); sleep 10; show $S1   # COMPLETED
secure_login wrong; W=$(track demosecure DEMO-OK-4 | id_of); sleep 10; show $W     # FAILED | AUTH_INVALID
track demosecure DEMO-OK-6                     # 409 login_refused: a refused login is not tried again
tasks | grep demosecure                        # no repair: a wrong password is no broken adapter
secure_login right; R2=$(track demosecure DEMO-OK-5 | id_of); sleep 10; show $R2   # COMPLETED
```

The demo account's password is `SECURE_PW` in `infrastructure/test-stack/run/<name>/secrets`;
`git show <commit> | grep -c '<password>'` gives 0.

Phase 6: a request for a courier that needs a login nobody in the user's scope gave is kept.
With `demosecure` and no login of the user's organization (nor the platform's):

```bash
track demosecure DEMO-OK-7                     # 409 needs_login, "request_id", "kinds", "next"
list | grep demosecure                         # the request is there, stage needs_login
courier login-for <request id>                 # asks only the kinds named, hidden; "Stored encrypted.",
                                               # then waits and prints the result (the organization's own login)
```

A build that finds the courier answers only with a login pauses (`needs_login`, the kinds the
agent named) instead of spending its tries; `courier login-for` from the adding organization
resumes it, another organization's never does. After 7 days without a login it fails with
"nobody gave one within 7 days" and the held secrets are deleted.

### 8. An adapter breaks; the agent repairs it

`democargo` reads only the original table; `DEMO-NEWLAYOUT-*` pages are redesigned.

```bash
N1=$(track democargo DEMO-NEWLAYOUT-1 | id_of)
N2=$(track democargo DEMO-NEWLAYOUT-2 | id_of)
N3=$(track democargo DEMO-NEWLAYOUT-3 | id_of)
sleep 15; show $N1        # FAILED | SCHEMA_DRIFT
tasks                     # repair | democargo: opens by itself after the third shipment
N4=$(track democargo DEMO-OK-5 | id_of); sleep 5; show $N4   # waits: the courier is paused
```

The agent fixes the parser and opens a pull request into `live-test`; merge it there, and T3
deploys it. Then, without doing anything more:

```bash
show $N1; show $N2; show $N3; show $N4    # COMPLETED: the failed lookups ran again by themselves
sql "SELECT adapter_key, status, verification FROM repair_tasks WHERE kind = 'repair'"   # passed
sql "SELECT kind, details FROM alerts WHERE kind LIKE 'adapter%'"   # adapter_failing, adapter_repaired
```

`passed` means the new version read a failed shipment after the merge, not merely that the
pull request was merged. `adapter_repaired` names the version that was broken.
`DEMO-SCRAMBLED-*` pages stay unreadable to every version.

### 9. Who may do what; webhooks

```bash
admin create-user --email plain@manual.example --organization "Manual Traders"   # prints a key
P=ctk_...   # the printed key (fine for a test; never put a real key on a command line)
curl -s -o /dev/null -w 'webhook: %{http_code}\n' -X PUT -H "Authorization: Bearer $P" \
  -H 'Content-Type: application/json' -d '{"url":"https://example.com/x"}' "$E/webhook"
curl -s -o /dev/null -w 'login: %{http_code}\n' -X PUT -H "Authorization: Bearer $P" \
  -H 'Content-Type: application/json' -d '{"login":{"email":"a@b.example","password":"not-a-real-one"}}' \
  "$E/providers/demosecure/login"
```

(Each address gets its own body: one carrying the other's fields is refused with 422 before
anyone is asked who sends it.)

Both 403: only an organization's admin may. The webhook's address is fenced:

```bash
for u in http://example.com/h https://127.0.0.1/h https://localhost/h https://example.com:22/h; do
  printf '%s -> ' $u; _ts_curl -s -o /dev/null -w '%{http_code}\n' -X PUT "$E/webhook" \
    -H 'Content-Type: application/json' -d "{\"url\":\"$u\"}"; done
```

All 422 (not https, an IP address, not a public name, another port). Nothing is sent.

### 10. A courier with no online tracking; an update by hand (Phase 7)

```bash
admin no-tracking --code demosecure --reason "manual test"          # 409 if it has an adapter
courier track "Phone Only Carriers" "PO 77"                           # "No courier named ... is known yet." Add it? y
admin no-tracking --code phoneonlycarriers                           # prints the re-check day
courier show <id>                                                    # stage no_online_tracking
courier update <id> "Reached Chennai hub (phoned)" --status in_transit --place Chennai
courier show <id>                                                    # the update, "(manual, ...)"
courier retry phoneonlycarriers --yes                                # "checking again ..."
```

The first is refused for a courier with an adapter. The request for the new courier is kept and
says the courier has no online tracking, with the `courier update` command; the update shows in
its history marked as manual and becomes its status. Another organization's user tracking the
same number sees neither. If the organization has a webhook, it receives `courier.no_online_tracking`
with its request id, and the platform's webhook the same with no ids.

### Final check

- On GitHub the agent's pull requests hold only commits starting with `AI:`; their checks pass.
- `tasks` lists demorapid, demoguard and the democargo repair as `published`; the repair's
  verification is `passed`.

## Part D: stop

1. Ctrl+C in T2 and T3.
2. `infrastructure/test-stack/stack.sh stop` (the database `courier_<name>` is kept).
3. The development stack again: `make up` (and `make up-ai`).
4. Remove the temporary branch, and with it everything the agent added:

   ```bash
   git switch main
   git branch -D live-test && git push origin --delete live-test
   ```

   Branches the agent left on GitHub (`ai-repair/...`, e.g. a pull request you closed) can be
   deleted on the repository's Branches page. Never merge `live-test` or an `ai-repair/...`
   branch into `main`.

When something goes wrong: `tasks` says why a task failed, the automatic update's check log is
`.git/courier-auto-update-check.log`, and every process logs to
`infrastructure/test-stack/logs/<name>/`.

## Real couriers

For a real courier (a public site, not 127.0.0.1 or `demo-site`) the repository is public, so
the agent must name every person's name, address and phone it saw in the courier's answers
(`hide_personal`); each is replaced by an invented value (`Person Name`, `1 Example Street`,
`9000000000`) in every fixture, in the strings of its code and tests, and in its summary, before
it may finish. A detail the agent does not name stays, and it is public as soon as the branch is
pushed, before anyone merges (deleting the branch does not remove it: GitHub keeps the pull
request's commits). So build a real courier only with your own shipments, whose details you may
publish, and with the permission to read its site recorded.

After a pull request is merged and recorded, the service deletes its branch on GitHub. When only
one adapter changed since the last deploy, the automatic update checks only that adapter
(`.git/courier-auto-update-check.log` says "its checks only").
