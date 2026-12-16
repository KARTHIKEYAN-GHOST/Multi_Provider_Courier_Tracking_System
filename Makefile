# Courier Tracking System — developer entry points.
# Targets are added phase by phase; every target listed here works today.

SHELL := /bin/bash
.DEFAULT_GOAL := help

# Override if your user cannot reach the Docker daemon directly: make up-deps DOCKER="sudo docker"
DOCKER  ?= docker
# How the images reach this machine. make deploy (and ./install.sh) run the images CI published:
# they pull them, record them in infrastructure/images.env (docs/install.md) and build nothing.
# Every other target (make up, up-test, smoke, up-ai, check-ai) builds this working tree, even
# where that file exists, so a test never runs old published code by mistake; USE_PUBLISHED=true
# makes one run the recorded images instead. COURIER_BUILD_LOCALLY=true makes make deploy
# build too (development, CI).
IMAGES_ENV := infrastructure/images.env
COURIER_BUILD_LOCALLY ?= false
USE_PUBLISHED ?= false
ifeq ($(USE_PUBLISHED),true)
BUILD := --no-build
IMAGES_FLAG := --env-file $(IMAGES_ENV)
LOCAL_BUILD_NOTE := @:
else
BUILD := --build
IMAGES_FLAG :=
LOCAL_BUILD_NOTE := @if [ -f $(IMAGES_ENV) ]; then echo "note: building this working tree; $(IMAGES_ENV) (the published images) is used by make deploy, or with USE_PUBLISHED=true"; fi
endif
COMPOSE := $(DOCKER) compose --env-file .env $(IMAGES_FLAG) -f infrastructure/docker-compose.yml -p courier
# For the targets that run the Engine on this machine: DATABASE_URL with the Engine's own
# database account instead of the superuser (bug fixes M2). .env is read, never run (L49).
ENGINE_DB := . infrastructure/lib/dotenv.sh && dotenv_load .env && DATABASE_URL=$$(dotenv_engine_url) && export DATABASE_URL
# The demo courier website and the workers of the demo and dummy couriers: tests only (Compose
# profile "test"), with the test couriers switched on. make up and make deploy never start them.
TEST_COMPOSE := ENABLE_DUMMY_PROVIDER=true $(COMPOSE) --profile test
TEST_SERVICES := demo-site adapter-dummy adapter-demosite adapter-demosecure adapter-democargo adapter-demo_desk

.PHONY: install install-cli deploy-services apparmor check-ai check-ai-push help env setup setup-browser compose-config up-deps verify-deps down destroy ps logs migrate run-engine check-migrations update-contract-fixtures test-contracts test-engine test-adapters run-worker test up up-test down-test smoke test-e2e master-key run-demo-site maintenance unmapped test-ai-repair run-ai-repair repair-token repairs auto-update up-ai seed-test-data worker-accounts worker-tokens deploy check-update rotate-passwords rotate-master-key rotate-master-key-finish cleanup-test-leftovers audit

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*## "}; {printf "  %-16s %s\n", $$1, $$2}'

install: ## Set up this machine as a server, or bring it up to date: ./install.sh (docs/install.md; ARGS="--admin-email you@example.com")
	./install.sh $(ARGS)

install-cli: ## Put the command-line tool on your PATH: a link ~/.local/bin/courier to this checkout's courier (no sudo)
	@infrastructure/install-cli.sh

env: ## Create .env from the committed .env.example if it does not exist, with random secrets (never printed)
	@# Every secret, not only Redis's (bug fixes M1); see infrastructure/make-env.sh.
	@infrastructure/make-env.sh

rotate-passwords: ## Change the PostgreSQL and RabbitMQ passwords of the running setup and create the Engine's own database account; then run make up
	infrastructure/rotate-passwords.sh

rotate-master-key: ## Change the key that encrypts the stored logins: puts a new one in .env beside the old; then run make up (docs/secrets.md)
	infrastructure/rotate-master-key.sh

rotate-master-key-finish: ## Remove the old master key from .env once nothing stored needs it
	infrastructure/rotate-master-key.sh --finish

cleanup-test-leftovers: ## Remove leftover test queues and exchanges, and those of removed couriers (asks first; ARGS="--yes --purge-events-dlq")
	DOCKER="$(DOCKER)" infrastructure/cleanup-test-leftovers.sh $(ARGS)

setup: env ## Install project-local Python environments (uv-managed Python 3.13; system Python untouched)
	cd contracts && uv sync
	cd workers && uv sync
	cd tests-e2e && uv sync
	cd agent && uv sync

setup-browser: setup ## Additionally install the headless browser: the AI repair agent's, and the one the browser adapters' test uses (make check-update runs it on this machine)
	cd agent && uv run playwright install chromium-headless-shell

compose-config: env ## Validate the Compose file (does not need a running Docker daemon)
	$(COMPOSE) config --quiet && echo "compose file OK"

up-deps: env ## Start PostgreSQL, RabbitMQ and Redis and wait until they are healthy
	@# Redis starts with the workers' accounts: their file must exist first.
	COMPOSE="$(COMPOSE)" infrastructure/worker-accounts.sh --files
	$(COMPOSE) up -d --wait postgres rabbitmq redis

verify-deps: env ## Check databases, RabbitMQ vhost, users and permissions
	bash infrastructure/verify-deps.sh "$(DOCKER)"

up: env ## Start the stack: PostgreSQL, RabbitMQ, Redis and the Engine (no demo or test courier); builds the images from this working tree (USE_PUBLISHED=true: the ones make deploy recorded)
	$(LOCAL_BUILD_NOTE)
	$(MAKE) up-deps
	$(MAKE) worker-accounts
	$(COMPOSE) up -d $(BUILD) --wait

up-test: env ## For tests only: the stack with the test couriers on, the demo courier website and the demo and dummy workers
	$(LOCAL_BUILD_NOTE)
	$(MAKE) up-deps
	$(MAKE) worker-accounts
	$(TEST_COMPOSE) up -d $(BUILD) --wait
	@# The demo workers' tokens come from infrastructure/worker-tokens/ (L55), which the
	@# running Engine makes; a worker whose token file changed is then started again with it.
	$(MAKE) worker-tokens
	$(TEST_COMPOSE) up -d --wait

down-test: ## Stop and remove the demo website and the demo and dummy workers (e.g. left from before they became test-only)
	$(COMPOSE) --profile test rm --stop --force $(TEST_SERVICES)

up-ai: env ## Additionally start the AI repair service with its agent in a container (see docs/phase-10.md)
	$(LOCAL_BUILD_NOTE)
	$(MAKE) up-deps
	$(MAKE) worker-accounts
	$(COMPOSE) --profile ai up -d $(BUILD) --wait
	$(MAKE) worker-tokens
	$(COMPOSE) --profile ai up -d --wait

check-ai: ## Check the running AI repair container without any model: sandbox and browser (needs make up-ai; starts the demo site)
	$(LOCAL_BUILD_NOTE)
	@# The demo site is test-only (profile "test"): started here, alone, for the check.
	$(COMPOSE) --profile test up -d $(BUILD) --wait demo-site
	@# The demo site by its IP address: the agent reaches a private-network address only when
	@# it is written as one (a name like demo-site could be registered by any user). Its
	@# address on the network "ai", which the AI container shares with it (M3).
	tar --exclude=.venv --exclude=__pycache__ --exclude='.*_cache' -cf - workers contracts \
		| $(DOCKER) exec -i courier-ai-repair-1 sh -c 'rm -rf /tmp/selfcheck && mkdir /tmp/selfcheck && tar -C /tmp/selfcheck -xf -'
	$(DOCKER) exec courier-ai-repair-1 /app/agent/.venv/bin/python -m ai_repair.selfcheck /tmp/selfcheck \
		"http://$$($(DOCKER) inspect -f '{{(index .NetworkSettings.Networks "courier_ai").IPAddress}}' courier-demo-site-1):8090/track?number=DEMO-OK-1" $(SELFCHECK_FLAGS)

check-ai-push: ## Like check-ai, and also pushes a test branch and opens (then closes) a pull request, as a finished repair does
	$(MAKE) check-ai SELFCHECK_FLAGS=--push

apparmor: ## Load the AI container's AppArmor profile into the kernel (needs sudo; once, before the first make up-ai)
	@# The AI container uses this profile by default (bug fixes L36) and does not start until
	@# it is loaded. AI_REPAIR_APPARMOR in .env names another one.
	sudo install -m 644 infrastructure/apparmor/courier-ai-repair /etc/apparmor.d/courier-ai-repair
	sudo apparmor_parser -r -W /etc/apparmor.d/courier-ai-repair
	@echo "AppArmor profile courier-ai-repair loaded"

master-key: ## Print a new random master key for CREDENTIAL_MASTER_KEY (shown once; nothing is stored)
	@cd engine && cargo run --quiet -- admin generate-master-key

repair-token: ## Print a new random token for ENGINE_REPAIR_TOKEN (Engine and AI repair service share it)
	@openssl rand -hex 32

run-ai-repair: env ## Run the AI repair service (needs a running Engine and the settings in docs/phase-9.md)
	cd agent && AI_REPAIR_ADAPTERS_VENV=$(CURDIR)/workers/.venv uv run python -m ai_repair

repairs: env ## List the most recent AI repair tasks and their outcome
	@$(ENGINE_DB) && cd engine && cargo run --quiet -- admin list-repairs

test-ai-repair: ## AI repair service: ruff, mypy, pytest (the sandbox tests need bubblewrap and workers/.venv)
	cd agent && uv run ruff format --check .
	cd agent && uv run ruff check .
	cd agent && uv run mypy
	cd agent && uv run pytest

seed-test-data: env ## Put the test organizations, users and shipments of infrastructure/test-data.sql into the database and print the API keys of users that have none yet
	@COMPOSE="$(COMPOSE)" infrastructure/seed-test-data.sh

maintenance: env ## Run archiving and retention once, now (the Engine also does this periodically)
	@$(ENGINE_DB) && cd engine && cargo run --quiet -- admin run-maintenance

unmapped: env ## List provider statuses that have no mapping yet
	@$(ENGINE_DB) && cd engine && cargo run --quiet -- admin list-unmapped-statuses

run-demo-site: ## Run the demo courier website on http://127.0.0.1:8090 (target of the demo-site adapter)
	cd workers && uv run python -m demo_site

smoke: env ## Start the test stack (make up-test) and check it with one dummy and one demo-site tracking request
	$(MAKE) up-test
	bash infrastructure/smoke.sh "$(DOCKER)"

down: ## Stop containers (data volumes are kept), including the AI service, the test couriers and containers of services since removed
	@# Every profile: a plain "down" left the AI service and the demo workers running (2026-12-10).
	$(COMPOSE) --profile ai --profile test --profile democargo --profile demosecure down --remove-orphans

destroy: ## Stop containers and delete data volumes
	$(COMPOSE) down --volumes

ps: ## Show container status
	$(COMPOSE) ps

logs: ## Follow container logs
	$(COMPOSE) logs -f --tail=100

test-contracts: ## Validate schemas, fixtures and topology
	cd contracts && uv run pytest

migrate: env ## Apply database migrations as the Engine's own database account (needs PostgreSQL: make up-deps)
	@$(ENGINE_DB) && cd engine && cargo run --quiet -- migrate

run-engine: env ## Run the Engine (API, outbox relay, consumers, scheduler, reaper) on ENGINE_HTTP_ADDR, as its own database account
	@$(ENGINE_DB) && cd engine && cargo run -- serve

audit: ## shellcheck on every script, cargo audit and pip-audit on the locked dependencies (accepted advisories: infrastructure/audit-ignore.txt)
	infrastructure/audit.sh

check-migrations: ## Refuse changed, removed or reused migration numbers (compared with origin/main; BASE=<commit> to choose)
	infrastructure/check-migrations.sh $${BASE:-origin/main}

test-engine: env ## Engine: format check, lints as errors, unit + integration tests (needs PostgreSQL and RabbitMQ: make up-deps)
	cd engine && cargo fmt --check
	cd engine && cargo clippy --all-targets -- -D warnings
	@# The tests keep the superuser's DATABASE_URL: sqlx::test creates temporary databases.
	. infrastructure/lib/dotenv.sh && dotenv_load .env && cd engine && cargo test

update-contract-fixtures: ## Regenerate the Engine-produced contract fixtures (developer action; review and commit the diff)
	@test -z "$$CI" || (echo "refusing to regenerate contract fixtures in CI" && exit 1)
	cd engine && UPDATE_CONTRACT_FIXTURES=1 cargo test --quiet --test contracts the_engines_job_track_message
	. infrastructure/lib/dotenv.sh && dotenv_load .env && cd engine && UPDATE_CONTRACT_FIXTURES=1 cargo test --quiet --test telemetry
	cd engine && UPDATE_CONTRACT_FIXTURES=1 cargo test --quiet --test task_manifest the_published_transition_table_is_current
	$(MAKE) test-contracts

test-adapters: env ## Adapter SDK and all adapters: ruff, mypy, pytest (needs RabbitMQ and Redis: make up-deps; makes the worker accounts; the Redis tests skip without Redis unless REQUIRE_EVERY_TEST=1)
	@# Strict for the SDK, the demo site and the adapters people wrote (pyproject.toml,
	@# [tool.courier-checks]); for an AI-written adapter ruff and mypy only warn (2026-12-09).
	cd workers && x="$$(uv run python lint_scope.py ruff-exclude)" && \
		uv run ruff format --check $${x:+--extend-exclude "$$x"} . && \
		uv run ruff check $${x:+--extend-exclude "$$x"} .
	cd workers && x="$$(uv run python lint_scope.py mypy-exclude)" && uv run mypy $${x:+--exclude "$$x"}
	@# DAF M3: no adapter, whoever wrote it, sends a submission again (reload, goto the current address).
	cd workers && uv run python no_replay_lint.py
	@cd workers && ai="$$(uv run python lint_scope.py ai-paths)" && if [ -n "$$ai" ]; then \
		echo "AI-written adapters: ruff and mypy findings below are warnings, not failures"; \
		uv run ruff check --output-format concise $$ai || true; \
		uv run mypy $$ai || true; fi
	$(MAKE) worker-accounts
	@# Redis's password (and port) for the session tests, and nothing else of .env: the
	@# workers' settings in the tests must not come from it.
	. infrastructure/lib/dotenv.sh && export REDIS_PASSWORD="$$(dotenv_get .env REDIS_PASSWORD)" \
		REDIS_HOST_PORT="$$(dotenv_get .env REDIS_HOST_PORT || true)" && cd workers && uv run pytest

run-worker: env ## Run the dummy adapter worker with its own accounts (needs make worker-accounts and a running Engine; ADAPTER=<key> for another)
	infrastructure/run-worker.sh $(or $(ADAPTER),dummy)

test-e2e: env ## End-to-end: real Engine + worker processes on a private database and queues (needs make up-deps)
	cd engine && cargo build --quiet
	cd workers && uv sync --quiet
	cd tests-e2e && uv run ruff format --check . && uv run ruff check . && uv run pytest

test: test-contracts test-engine test-adapters test-ai-repair test-e2e ## Run every test suite

worker-accounts: env ## Give every adapter worker its own RabbitMQ account (password in infrastructure/worker-accounts/, never printed); needs RabbitMQ running
	COMPOSE="$(COMPOSE)" infrastructure/worker-accounts.sh

worker-tokens: env ## Give the workers of AI-written adapters their tokens (in infrastructure/worker-tokens/, never printed)
	COMPOSE="$(COMPOSE)" infrastructure/worker-tokens.sh

deploy: env ## Put everything into service with the images CI published for this commit (COURIER_TAG=<commit> for another; COURIER_BUILD_LOCALLY=true builds them instead): the AI repair service when it runs, the stack, tokens for new workers, and every courier's worker (what the automatic update runs)
ifneq ($(COURIER_BUILD_LOCALLY),true)
	@# Pulled, never built here; a service whose image did not change is not restarted.
	infrastructure/images.sh use $(or $(COURIER_TAG),$$(git rev-parse HEAD))
	@# Again, so that the Compose command reads the images just recorded.
	$(MAKE) deploy-services USE_PUBLISHED=true
else
	$(MAKE) deploy-services USE_PUBLISHED=false
endif

deploy-services: env
	@# The AI repair service first, when it runs: a new Engine must never hand its tasks to an
	@# old one (Review_1 part 1: an old service fails a discover task as an unknown kind).
	@if [ -n "$$($(COMPOSE) --profile ai ps --status running -q ai-repair)" ]; then \
		$(COMPOSE) --profile ai up -d $(BUILD) --wait --no-deps ai-repair; \
	fi
	$(MAKE) up
	$(MAKE) worker-tokens
	$(COMPOSE) --profile couriers up -d $(BUILD) --wait
	@# --wait calls a worker without a healthcheck ready once it started: look twice (bug fixes 4a).
	DOCKER="$(DOCKER)" infrastructure/deployed-ok.sh courier $$($(COMPOSE) --profile couriers config --services)

check-update: env ## What the automatic update checks before deploying: contracts, the SDK's host tests (broker, Redis, the contained browser: make setup-browser), and the adapters' ruff, mypy and pytest inside the sandbox (no network, no .env)
	$(MAKE) test-contracts
	cd workers && uv sync --frozen --quiet
	@# The sandbox first: it needs no service. Then the services only as they already run
	@# (nothing is recreated from a Compose file whose checks have not passed), and the
	@# workers' accounts made to match their files, keeping every one that exists: removing
	@# is left to make deploy, after the checks (5a).
	cd agent && uv run --quiet --frozen python -m ai_repair.deploy_gate check ..
	COMPOSE="$(COMPOSE)" infrastructure/worker-accounts.sh --keep --files
	$(COMPOSE) up -d --wait --no-recreate postgres rabbitmq redis
	COMPOSE="$(COMPOSE)" infrastructure/worker-accounts.sh --keep
	cd agent && uv run --quiet --frozen python -m ai_repair.deploy_gate host-tests ..

auto-update: ## Follow GitHub: pull new commits (e.g. adapters pushed by the AI), check them and redeploy; runs until Ctrl+C
	infrastructure/auto-update.sh
