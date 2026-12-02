# Testing the whole system by hand

This runs the real Engine, the workers, the demo courier website, the human interface, the
AI repair service (with Claude) and the automatic update from GitHub on this machine, on a
separate database (`courier_manual`), queue prefix (`manual.`) and ports, so the development
stack and its database are not touched. `infrastructure/test-stack/stack.sh` starts and stops
the processes; `infrastructure/test-stack/api.sh` has short commands for the checks.

| Address | What |
|---|---|
| http://127.0.0.1:18080 | the Engine's API (internal API on 18081) |
| http://127.0.0.1:18090 | the demo courier website (`/track`, `/inbox`, `/secure/login`) |
| http://127.0.0.1:18088 | the human interface (one-time codes, CAPTCHAs) |

Only the test couriers ship with the system: `dummy` and `demosite`. Every other courier is
added before it has an adapter and the agent writes it.

## 0. Once

1. In `.env`: `AI_REPAIR_MODEL_SUPPLIER=claude-code`, `CLAUDE_CODE_OAUTH_TOKEN`,
   `AI_REPAIR_GITHUB_REPO`, `AI_REPAIR_GITHUB_TOKEN`. No value may start with a space (the
   scripts skip such a line).
2. `make up-deps` (PostgreSQL, RabbitMQ, Redis) and `make setup`.
3. Do not run `make auto-update` or the Docker AI service at the same time.
4. Another stack (another `TEST_STACK_NAME`) can run at the same time with
   `export TEST_STACK_PORT_OFFSET=100` in every terminal: its ports become 18180, 18181,
   18188 and 18190 (use 18190 in the courier addresses below).
5. A database of an earlier manual run that applied migrations which no longer exist
   (for example 0022/0023 of an AI-built Demo Express and Demo Secure that were removed
   again) cannot be migrated any more. Use a new name in
   every terminal, for example `export TEST_STACK_NAME=manual2` (database `courier_manual2`).

All commands run in the repository folder.

## 1. Four terminals

| Terminal | Command | What you watch |
|---|---|---|
| T1 | `infrastructure/test-stack/stack.sh start` then `infrastructure/test-stack/stack.sh users` | demo site, Engine, workers and human interface start; a user (organization "Manual Traders") and an admin are created, their keys in `infrastructure/test-stack/run/<name>/` |
| T2 | `infrastructure/test-stack/stack.sh ai` | the agent working (Ctrl+C stops it) |
| T3 | `infrastructure/test-stack/stack.sh follow` | pull, check and deploy from GitHub; silent until something new arrives |
| T4 | `. infrastructure/test-stack/api.sh` | the test commands below |

`stack.sh status` shows what runs and the couriers; logs are in `infrastructure/test-stack/logs/<name>/`.

## 2. An adapter exists and returns data

```bash
track dummy DUMMY-OK-1            # note the "id" in the answer
track demosite DEMO-TRANSIT-1
track demosite DEMO-NOPE-1        # a number the courier does not know
show <id>                         # COMPLETED / SUCCESS (NOT_FOUND for DEMO-NOPE-1)
stored DEMO-TRANSIT-1             # raw answers 1, events 3, then the events and the raw HTML
events <id>                       # the formatted events through the API
```

Replace `<id>` by the id itself (without the angle brackets).

## 3. A person answers a one-time code and a CAPTCHA

```bash
track demosite DEMO-OTP-1
track demosite DEMO-CAPTCHA-1
show <id>                                         # WAITING_FOR_OTP / WAITING_FOR_CAPTCHA
cat infrastructure/test-stack/run/manual/admin.key
```

Sign in at http://127.0.0.1:18088 with the admin key. The code is at
http://127.0.0.1:18090/inbox?number=DEMO-OTP-1 (the courier's pretend phone); the CAPTCHA's
digits are in its picture. Answer each once; `show <id>` turns COMPLETED.

## 4. A courier without an adapter: the agent builds it

```bash
psql "$DB" <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized, permission_recorded_at)
VALUES (gen_random_uuid(), 'demoexpress', 'Demo Express', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'building', 'http://127.0.0.1:18090/track?number=DEMO-OK-1', '{127.0.0.1}',
  'Website on this machine (port 18090). GET /track?number=<number> returns an HTML page with the scans in a table. Test numbers: DEMO-OK-1 (delivered), DEMO-TRANSIT-1 (in transit), DEMO-NOPE-1 (not found).',
  true, now());
SQL
track demoexpress DEMO-TRANSIT-1  # accepted; provider_status "building": it waits
tasks                             # a new_provider task opens by itself
```

The address of a courier on this machine can only be set in the database: the API and
`admin add-provider` refuse local addresses on purpose.

In T2 the agent opens the site, writes the adapter, its tests and fixtures, runs them in the
sandbox, pushes a branch and opens a pull request (about 5 minutes); `tasks` shows
`published`, the commit and the pull request. Review and merge it on GitHub. In T3 the
automatic update pulls it (only merged pull requests), runs the checks, migrates and starts
the new worker. `show <id>` then turns COMPLETED by itself, and `stored DEMO-TRANSIT-1` shows
the raw answer and the events.

## 5. A courier that needs a login

```bash
psql "$DB" <<'SQL'
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
  max_attempts, retry_base_ms, retry_max_ms, status, tracking_url, hosts, notes, scraping_authorized,
  permission_recorded_at, requires_credential, build_failure)
VALUES (gen_random_uuid(), 'demosecure', 'Demo Secure Logistics', 'scrape', 20000, 900000, 30000, 3, 5000, 300000,
  'failed', 'http://127.0.0.1:18090/secure/track?number=DEMO-OK-1', '{127.0.0.1}',
  'Courier website on this machine (port 18090). GET /secure/track?number=<number> redirects to /secure/login when not signed in; the form posts email, password and a hidden one-time form_token and answers with a session cookie. Scans newest first, India Standard Time. Test numbers: DEMO-OK-1, DEMO-TRANSIT-1, DEMO-NOPE-1. Use the stored login.',
  true, now(), true, 'waiting for its login');
SQL
secure_login right                # the organization's login, stored encrypted through the API: HTTP 204
infrastructure/test-stack/stack.sh admin retry-provider --code demosecure
track demosecure DEMO-TRANSIT-1   # waits
```

The courier is inserted as `failed` so that its login can be stored before the build starts:
the agent gets the login only when its task knows about it. The agent signs in through
placeholders and never sees the password. The same happens as in step 4; the request
completes with the organization's login. Then:

```bash
secure_login wrong; track demosecure DEMO-OK-2    # show <id>: FAILED, AUTH_INVALID (no retry, no repair)
track demosecure DEMO-OK-3                        # 409 login_refused: the refused login is not tried again
infrastructure/test-stack/stack.sh admin list-credentials   # the wrong one: REFUSED by the courier
tasks                                             # no repair task: a wrong password is not a broken adapter
secure_login right; track demosecure DEMO-OK-3    # COMPLETED
sql "SELECT action, actor_type, count(*) FROM audit_log WHERE action LIKE 'credential%' GROUP BY 1, 2"
```

If the login is already wrong while the agent builds the adapter, the agent reports it, and
the courier waits as `failed` ("the courier refused the stored login; store a new login ...")
without spending its tries; `secure_login right` starts the build again by itself.

The demo account's password is `SECURE_PW` in `infrastructure/test-stack/run/<name>/secrets`;
`git show <commit> | grep -c '<password>'` gives 0.

## 6. An adapter breaks: the agent repairs it

```bash
track demosite DEMO-NEWLAYOUT-1; track demosite DEMO-NEWLAYOUT-2; track demosite DEMO-NEWLAYOUT-3
show <id>                         # FAILED, SCHEMA_DRIFT
tasks                             # after the third shipment, a repair task opens by itself
```

The demo site is paused while it is repaired (its new lookups wait). The agent fixes the
adapter and pushes; T3 pulls and deploys it. Then:

```bash
refresh <id of DEMO-NEWLAYOUT-1>; track demosite DEMO-NEWLAYOUT-4
show <id>; stored DEMO-NEWLAYOUT-4   # COMPLETED, raw answer and events
```

Once the demo-site adapter has been repaired it reads that page; `DEMO-SCRAMBLED-*` pages
are unreadable to every version.

## 7. Finish

1. On GitHub the agent's commits start with `AI:`; their checks should pass.
2. Ctrl+C in T2 and T3, then `infrastructure/test-stack/stack.sh stop` (the database is kept).
3. To test the agent again, remove what it built (`git log --oneline --grep '^AI:'`, then
   `git revert` those commits, newest first, and push) and use a new `TEST_STACK_NAME`.

When something goes wrong: `tasks` says why a task failed, the automatic update's check log
is `.git/courier-auto-update-check.log`, and every process logs to `infrastructure/test-stack/logs/<name>/`.
