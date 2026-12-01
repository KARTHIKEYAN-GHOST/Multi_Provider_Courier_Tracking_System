# Safety work after the first review (S1 to S4)

The review of the build (`Review_1.html`, read only) found that code written by the AI could
reach the deploy host and run there without anyone looking at it. This file describes the
fixes, one step at a time.

## S1: the deploy host runs no AI code outside the sandbox

**Before.** `make auto-update` fast-forwarded to whatever was on GitHub and then ran
`make test-contracts test-adapters` directly on the host. Those adapter tests are files the AI
writes, so a test could have read `.env`, the worker tokens or the database. Anything else in a
commit of the AI repair service (a Makefile line, a Compose setting, a migration) was deployed
as long as the checks passed.

**Now.** The update goes fetch, then gate, then merge, then the sandboxed checks, then deploy.

1. **The gate** (`courier-ai-repair/ai_repair/deploy_gate.py`, `gate`) runs *before*
   anything is pulled. It checks every new commit made by the AI repair service. A commit
   counts as the service's if its author or committer is
   `courier-ai-repair@users.noreply.github.com` or its message has a `Repair-Task:` line.
   Such a commit may:
   - change exactly one adapter: its modules (`adapters/<key>/*.py`), its two test files
     (`tests/test_<key>_adapter.py`, `tests/test_<key>_repairs.py`) and its fixtures
     (`tests/fixtures/<key>/*.html|json|txt|xml`);
   - for a **new** courier only, also add its queues (`topology.yaml`), its worker service
     (`docker-compose.yml`) and one new migration (`NNNN_provider_<key>.sql`, numbered above
     every earlier migration). These three must be **exactly** what the templates write. The
     gate runs the templates as they were in the commit before, and compares; the migration's
     random ids are the only part allowed to differ;
   - contain only plain files: no executable bit, no symbolic link, no submodule, and no merge
     commit.

   The one exception is `adapters/demosite/push_check.txt`, the text file
   `make check-ai-push` writes to prove pushing works. A commit with only that file passes.

   The gate in use is the one already on this device, not the one being pulled, so new commits
   cannot change the rules they are checked by. The AI may not change `courier-ai-repair/` at
   all, so the templates it is compared against were always written by a person.

   If a commit is refused, **nothing is pulled**; what is running stays as it was. The update
   prints the reasons and then waits without asking again. A person looks at the commits and
   then either:
   - takes them as they are: `infrastructure/auto-update.sh --approve` (the checks below still
     run), or
   - reverts the commit on GitHub and then runs `--approve`, which takes the commit and its
     revert together.

2. **The checks** (`make check-update`, now the default `AUTO_UPDATE_CHECK`). Every test
   must run: **a skipped test counts as a failure**, so a deployment is never checked by less
   than the whole suite.
   - `make test-contracts` on the host. These tests are written by people; the AI cannot
     change them, and the topology it adds was checked against the template in step 1.
   - `make up-deps` makes sure PostgreSQL, RabbitMQ and Redis are running. Containers that
     already run unchanged are left alone.
   - **The SDK's broker tests on the host** (`deploy_gate.py`, `host_tests`):
     `test_worker_integration.py` (44 tests together with the next two; the worker against the
     real RabbitMQ, with the Engine's account from `.env`), `test_sessions.py` and
     `test_resume_lease.py` (the Redis session store). They need the network and `.env`, so
     they cannot run in the sandbox. They are safe on the host because they import nothing the
     AI may change:
     - the SDK, `tests/conftest.py` and the test files themselves are outside what the gate
       allows;
     - the integration test starts the `dummy` adapter as a worker, so `dummy` is
       **protected**: the AI may never change it (`guard.PROTECTED`). The repair service
       refuses such a task up front, and the gate refuses such a commit.
     - The Redis address comes from `REDIS_PASSWORD` and `REDIS_HOST_PORT` in `.env` (the
       Compose defaults otherwise). If RabbitMQ or Redis does not answer, tests skip, and that
       fails the check.
   - **The adapters' checks inside the bubblewrap sandbox** (`deploy_gate.py`, `check`):
     `ruff format --check`, `ruff check`, `mypy` and `pytest`, which runs every other adapter
     test (412 at present), including every test the AI wrote. The sandbox works on an export
     of the tracked files (`git archive`). It has no `.git`, no `.env`, no worker tokens, no
     untracked files, no network and an empty environment. `courier-adapters/.venv` (built
     from the lock file, which the AI may not change) is mounted read-only. Without
     bubblewrap the check fails, and nothing is deployed.

3. **Deploy** as before: `make deploy`. The adapter code then runs in its worker container,
   which is where it is meant to run.

### Tested

- `courier-ai-repair/tests/test_deploy_gate.py`, 25 tests:
  - a new courier made by the templates passes (with and without a login);
  - a repair of one adapter passes, including a fixture it deletes;
  - refused:
    - `privileged: true` added to the worker service;
    - a `DROP TABLE` added to the migration;
    - a change to the `Makefile`, `tests/conftest.py`, `pyproject.toml`, `adapters/india.py`
      or `auto-update.sh`;
    - two adapters in one commit;
    - an executable file or a symbolic link;
    - a merge commit;
    - a commit recognised only by its `Repair-Task:` line;
    - a second new-courier scaffold for a key whose adapter was deleted;
    - any change to the protected `dummy` adapter;
  - a person's commit may change anything;
  - the self-check file passes only on its own;
  - the sandboxed check passes on the real adapters, fails on a failing test, and a planted
    test can see neither `.env`, `.git` nor the host's environment;
  - a skipped test fails the sandboxed check;
  - the repair service refuses a task for `dummy` (`tests/test_service.py`).
- The broker tests on the host: 44 passed, none skipped, against the running RabbitMQ and
  Redis. With Redis pointed at a closed port, three tests skipped, and the check failed as it
  should.
- The gate passes all 25 commits the AI repair service has made on `main` so far.
- `auto-update.sh` was tested in a scratch clone with a local bare repository standing in for
  GitHub:
  1. a scaffolded new courier was gated, merged, checked in the sandbox (20 s) and deployed;
  2. an AI commit that also added a `check-update` target to the Makefile was refused, nothing
     was pulled, and the next look stayed quiet;
  3. a person's revert followed by `--approve` took both commits;
  4. an AI test that looked for `RABBITMQ_WORKER_PASSWORD` failed in the sandbox (the
     variable was set on the host), so nothing was deployed;
  5. with the broker tests added: an AI commit to `dummy` was refused. After a person
     reverted it, removed the planted test and ran `--approve`, the broker tests (on the host)
     and the sandboxed checks passed and the update deployed.
- `make check-update` on the owner's checkout: contracts 99 passed, broker tests 44 passed,
  sandbox 412 passed. Nothing was skipped and no running container was recreated.

### Limits

- The gate recognises the AI's commits by their author and the `Repair-Task:` line, so anyone
  who can push to `main` can make a commit look like a person's. Push access to `main` is
  therefore what has to be trusted. GitHub branch protection or signed commits would make
  that stronger.
- `make deploy` builds images from the merged tree on the host. Docker builds run the
  Dockerfiles, which the AI cannot change, and not the adapter code.
