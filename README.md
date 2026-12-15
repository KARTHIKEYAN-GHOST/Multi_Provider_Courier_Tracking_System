# Deterministic Automation

A system that does tasks for people on web sites and services, the same way every time: a Rust Engine that owns the database and business logic, Python adapter workers that do the work, RabbitMQ between them, and an AI agent that builds and repairs couriers' adapters. Tracking parcels at couriers is one of its tasks, not the whole of it: [docs/general-tasks.md](docs/general-tasks.md) says how any other task is added and run. The AI building and repairing any task's adapter is the next phase.

## Architecture

In the owner's words:

> There are three separate parts: Engine, Adapter and Agent. The Engine connects with the DB,
> the adapters and the agent. The Engine takes the data from the DB and looks for the adapter.
> If the adapter is available, the data is given to it; a working adapter fetches the data from
> the courier site and sends it back to the Engine. If the adapter is not working, the problem is
> returned to the Engine, which sends the data and the problem to the agent; the agent analyses
> the problem and fixes the adapter, and the adapter is updated. If no adapter is found, the data
> is given to the agent, which creates a new adapter and adds it to the system.

The supporting pieces:

- **RabbitMQ** carries the jobs from the Engine to the adapters and their results back; each adapter's worker has an account of its own that reads only its own queue.
- **The HTTP API** is the only way in: there is no web application. A one-time code, a CAPTCHA or a sign-in that a courier asks for in the middle of a lookup is listed at `GET /v1/interventions` and answered with `POST /v1/interventions/{id}/response`; the same lookup then continues (a command-line client is planned).
- **The automatic update** follows GitHub and deploys an adapter fix or a new adapter once a person has merged the agent's pull request.

More in [docs/architecture.md](docs/architecture.md).

## Documents

- [docs/general-tasks.md](docs/general-tasks.md) — any task: how one is run, what a user is told when it cannot be done, how one is added
- [docs/install.md](docs/install.md) — installing a server (`./install.sh`) and how updates arrive
- [docs/courier-cli.md](docs/courier-cli.md) — the `courier` command-line tool: track a parcel by the courier's name, list requests, answer challenges, approve a courier's website
- [docs/architecture.md](docs/architecture.md) — system-wide architecture
- [docs/contracts.md](docs/contracts.md) — the messages between Engine and workers
- [docs/milestone-1.md](docs/milestone-1.md) — Milestone 1 plan and acceptance criteria
- [docs/phase-6.md](docs/phase-6.md) — credentials, the DHL and demo-site adapters, rate limiting (the DHL adapter has since been removed)
- [docs/phase-7.md](docs/phase-7.md) — automatic re-polling, status-mapping management, archiving and retention
- [docs/phase-8.md](docs/phase-8.md) — one-time codes and CAPTCHAs: sessions in Redis, the intervention workflow (its human interface has since been removed)
- [docs/phase-10.md](docs/phase-10.md) — The agent: the AI works in steps with a browser, an HTTP client and the adapter's files, with any chat model
- [docs/phase-9.md](docs/phase-9.md) — AI repair service: repairs a broken adapter or writes one for a new courier, checks it, and opens a pull request for it on GitHub
- [docs/phase-11.md](docs/phase-11.md) — organizations and the two roles (organization user, admin), testing with data put straight into the database, Claude as the agent's model
- [docs/phase-12.md](docs/phase-12.md) — couriers added by anyone before they have an adapter; the AI builds the adapter by itself, may log in with the stored login (placeholders), and the new adapter is deployed automatically; per-organization logins; a refused login, a wrong one-time code, a block or a rate limit is never sent to the AI
- [docs/safety.md](docs/safety.md) — fixes from the first review: the automatic update gates every AI commit and runs AI-written tests only in the sandbox (S1); the guard, the agent's network (redirect hops, DNS rebinding), the worker's fence and the sandbox's limits (S2); a kernel filter for the sandbox and the browser, and a seccomp profile for the AI container (S2b); one RabbitMQ account per worker, and the Engine accepts a result only from the job's own worker (S3); the AI opens pull requests instead of pushing to main, and this machine pulls only merged ones (S4); bug fixes B1–B5: "not delivered" is never read as delivered, a bad answer no longer stalls a worker, a courier no longer stays "building" once its pull request is closed, released migrations cannot change, and each worker has its own session-store account and key
- [docs/system-test.md](docs/system-test.md) — the whole system tested live with Claude: working adapters, a person answering a code and a CAPTCHA, an adapter repaired and a new one built, pushed, pulled and deployed by themselves
- [docs/manual-test.md](docs/manual-test.md) — testing the whole system by hand, step by step, on a separate stack (`infrastructure/test-stack/`)
- [docs/phase-13.md](docs/phase-13.md) — a new courier needs only what its users have: no method and no permission to give, the AI finds out how the courier answers

## Adapters that ship with the system

Only the two test couriers: **dummy** (no network; its tracking number picks a behaviour)
and **demosite** (the demo courier website in `workers/demo_site`, with one-time
codes, CAPTCHAs, a redesigned page and a courier behind a login). Every other courier is
added before it has an adapter, and the AI repair service writes the adapter, tests it,
opens a pull request for it; once a person merges it, the automatic update pulls and deploys
it (docs/phase-12.md, docs/safety.md S4).
The adapters written by hand earlier (DHL, Delhivery, Safexpress, ABT, Balaji Roadlines, The
Professional Couriers) were removed on 2026-11-30; migration 0021 removes their rows.

## Status

| Phase | State |
|---|---|
| 1 — Foundation (layout, Compose, contracts) | done |
| 2 — Engine foundation (migrations, API keys, endpoints, transactional dispatch) | done |
| 2.1 — Hardening (database integrity constraints, cross-language contract test, refresh rules) | done |
| 3 — RabbitMQ integration (outbox relay, event and dead-letter consumers, retry scheduler, reaper) | done |
| 4 — Adapter SDK and dummy adapter (worker runtime, concurrency, fault injection) | done |
| 5 — First end-to-end integration (containers, end-to-end suite) | done |
| 6 — Encrypted credentials and resolve API, DHL adapter, scraping adapter (demo site), provider rate limiting | done |
| 7 — Automatic re-polling, status-mapping management, archiving and retention | done |
| 8 — Redis sessions, OTP / CAPTCHA intervention workflow, minimal human interface (the interface since removed: the system is a server, answered through the API) | done |
| 9 — AI repair service: repairs a broken adapter or writes a new one, checks it in a sandbox, pushes it | done |
| 10 — The agent: browser, HTTP client and the adapter's files, with any chat model | done |
| 11 — Organizations and roles, Claude as the agent's model, automatic update from GitHub | done |
| 12 — Couriers added before they have an adapter; the AI builds it, logs in with the stored login, it is deployed by itself | done |
| 13 — A new courier needs only its name, address and login; the AI finds out how to track it | done |
| Review_1, part 1 — a courier added by its name only: its site is searched for and approved by a platform admin; an organization's admin asking for an unknown courier starts it ([docs/review1-phase1.md](docs/review1-phase1.md)) | done |
| Review_1, part 2 — people in the loop: logins and sessions answered in JSON, organizations answer their own challenges, webhooks, logins reused across lookups, the AI build asks a person ([docs/review1-phase2.md](docs/review1-phase2.md)) | done |
| Review_1, part 3 — repairs proven by canary lookups, every failure counted, AI token caps per day, ETA/origin/destination/weight, AI-proposed status mappings, browser adapters ([docs/review1-phase3.md](docs/review1-phase3.md)) | done |
| Bug fixes 2026-12-06 — found in the live test: no untried adapter proposed, a build without a usable login waits for one, invented details in real couriers' fixtures, AI branches deleted after merge, adapter-only checks after merge ([docs/bug-fixes-2026-12-06.md](docs/bug-fixes-2026-12-06.md)) | done |
| Phase 6 (2026-12-08) — any method, any organization: a request for a courier that needs a login is kept and starts once `courier login-for` gives it; each organization's login stays its own and is verified by its first lookup; a build pauses for a login or a host outside the domain (`courier approve-host`, read-only or api); the trial proves whether a login is needed and that a user's number gives data; an admin's tracking-address query is stored encrypted (migrations 0054, 0055); timeouts, moved addresses, ended sign-ins and lost workers count toward repairs ([docs/courier-cli.md](docs/courier-cli.md)) | done |
| Phase 7.3 (2026-12-08) — any tracking number: letters of any script, spaces and symbols, up to 100 characters; a label (LR, AWB, docket ...) kept apart; two spellings one parcel; a number that cannot be one refused with its rule; a number the courier does not know re-checked after 2, 6 and 24 h then stopped (`number_not_found`); a number of another format asked about first (`--force`) (migration 0057, [docs/courier-cli.md](docs/courier-cli.md)) | done |
| Phase 7 (2026-12-08) — couriers with no online tracking: found by the search or the AI, or marked by a platform admin (`courier no-tracking`), told plainly, re-checked after 60 days while somebody waits; updates recorded by hand, seen only in the organization (`courier update`); a failed build starts again after 1, 3 and 7 days; a live courier without an adapter is built; courier notices on the webhooks; `courier retry` (migrations 0058-0060, [docs/courier-cli.md](docs/courier-cli.md)) | done |
| Phase 8 (2026-12-08) — hands-free: Claude by default, real pull requests by default, the automatic update as the systemd user service `courier-auto-update` set up by `./install.sh`; `courier challenges` / `courier answer` show the time left, the expected format and a warning on the AI's questions, and draw a CAPTCHA inside the terminal; AI-written adapters keep their sign-ins; a paused browser lookup resumes with its cookies; repairs are tried on the numbers they failed on ([docs/install.md](docs/install.md), [docs/courier-cli.md](docs/courier-cli.md)) | done |
| Phase 9, items 0 and 0b (2026-12-08) — the system finds a courier's site by itself (Wikidata, domains made from its name, a keyless search; Tavily optional), checks every candidate from its address and proves the chosen one with the requester's number, with no person in the flow; logins reach only a proven or strongly confirmed site; the build's first result is shown at once; a name alone finds the courier (`courier track "<name>"`); a closed pull request is rebuilt once from the owner's review; plain stages for users, the backend step for platform admins (migration 0061, [docs/courier-cli.md](docs/courier-cli.md)) | done |
| Phase 9, edge cases (2026-12-08) — AI-built couriers checked every 2 h by default; dates without a time or without any date (`courier_adapter_sdk.dates`); reworded events merged and withdrawn ones marked; the courier's newest wording shown; number keys across scripts and symbols, one retry with left zeros; check-digit warnings; personal data masked in courier text; a phone or e-mail as the number kept private; a courier whose site does not answer paused (breaker) and bot walls recognised; a courier retired with its successor; a public CAPTCHA answered by its requester; refused and expiring logins told; users and organizations disabled, keys listed (`courier retire`, `courier login <courier> --expires`, `courier disable-user`, `courier api-keys`; migrations 0062-0065, [docs/courier-cli.md](docs/courier-cli.md), [docs/safety.md](docs/safety.md)) | done |
| Only the test couriers ship; the hand-written courier adapters removed (migration 0021) | done |

## Layout

| Path | Contents |
|---|---|
| `engine/` | Rust Engine: HTTP API, database migrations, business logic |
| `contracts/` | JSON Schemas, fixtures and RabbitMQ topology shared by Rust and Python |
| `workers/` | Python Adapter SDK (worker runtime, message contracts, credentials, HTTP), the dummy and demo-site adapters, the shared helpers the AI's adapters use, and the demo courier website (the demo website and the demo and dummy adapters are for tests only) |
| `agent/` | AI repair service: has a model repair or write an adapter, checks and sandboxes the result, opens a pull request on GitHub (Phase 9, S4) |
| `courier` | The command-line tool for users and admins: one Python file, standard library only ([docs/courier-cli.md](docs/courier-cli.md)) |
| `install.sh` | Sets up a server, or brings it up to date, with the images CI published ([docs/install.md](docs/install.md)) |
| `infrastructure/` | Docker Compose, PostgreSQL, RabbitMQ and Redis configuration |
| `tests-e2e/` | End-to-end tests: real Engine and worker processes on a private database and queues |
| `docs/` | Architecture, contracts and plans |

## Installing a server

```
git clone https://github.com/KARTHIKEYAN-GHOST/Multi_Provider_Courier_Tracking_System.git
cd Multi_Provider_Courier_Tracking_System
./install.sh --admin-email you@example.com
```

That is the whole install: nothing is built on the server. It needs Docker with Compose 2.24
or newer, git and openssl, pulls the images CI published for that commit, and prints the first
admin's API key once. What to do once on GitHub, and how updates arrive: [docs/install.md](docs/install.md).

## Using it

There is no web application: the server has an HTTP API, and `courier` is the command-line tool
for it. A user gives only the courier's name and the tracking number, plus whatever the courier
gave them (an API key, a password, an account code, a link) when asked with `--extra`:

```
./courier login                                  # paste your API key (hidden); stored readable by you only
./courier track "Sky King" AB123456789           # any spelling; an unknown courier is found and learned
./courier track "Sky King"                       # the name alone: finds the courier, asks for a number
./courier track "Sky King" AB123456789 --extra   # also asks for keys, passwords, codes, a link
./courier track "Azeem Transport" "IND-67101 (LR)"   # spaces and symbols: in quotes (or --number)
./courier list                                   # your requests (--all: your organization's, for its admin)
./courier show 0193a1b2                          # one request and its history
./courier login skyking --expires 2027-01-31     # your organization's login for a courier (an admin)
./courier disable-user leaver@acme.example       # someone left (--transfer-to a colleague)
./courier retire skyking --successor skyqueen    # a courier closed its tracking (platform admins)
```

The system finds an unknown courier's website by itself and proves it with your number; nobody
approves anything, and you see the first result as soon as it has read your parcel. Secret
values are stored encrypted and sent only to a website the system proved or confirmed strongly
(a platform admin may still approve or reject a site: `./courier candidates`, `approve`,
`reject`). Details: [docs/courier-cli.md](docs/courier-cli.md).

## Requirements (development)

- Docker with the Compose plugin, and permission to use the Docker daemon
- [uv](https://docs.astral.sh/uv/) — it downloads its own Python 3.13; the system Python is not used or changed
- Rust

## Quick start

```
make setup            # project-local Python environments (make setup-browser: also the AI agent's browser)
make test-contracts   # schemas, fixtures and topology
make up-deps          # PostgreSQL + RabbitMQ + Redis, waits until healthy
make verify-deps      # databases, vhost, users, permissions
make migrate          # apply database migrations
make test-engine      # Engine: fmt, clippy, unit + integration tests
make test-adapters    # Adapter SDK + adapters: ruff, mypy, pytest
make test-e2e         # Engine + workers end to end (about 3 min)
make up               # the stack in containers: + Engine (no demo or test courier); builds the images here (a server pulls them: ./install.sh)
make master-key       # a new CREDENTIAL_MASTER_KEY (make env already puts one in a new .env; see docs/phase-6.md)
make up-test          # tests only: + demo website, demo and dummy workers, test couriers switched on (make down-test removes them)
make smoke            # make up-test, then one tracking request through the containers
make update-contract-fixtures   # only after intentionally changing a message the Engine sends
make down             # stop (data kept); make destroy also deletes the volumes
```

### Trying the API

```
cd engine
cargo run -- admin create-organization --name "Acme Traders"
cargo run -- admin create-user --email you@example.com --organization "Acme Traders"   # prints an API key once
cd .. && make run-engine                                   # http://127.0.0.1:8080, as the Engine's own database account

curl -H "Authorization: Bearer <key>" -H 'content-type: application/json' \
     -d '{"provider_code":"dummy","tracking_number":"DUMMY-OK-1"}' \
     http://127.0.0.1:8080/v1/tracking-requests
```

The Engine publishes each job to `adapter.dummy.jobs`. Start the dummy worker in a second terminal to process it:

```
make worker-accounts  # once: the worker's own RabbitMQ and Redis accounts (infrastructure/worker-accounts/dummy.env)
make run-worker       # the dummy worker with those accounts; WORKER_CONCURRENCY=4 by default
```

The tracking-number prefix selects the dummy adapter's behaviour: `DUMMY-OK-`, `DUMMY-TRANSIT-`, `DUMMY-ODD-`, `DUMMY-NOTFOUND-`, `DUMMY-FAIL-`, `DUMMY-FATAL-`, `DUMMY-FLAKY-`, `DUMMY-SLOW-`, `DUMMY-DELAY-<ms>-`. The fault prefixes `DUMMY-HANG-`, `DUMMY-CRASHONCE-`, `DUMMY-CRASH-` and `DUMMY-DUP-` only act when the worker runs with `WORKER_ALLOW_FAULT_INJECTION=true`; otherwise they are reported as an `INTERNAL` failure. Without a running worker a job stays `QUEUED` until its queue-wait deadline (15 minutes), is retried, and finally ends `FAILED` with `QUEUE_WAIT_EXCEEDED`.

`make help` lists every target. Configuration lives in `.env`, created on first use from `.env.example` as committed (never from the working-tree copy), with every secret made random (never printed) and the file readable by you alone; an existing `.env` is never overwritten. Back it up: without its `CREDENTIAL_MASTER_KEY` the stored courier logins cannot be read. A setup whose `.env` still has the passwords of `.env.example`, or that was made before the Engine had a database account of its own, needs `make rotate-passwords` once, then `make up`.

The AI repair container (`make up-ai`) runs under its own AppArmor profile: load it once with `sudo make apparmor` before the first `make up-ai`, or the container does not start (`AI_REPAIR_APPARMOR` in `.env` names another profile).

`make audit` runs shellcheck, cargo audit and pip-audit (CI runs it too); `make cleanup-test-leftovers` removes queues that interrupted test runs left in RabbitMQ.

PostgreSQL is published on host port **55432** (not 5432, which a local PostgreSQL often occupies). The RabbitMQ management UI is at http://localhost:15672.

If your user cannot reach the Docker daemon, either add yourself to the `docker` group or run `make up-deps DOCKER="sudo docker"`.
