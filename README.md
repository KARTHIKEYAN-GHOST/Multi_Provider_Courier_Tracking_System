# Courier Tracking System

A multi-provider courier tracking system: a Rust Engine that owns the database and business logic, Python adapter workers that talk to courier providers, and RabbitMQ between them.

- [docs/architecture.md](docs/architecture.md) — system-wide architecture
- [docs/contracts.md](docs/contracts.md) — the messages between Engine and workers
- [docs/milestone-1.md](docs/milestone-1.md) — Milestone 1 plan and acceptance criteria
- [docs/phase-6.md](docs/phase-6.md) — credentials, the DHL and demo-site adapters, rate limiting (the DHL adapter has since been removed)
- [docs/phase-7.md](docs/phase-7.md) — automatic re-polling, status-mapping management, archiving and retention
- [docs/phase-8.md](docs/phase-8.md) — one-time codes and CAPTCHAs: sessions in Redis, the intervention workflow, the human interface
- [docs/indian-couriers.md](docs/indian-couriers.md) — Delhivery, Safexpress, ABT and Balaji Roadlines as they were built (removed since; the AI builds an adapter when one is needed)
- [docs/phase-10.md](docs/phase-10.md) — The agent: the AI works in steps with a browser, an HTTP client and the adapter's files, with any chat model
- [docs/phase-9.md](docs/phase-9.md) — AI repair service: repairs a broken adapter or writes one for a new courier, checks it, and opens a pull request for it on GitHub
- [docs/phase-11.md](docs/phase-11.md) — organizations and the two roles (organization user, admin), testing with data put straight into the database, Claude as the agent's model
- [docs/phase-12.md](docs/phase-12.md) — couriers added by anyone before they have an adapter; the AI builds the adapter by itself, may log in with the stored login (placeholders), and the new adapter is deployed automatically; per-organization logins; a refused login, a wrong one-time code, a block or a rate limit is never sent to the AI
- [docs/safety.md](docs/safety.md) — fixes from the first review: the automatic update gates every AI commit and runs AI-written tests only in the sandbox (S1); the guard, the agent's network (redirect hops, DNS rebinding), the worker's fence and the sandbox's limits (S2); a kernel filter for the sandbox and the browser, and a seccomp profile for the AI container (S2b); one RabbitMQ account per worker, and the Engine accepts a result only from the job's own worker (S3); the AI opens pull requests instead of pushing to main, and this machine pulls only merged ones (S4); bug fixes B1–B5: "not delivered" is never read as delivered, a bad answer no longer stalls a worker, a courier no longer stays "building" once its pull request is closed, released migrations cannot change, and each worker has its own session-store account and key
- [docs/system-test.md](docs/system-test.md) — the whole system tested live with Claude: working adapters, a person answering a code and a CAPTCHA, an adapter repaired and a new one built, pushed, pulled and deployed by themselves
- [docs/manual-test.md](docs/manual-test.md) — testing the whole system by hand, step by step, on a separate stack (`infrastructure/test-stack/`)

## Adapters that ship with the system

Only the two test couriers: **dummy** (no network; its tracking number picks a behaviour)
and **demosite** (the demo courier website in `courier-adapters/demo_site`, with one-time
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
| 8 — Redis sessions, OTP / CAPTCHA intervention workflow, minimal human interface | done |
| 9 — AI repair service: repairs a broken adapter or writes a new one, checks it in a sandbox, pushes it | done |
| 10 — The agent: browser, HTTP client and the adapter's files, with any chat model | done |
| 11 — Organizations and roles, Claude as the agent's model, automatic update from GitHub | done |
| 12 — Couriers added before they have an adapter; the AI builds it, logs in with the stored login, it is deployed by itself | done |
| Only the test couriers ship; the hand-written courier adapters removed (migration 0021) | done |

## Layout

| Path | Contents |
|---|---|
| `courier-engine/` | Rust Engine: HTTP API, database migrations, business logic |
| `courier-contracts/` | JSON Schemas, fixtures and RabbitMQ topology shared by Rust and Python |
| `courier-adapters/` | Python Adapter SDK (worker runtime, message contracts, credentials, HTTP), the dummy and demo-site adapters, the shared helpers the AI's adapters use, and the demo courier website |
| `courier-human-interface/` | Small FastAPI site where a user answers one-time-code and CAPTCHA challenges (thin client of the Engine API) |
| `courier-ai-repair/` | AI repair service: has a model repair or write an adapter, checks and sandboxes the result, opens a pull request on GitHub (Phase 9, S4) |
| `infrastructure/` | Docker Compose, PostgreSQL, RabbitMQ and Redis configuration |
| `tests-e2e/` | End-to-end tests: real Engine and worker processes on a private database and queues |
| `docs/` | Architecture, contracts and plans |

## Requirements

- Docker with the Compose plugin, and permission to use the Docker daemon
- [uv](https://docs.astral.sh/uv/) — it downloads its own Python 3.13; the system Python is not used or changed
- Rust

## Quick start

```
make setup            # project-local Python environments
make test-contracts   # schemas, fixtures and topology
make up-deps          # PostgreSQL + RabbitMQ, waits until healthy
make verify-deps      # databases, vhost, users, permissions
make migrate          # apply database migrations
make test-engine      # Engine: fmt, clippy, unit + integration tests
make test-adapters    # Adapter SDK + adapters: ruff, mypy, pytest
make test-e2e         # Engine + workers end to end (about 3 min)
make up               # full stack in containers: + Engine, dummy and demo-site workers, demo website
make master-key       # a new CREDENTIAL_MASTER_KEY (needed to store couriers' logins; see docs/phase-6.md)
make smoke            # one tracking request through the containers
make update-contract-fixtures   # only after intentionally changing a message the Engine sends
make down             # stop (data kept); make destroy also deletes the volumes
```

### Trying the API

```
cd courier-engine
cargo run -- admin create-organization --name "Acme Traders"
cargo run -- admin create-user --email you@example.com --organization "Acme Traders"   # prints an API key once
cargo run -- serve                                         # http://127.0.0.1:8080

curl -H "Authorization: Bearer <key>" -H 'content-type: application/json' \
     -d '{"provider_code":"dummy","tracking_number":"DUMMY-OK-1"}' \
     http://127.0.0.1:8080/v1/tracking-requests
```

The Engine publishes each job to `adapter.dummy.jobs`. Start the dummy worker in a second terminal to process it:

```
make run-worker       # WORKER_CONCURRENCY=4 by default
```

The tracking-number prefix selects the dummy adapter's behaviour: `DUMMY-OK-`, `DUMMY-TRANSIT-`, `DUMMY-ODD-`, `DUMMY-NOTFOUND-`, `DUMMY-FAIL-`, `DUMMY-FATAL-`, `DUMMY-FLAKY-`, `DUMMY-SLOW-`, `DUMMY-DELAY-<ms>-`. The fault prefixes `DUMMY-HANG-`, `DUMMY-CRASHONCE-`, `DUMMY-CRASH-` and `DUMMY-DUP-` only act when the worker runs with `WORKER_ALLOW_FAULT_INJECTION=true`; otherwise they are reported as an `INTERNAL` failure. Without a running worker a job stays `QUEUED` until its queue-wait deadline (15 minutes), is retried, and finally ends `FAILED` with `QUEUE_WAIT_EXCEEDED`.

`make help` lists every target. Configuration lives in `.env`, created from `.env.example` on first use.

PostgreSQL is published on host port **55432** (not 5432, which a local PostgreSQL often occupies). The RabbitMQ management UI is at http://localhost:15672.

If your user cannot reach the Docker daemon, either add yourself to the `docker` group or run `make up-deps DOCKER="sudo docker"`.
