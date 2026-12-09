# Phase 9 — AI repair service

When an adapter stops being able to read its courier's answers, or when a courier has no
adapter yet, an AI model writes the code. The repair service checks that code, tests it in
a sandbox and proposes it in a pull request on GitHub; once a person merges it, every
device gets it with `git pull`.

> **Changed by S4** ([safety.md](safety.md)). The service no longer pushes to `main`. It
> pushes to a branch of its own and opens a pull request; a person reviews and merges it,
> and the automatic update pulls only commits that came through a merged pull request.

> **Changed in Phase 10.** The model is no longer asked once for whole files. It is used
> only inside the **agent**, which works in steps with a browser, an HTTP client and the
> adapter's files ([phase-10.md](phase-10.md)). Everything else on this page still holds:
> how a task is opened, the guard, the sandbox, the commit and the push.

**Nobody reviews the code before it reaches `main`.** That was chosen deliberately for this
phase. The automatic checks described below are the only gate. Read
[What can still go wrong](#what-can-still-go-wrong) before switching the service on.

## What happens, step by step

```
adapter cannot read an answer          operator: admin request-adapter
        │ job.result FAILURE with the answer         │
        ▼                                            ▼
Engine: adapter_failure_samples ──3 lookups──► repair_tasks (pending)
                                                     │  POST /internal/v1/repairs/claim
                                                     ▼
                                        AI repair service (separate program)
        1 fresh clone of the repository from GitHub
        2 scrub the answers (tracking number, e-mail addresses, phone numbers, labelled names and addresses)
        3 the agent works in steps: looks, writes the adapter's files, runs the checks
        4 guard: fixed rules on what it wrote
        5 sandbox: ruff, mypy and the adapter's tests, no network, no secrets
          (what is refused or fails goes back to the agent, until its steps run out)
        6 commit only the files that belong to the task
        7 git push to ai-repair/<task>-<time>, then a pull request into main
          (never main itself, never forced; a person merges it)
                                                     │  POST /internal/v1/repairs/{id}/result
                                                     ▼
                                   repair_tasks: published (commit) or failed (reason)
```

### 1. The adapter hands over what it could not read

An adapter calls `ctx.keep_evidence(response)` on the courier's tracking answer before
reading it. If the lookup then fails with `PARSE_ERROR` or `SCHEMA_DRIFT`, the worker puts
that answer into the `job.result` message (`raw_response`, which the contract already
allowed on failures). For every other outcome nothing extra is sent. Login and token
answers are never kept.

### 2. The Engine records it and decides when a repair is due

The Engine stores the answer in `adapter_failure_samples` (the newest per shipment, and the
ten most recent shipments per adapter are kept). It opens a task in `repair_tasks` when

- three different lookups of the same adapter version failed this way within 24 hours, and
- no task for that adapter is waiting or running, and
- no repair was already published for that adapter version that is still in review or was
  merged in the last 24 hours (workers that have not been updated yet keep failing; that
  must not start a second repair; a day after the merge, failures of that version that came
  after the 15 minutes the deploy is given mean the fix is not running, and do count), and
- no repair attempt for it failed in the last 6 hours.

The Engine runs no AI and executes no generated code. It only keeps the list.

### 3. The repair service does the work

It is a separate program (`courier-ai-repair/`) that runs on a machine of yours, outside
Docker Compose. It has **no** access to PostgreSQL, RabbitMQ or Redis and holds no courier
credentials. It reaches the Engine through two routes of the internal API, with its own
token, which opens nothing else:

| Route | Purpose |
|---|---|
| `POST /internal/v1/repairs/claim` | the next task with up to three unreadable answers, or `204` |
| `POST /internal/v1/repairs/{id}/result` | `published` with the commit, or `failed` with the reason |

A task that was claimed and never reported (the service crashed) is handed out again after
two hours.

## The checks generated code must pass

### The guard (`ai_repair/guard.py`)

Fixed rules, applied to the proposed files before one of them is written to disk:

- **Files.** Only `courier-adapters/adapters/<key>/*.py`,
  `courier-adapters/tests/test_<key>_adapter.py` and
  `courier-adapters/tests/test_<key>_repairs.py` (where a repair adds its tests, so that it
  need not send a long existing test file back). Not the SDK, not another adapter, not the
  Engine, not CI, not configuration.
- **Imports.** An exact list: `os`, `re`, `typing`, `datetime`, `json`, `dataclasses`,
  `httpx`, `bs4`, the adapter SDK's public modules, the shared helpers `india` and
  `tables`, and the adapter's own modules. Tests may also use `pytest`, `pathlib`,
  `base64`, `urllib.parse` and the shared test helper. A file that already exists keeps
  what its current version imports and the hosts it names (a person wrote or accepted
  those), except modules that start programs or open connections. A test in
  `tests/test_guard.py` proves that every existing adapter could be repaired within the rules.
- **No escape hatches.** `eval`, `exec`, `open`, `getattr`, `__import__`, attributes that
  start with two underscores, file writing, starting programs.
- **Modules only by their public names** (since S2, [safety.md](safety.md)). No module an
  allowed module imported itself (`typing.sys`), no private name (`httpx._transports`),
  nothing that evaluates text (`typing.get_type_hints`, `ForwardRef`), nothing assigned to
  or deleted from a module or what it holds, no `import *`.
- **Requests only through `ctx.http()`.** An adapter makes no HTTP client of its own
  (`httpx.AsyncClient()`, `httpx.get`, `new_client`, `type(client)()`); the worker's fence
  applies to the clients `ctx.http()` makes.
- **Hosts.** Every web address written in the code must belong to the adapter's existing
  hosts (repair) or to the hosts the operator named (new provider). The endpoint addresses
  stay in the adapters, as before; the model cannot add one.
- **Environment.** Only `os.environ.get("<KEY>_BASE_URL")` (since 5a; before, any `<KEY>_…`).
  A worker's token or the session key cannot be read.
- **Shape.** The adapter keeps its key, raises its version, still calls `keep_evidence`;
  no existing test disappears (tests are compared by name), and the tests must use the
  recorded answers as fixtures.

### The sandbox (`ai_repair/sandbox.py`)

The first time generated code runs is when its tests run. That happens under
[bubblewrap](https://github.com/containers/bubblewrap):

- its own network namespace: no Engine, database, RabbitMQ, Redis or internet;
- an empty environment: none of the service's tokens;
- only system libraries, the Python environment and the clone are visible, read-only while
  tests run; no home directory, no `.env`, no `.git` of your checkout;
- a time limit.

If bubblewrap is missing or not permitted, the service refuses to start. There is no mode
without a sandbox.

What runs inside: `ruff check`, `mypy --strict`, the adapter's tests, and the SDK's
evidence and contract tests.

### Whose shipments a task sees

When the service claims a task, the Engine chooses once whose login the task will be given:
the platform's, or an organization's (for a repair, one whose lookups failed; for a new
courier, the organization that added it); a login whose own lookups failed comes first. The
failure samples (which become fixtures in the repository) and the trial numbers are then only
shared shipments and those looked up with that login: another organization's private page or
tracking number never reaches the AI, and is never looked up with someone else's account.
The login handed out later (`GET /internal/v1/repair-tasks/{id}/login`) must be of the same
owner; if that owner's login is taken back meanwhile, the task gets none (bug fixes 6a).

### The trial run (`ai_repair/trial.py`)

The checks prove the code reads the pages that were saved. Before the work may be pushed,
the adapter, as written, also looks up a few real tracking numbers at the courier, once:

| Task | Numbers tried | Must |
|---|---|---|
| Repair | shipments the adapter read in the last 7 days (from the Engine), and the shipments it failed on; only shared shipments and those of the login the task was given (see below) | still find the ones read before (with at least half their stored events); read the failed ones without an error |
| New adapter | shipments users are waiting for (from the Engine), and the numbers the agent saved fixtures from | not crash or misread; at least one of the agent's numbers gives events |

It runs inside the same sandbox, still without network or secrets
(`trial_harness.py`). Each HTTP request of the adapter comes out as a message, and the
service decides:

- only the approved addresses are reached (an attempt to go elsewhere fails the trial);
- the stored login is filled in outside: inside, the adapter's login is made of
  placeholders, and the answers come back with the login values replaced and without
  cookies (the session is kept outside), so the adapter's code never holds a secret; an
  answer that is not text (an image, a file) and holds a login value is not passed in at
  all, since it cannot be changed without breaking it;
- at most `AI_REPAIR_TRIAL_MAX_REQUESTS` (30) requests per run, with a polite pause.

A crash, an unreadable answer, "not found" for a shipment read before, or a refused
login fails the trial: the agent is told why (numbers shown as "trial number 1", ...)
and must fix its work before it can finish. A courier that cannot be reached, is slow,
rate-limits, blocks or answers with a server error makes the trial *inconclusive*: not
the adapter's fault, so the work is published. The commit message says what the trial
found ("Tried live before publishing: trial number 1: 5 events; ...").

Where the workers reach the courier at another address than the adapter's own (a test
stack, a container network), the trial uses the same: `<KEY>_BASE_URL` in the service's
environment, or `AI_REPAIR_TRIAL_BASE_URL` for every adapter already in the repository. A new
courier's trial never takes `AI_REPAIR_TRIAL_BASE_URL` (2026-12-09: the test stack set it to
the demo site, so SkyKing's correct adapter was tried there and failed); the test stack now sets
`<KEY>_BASE_URL` for the demo couriers only. When the trial's address is not the courier's own,
the agent is told.

### Publishing (`ai_repair/workspace.py`)

The work happens in a fresh clone that is deleted afterwards. Exactly the files of the task
are committed; if anything else changed, the task fails. The commit is made as
`courier-ai-repair` and says in its message that an AI model wrote it. It is pushed to a
new branch, `ai-repair/<task>-<time>`, never to `main` and never forced, and a pull request
into `main` is opened for it (`ai_repair/github.py`). The pull request says that an AI model
wrote it after reading untrusted courier pages; the model's own summary is shown as plain
text, so it cannot mention anyone or load anything. If `main` moved meanwhile, GitHub shows
any conflict on the pull request.

A pull request closed without merging is noticed by the service within
`AI_REPAIR_REVIEW_CHECK_S` and reported to the Engine (`/internal/v1/repairs/{id}/not-merged`):
the task becomes failed, and a courier being built from it stops waiting. So does a task for
which GitHub finds no pull request at all three days after it was published (its branch
deleted, the pull request never opened; bug fixes 6c): nobody could review it, and it held
its courier's lookups for good. A pull request waiting for review holds them as long as that
takes (owner's choice).

The GitHub token is given to Git through its environment for the clone and the push, and to
the GitHub API in one request header. It is not in an address, a file, a command line or a
log, and never inside the sandbox.

## New providers

```bash
cd courier-engine
cargo run -- admin request-adapter \
  --code bluedart --name "Blue Dart" \
  --hosts apigateway.bluedart.com --needs-credential \
  --notes "GET /in/transportation/tracking/v1/shipment?awb=<number>; header JWTToken; answer has ShipmentData.Shipment[].Scans[]" \
  --sample-file ~/bluedart-answer.json
```

`--method` (`api` or `scrape`) is optional and usually left out: the AI finds out whether
the courier has an API or a website, says so when it finishes, and the migration records
it (Phase 13). `--hosts` are the only hosts the new adapter may contact.
`--sample-file` is an example answer; without one the model works from the notes alone and
marks its reading as provisional.

The model writes only the adapter and its tests. Everything else a provider needs is
produced from templates (`ai_repair/scaffold.py`), exactly as for the existing providers:

- the job queue and dead-letter queue in `courier-contracts/topology.yaml`;
- a numbered migration with the provider, the adapter and the seven status mappings of
  `adapters/india.py`;
- a worker service in `infrastructure/docker-compose.yml` (profile `couriers`).

A provider that needs a login cannot be used until it is stored (`admin set-credential`,
or given when the courier is added); its worker gets a token from `make worker-tokens`.

A repair can also be requested by hand, as soon as one unreadable answer is stored:
`cargo run -- admin request-repair --adapter balaji`. `make repairs` lists the tasks. A task
that will not end by itself (the service is gone, or nobody reviews its pull request) is
ended with `cargo run -- admin fail-repair --id <task id> --reason "<why>"`.

## Setting it up

You need three secrets. All go into `.env` in the repository root, which Git ignores.

### 1. The repair token (shared by Engine and repair service)

```bash
make repair-token          # prints 64 random characters
```

Put it into `.env` as `ENGINE_REPAIR_TOKEN=…` and restart the Engine. Without it the two
repair routes refuse everybody.

### 2. OpenRouter

1. Create an account at <https://openrouter.ai> and add credit (Settings → Credits).
2. Create a key at <https://openrouter.ai/keys>. Give it a spending limit.
3. Optionally choose a model at <https://openrouter.ai/models> and copy its name exactly as
   shown there.

```
OPENROUTER_API_KEY=sk-or-v1-…
OPENROUTER_MODEL=<the model's name>      # optional
```

**Free models.** Without `OPENROUTER_MODEL` the service uses free models, best first:

```
baidu/ernie-5.5-flash-preview:free,particle-ai/particle-1:free,openrouter/free
```

`OPENROUTER_MODEL` takes one name or up to three separated by commas. The first is used; the
others only when it is unavailable or rate-limited. The last entry, `openrouter/free`, is
OpenRouter's own pick among whatever is free at that moment.

The order comes from a trial on 25 November 2026: every free text model OpenRouter offered
was run through this service on its own two kinds of task, in dry-run mode, three rounds (of the single-question way used then) at
most. "Passed" means the code got through the guard, ruff, mypy and its tests in the sandbox.

| Model | New adapter | Repair | Notes |
|---|---|---|---|
| `baidu/ernie-5.5-flash-preview:free` | passed, round 1 | passed, round 3 | the only one that passed both |
| `particle-ai/particle-1:free` | passed, round 1 | no result | repair run stopped by the rate limit |
| `nvidia/nemotron-3-ultra-550b-a55b:free` | passed, round 2 | failed | its own test failed |
| `nvidia/nemotron-3.5-super-vl:free` | passed, round 3 | failed | its own test failed |
| `nvidia/nemotron-3.5-lightning:free` | failed | not run | wrote invalid Python |
| `inclusionai/ling-3.2-flash:free`, `google/gemma-4-31b-it:free`, `google/gemma-4-26b-a4b-it:free` | no result | not run | rate-limited before answering |
| `recursive/flint-v1.0:free`, `nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free` | no result | not run | too slow; stopped |

This is one run per model on two tasks, so it shows which models can do the work, not how
often. Free models are also added and withdrawn without notice: look at
<https://openrouter.ai/models> now and then. A name that no longer exists does not stop the
service; it falls back to the last entry of the list.

Three more things to know about free models:

- Free models are rate-limited per minute and per day, for the whole account. The service
  waits and repeats a refused call (`AI_REPAIR_LLM_RETRIES`, default 3, 30 seconds apart),
  and an answer that never comes costs one of the task's steps.
- They are weaker at writing code than paid models. Expect some tasks to end as "not
  finished after 40 steps". Nothing is published in that case.
- Providers of free models may keep and train on what is sent to them, and OpenRouter
  offers them only if the account's privacy settings allow that. What is sent here is
  adapter source code and scrubbed courier answers.

### 3. GitHub token

A *fine-grained* personal access token for this one repository that can push branches and
open pull requests.

1. GitHub → Settings → Developer settings → Personal access tokens → Fine-grained tokens →
   Generate new token.
2. Repository access: **Only select repositories** → this repository.
3. Permissions → Repository permissions → **Contents: Read and write** and **Pull
   requests: Read and write**. Nothing else (in particular not Workflows or Administration).
4. Set an expiry and copy the token.
5. Protect `main`: Settings → Branches (or Rules) → a rule for `main` that **requires a pull
   request before merging** and allows no bypass. Only then can the token not push to `main`
   directly; the service never tries, and the automatic update refuses such a commit anyway.

```
AI_REPAIR_GITHUB_REPO=<owner>/<repository>
AI_REPAIR_GITHUB_TOKEN=github_pat_…
```


### 4. Run it

```bash
sudo apt install bubblewrap        # once; you do this, the service only uses it
make setup                         # creates courier-ai-repair/.venv and courier-adapters/.venv
make run-ai-repair                 # asks the Engine for work every 10 seconds (at once after a task)
```

Since Phase 8 the service opens real pull requests by default (`AI_REPAIR_DRY_RUN=false`):
nothing it writes runs before a person merges it. With `AI_REPAIR_DRY_RUN=true` everything
happens except the push and the pull request, and the task is reported as failed with the note
"dry run".

### On the other devices

Nobody has to watch GitHub. On every device that runs the system, leave this running:

```bash
make auto-update                       # or: make auto-update DOCKER="sudo docker"
```

`infrastructure/auto-update.sh` looks at GitHub every two minutes. When `main` has new
commits it lists them and checks every commit of the AI repair service against what that
service may change (the gate). Only then does it fast-forward this checkout and run
`make check-update`: the contract checks, the SDK's broker tests on the host, and the
adapters' ruff, mypy and pytest **inside the sandbox**, with no network and no `.env` (about 40
seconds; a skipped test counts as a failure). If they pass it runs
`make deploy`. The gate, the sandboxed checks and `--approve` are described in
[safety.md](safety.md) (S1).

- It only fast-forwards. Local commits or changes that stand in the way are never
  discarded: it says so and waits for you.
- If the gate refuses a commit, nothing is pulled. A person looks at it and runs
  `infrastructure/auto-update.sh --approve COMMIT` with the commit the refusal printed,
  which takes exactly what was shown. If it is wrong, revert it on GitHub first and let the
  update look again (`--once`): it shows the commit with its revert and a new commit to name.
- Nothing is pulled or deployed while a file that goes into the images has local changes or
  untracked files (`git status`); one run at a time.
- If the checks fail, the new code is in the folder but is **not** deployed; what is
  running stays as it was, and it waits for a newer commit.
- If deploying fails (Docker or the network, or a container that does not stay up:
  `infrastructure/deployed-ok.sh`), it tries again at the next look. Nothing is rolled back.
- `AUTO_UPDATE_INTERVAL_S`, `AUTO_UPDATE_CHECK`, `AUTO_UPDATE_DEPLOY` and
  `AUTO_UPDATE_BRANCH` change the interval, the checks, the deploy command and the branch.
  `AUTO_UPDATE_FETCH_TIMEOUT_S` (default 120) is the longest a look at GitHub may take: a
  connection that stalls is given up and tried again at the next look.
  `infrastructure/auto-update.sh --once` looks once and exits (for cron or a systemd timer).
- With `sudo docker`, `sudo` asks for the password again when its grace period is over,
  so an unattended device needs Docker usable without `sudo`.
- The worker of a **new** provider is in the `couriers` profile and is not started by
  `make up`; `make deploy` starts it (the `make up-couriers` target has since been removed).

By hand it is the same two steps:

```bash
git pull
make up            # rebuilds the Engine and worker images
```

A repaired adapter needs its worker restarted. A new provider also brings a migration and
new queues, so the Engine must be rebuilt and restarted as well (both are compiled into it).

## What can still go wrong

- **No human review.** The guard reads code; it cannot judge whether a parser is *right*.
  A model can write an adapter that passes its own tests and still reads a courier's page
  wrongly. The tests are written by the same model. Watch `make repairs` and the commits on
  GitHub.
- **The guard is not a proof.** It stops the direct routes: forbidden imports, other files,
  foreign hosts written as text. An address assembled from pieces at run time is caught
  by the worker's fence instead (S2): a running adapter reaches only the hosts written in
  its code and the ones the operator set, checked when connecting. Provider answers are
  untrusted and could contain text aimed at the model. The sandbox contains such code while
  it is tested; once it is on `main` and a worker runs it, it has what a worker has: its
  courier's hosts and, for an API provider, that provider's credential. If that risk is not acceptable, set
  `AI_REPAIR_PUSH_BRANCH` to a branch and review before merging.
- **Data leaves the system.** The unreadable answers are sent to OpenRouter and to the
  model's provider, and are committed to the repository as test fixtures. The scrubber
  removes the tracking number, e-mail addresses and Indian phone numbers, and names and
  street addresses where the answer labels them (bug fixes 7c: a JSON field such as
  `consignee_name` or `delivery_address`, a value after "Received by:" or in the cell next
  to "Consignee"). A name the page does not label, or a table whose header row holds the
  labels, is **not** recognized. If the repository is public, so are the fixtures. The
  pages the agent reads live while it works go to the model as they are.
- **A new provider's adapter is untested against the real courier**, exactly like the
  hand-written ones were, apart from the trial run. The credential gate still applies.
- **Cost.** Every step sends the task and the recent steps to the model: the last step whole,
  the two before it cut, the next eight as one line each, and the ones before those summed up,
  eight at a time, in one short line each (with the start of the agent's note); the task's long
  parts (reference files, recorded answers) only in the first three steps. Fixes are made with
  `edit_file`, not by writing whole files again. Claude counts about 2.5 characters per token
  here, and the instructions alone are about 20,000 characters, so every step costs at least
  about 9,000 tokens: an 80-step build sends roughly 1-1.4M tokens (the token caps count tokens
  read from the prompt cache in full). A build stopped by the day's token cap with less than
  2M tokens left to spend uses up no try; one that had that much and still ran out does. Eighty
  steps per task (`AI_REPAIR_AGENT_MAX_STEPS`), up to 120 while the trial runs keep improving
  (`AI_REPAIR_AGENT_STEP_CEILING`), one task per adapter at a time, six hours between failed
  attempts. Set a spending limit on the OpenRouter key.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `ENGINE_REPAIR_TOKEN` | — | shared by Engine and service; at least 32 characters |
| `AI_REPAIR_MODEL_SUPPLIER` | `claude-code` | `claude-code`, `anthropic` or `openrouter` (docs/phase-11.md) |
| `OPENROUTER_API_KEY` | — | required with `openrouter` |
| `OPENROUTER_MODEL` | two free models, then `openrouter/free` | the model that writes the code; several names = first choice and fallbacks |
| `AI_REPAIR_GITHUB_REPO`, `AI_REPAIR_GITHUB_TOKEN` | — | required |
| `AI_REPAIR_PUSH_BRANCH` | `main` | the branch it clones and opens pull requests against (never pushed to) |
| `AI_REPAIR_BRANCH_PREFIX` | `ai-repair/` | where its own branches go |
| `AI_REPAIR_REVIEW_CHECK_S` | `300` | seconds between looks for its pull requests closed without merging |
| `AI_REPAIR_DRY_RUN` | `false` | `true`: everything except the push and the pull request |
| `AI_REPAIR_AGENT_MAX_STEPS` | `80` | actions the agent may take on one task |
| `AI_REPAIR_AGENT_STEP_CEILING` | `120` | the most actions, reached 20 at a time while each trial run reads more numbers right than the one before |
| `AI_REPAIR_POLL_S` | `10` | seconds to wait after the Engine had no task (after a task it asks again at once) |
| `AI_REPAIR_ENGINE_URL` | `http://127.0.0.1:8081` | the Engine's internal API |
| `AI_REPAIR_SANDBOX_TIMEOUT_S` | `300` | limit for one check |
| `AI_REPAIR_TRIAL` | `true` | `false`: no trial run before publishing |
| `AI_REPAIR_TRIAL_MAX_REQUESTS` | `30` | requests one trial run may make to the courier |
| `AI_REPAIR_TRIAL_BASE_URL` | empty | where the trial reaches the courier if not at the adapter's own address (`<KEY>_BASE_URL` wins); adapters already in the repository only, never a new courier |

## Tests

`make test-ai-repair` (109 tests) and `courier-engine/tests/repairs.rs` (8 tests). The
end-to-end tests of the service use a copy of this repository as a local Git remote, the
real sandbox and the real adapter tests; only the model is replaced by scripted answers.
No test calls OpenRouter or GitHub.
