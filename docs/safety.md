# Safety work and bug fixes after the first review (S1 to S4, B1 to B5)

> Since removed (2026-12-07): the human interface (the web page at port 8088) is gone; the system is a server only, and challenges are listed and answered through the API (`GET /v1/interventions`, `POST /v1/interventions/{id}/response`).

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
   - takes them as they are: `infrastructure/auto-update.sh --approve COMMIT`, with the commit
     the refusal printed (the checks below still
     run), or
   - reverts the commit on GitHub, lets the update look again (`--once`, or the next round:
     it refuses the range again, shows the commit with its revert and prints a new commit to
     name), then runs `--approve` with that commit, which takes them together.

   `--approve` takes exactly what was refused and shown (bug fixes 4a): it approves nothing if
   the commit named is not the one the last refusal printed, or if GitHub or this checkout has
   moved since; the next look shows it all again.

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
       port's Compose default otherwise; the password has none since bug fixes 6d, and
       without one the check fails). If RabbitMQ or Redis does not answer, tests skip, and that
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

## S2: the guard, the agent's network and the sandbox hold

The review found five holes (findings 3, 4 and 5, and two medium ones). Each one was shown to
work first, then closed.

### The guard could be talked around (finding 3)

- **Through modules.** `typing.sys.modules['os']` reached a forbidden module through an
  allowed one. Now, of an imported module, only its public names may be used:
  - nothing that is itself a module (`typing.sys`, `re.enum`, `json.decoder`), unless that
    module may be imported directly;
  - no private name (`httpx._transports`, `from httpx import _client`) and no `import *`;
  - nothing that evaluates text as code (`typing.get_type_hints`, `typing.ForwardRef`,
    `dataclasses.make_dataclass`);
  - nothing assigned to or deleted from a module or what it holds
    (`httpx.AsyncClient.send = ...`).

  For `os`, `re`, `typing`, `datetime`, `json`, `dataclasses`, `base64`, `pathlib`,
  `urllib.parse` and `httpx`, the guard imports the module itself to see whether a name is a
  module. For `bs4`, the SDK and the adapters it goes by a list of module names.
- **Through an address put together at run time** (`"https://" + "evil" + ".example"`).
  Reading the code cannot catch this, so it is now caught where the request is made:
  - an adapter may make no HTTP client of its own (`httpx.AsyncClient()`, `httpx.get`,
    `new_client`, `type(client)()`; naming a class in a type annotation is fine). Its
    requests all go through `ctx.http()`;
  - in a running worker, every client `ctx.http()` makes obeys **the fence**
    (`courier_adapter_sdk/fence.py`, installed by `run()`). It allows only:
    - the hosts written in the adapter's own files, which are the hosts the guard approved;
    - the host the operator set in `<KEY>_BASE_URL` (only that variable since 5a), such as
      `demo-site` in Docker.

    Anything else raises `AddressRefused` (error class `INTERNAL`, not retried). Client
    options that would go around the fence (`proxy`, `mounts`, `uds`) are refused, and a
    transport the adapter brings is checked too. The fence cannot be swapped once installed,
    and adapter code cannot reach it: the guard allows no private name, no assignment to a
    module, and not the module itself.

### The browser did not check redirect hops (finding 4)

Playwright's request filter sees only the first address of a navigation. A test showed that
Chromium follows a redirect without asking it, even when the redirect is answered through the
filter. So a courier page could redirect the agent's browser to the Engine's internal API, the
broker or a cloud metadata address.

Now Chromium is started with a proxy on this machine (`FenceProxy` in
`ai_repair/agent/net.py`), and **every connection** the browser makes goes through it:
redirect hops, WebSockets, and this machine's own addresses (Playwright adds `<-loopback>`).
The proxy refuses anything inside this machine or a private network, except the exact local
origin the operator approved. What it refused is shown to the agent like other refused
requests.

### DNS rebinding, and a lookup cached for the life of the process (finding 5)

`_resolves_local` asked the name server once and cached the answer for good, and the request
then resolved the name again. A name could answer with a public address when checked and
`127.0.0.1` when connected to. Now:
- nothing is cached;
- `Net.connect_address` resolves the name **when connecting**, refuses it if any of its
  addresses is inside, and the connection goes to exactly the address that was checked. TLS
  still checks the certificate against the name.

The agent's HTTP client and the trial run (`checked_transport`), the browser's proxy and the
worker's fence all connect this way.

### A login over 60 characters reached the model

The page description cut each form field to 60 characters (addresses to 160 or 300, a form
post to 1,500) *before* login values were replaced by their placeholders, so the cut-off part
of a long login no longer matched and went to the model. Now:
- `hide` also replaces every piece of a login value 6 characters or longer, wherever a
  shortened line cut it;
- a password field never shows its content to the model, only "(filled in)".

### The sandbox had no limits

Everything the sandbox runs now starts under `prlimit`:
- 4 GiB of memory per process;
- 256 MiB as the largest file written;
- 1,024 open files;
- no core dumps;
- at most 1,024 new processes and threads beyond what the user runs already, so a fork bomb
  stops there.

`/tmp` (512 MiB), `/home` (64 MiB) and `/run` (16 MiB) are memory file systems of a fixed
size. Without `prlimit`, the sandbox refuses to run anything.

### Tested

- **Guard** (`tests/test_guard.py`): 24 ways around the module rules are refused, while public
  names and type annotations stay allowed and a test may still use `httpx.MockTransport`. All
  56 files of the adapters that exist today pass as repairs under the new rules.
- **Worker fence** (`courier-adapters/tests/test_fence.py`, 9 tests, against a real local
  server):
  - the adapter's own local origin is reached; another local port and the metadata address
    are refused;
  - an address put together at run time is refused;
  - a name that is public when looked at and local when connected to is refused (it was
    resolved again at connecting);
  - the operator's `demo-site` is reached;
  - a transport the adapter brings is checked, and `proxy=` is refused;
  - the fence cannot be replaced.
- **Agent network** (`courier-ai-repair/tests/test_net_fence.py`, 8 tests):
  - DNS rebinding is refused for the HTTP client and for the agent's `http` action;
  - in the real browser, redirects to another local port, to `localhost` and to
    `169.254.169.254` are refused at the hop, and the internal page never appears;
  - the proxy refuses what the net refuses;
  - a 184-character token cut at 60, at 300 and in the middle leaves no 6-character piece.
- **Sandbox** (`tests/test_sandbox_limits.py`, 6 tests, in the real sandbox):
  - memory, file size, `/tmp` size, processes (a thread bomb stops) and open files each hit
    their limit;
  - without `prlimit` the sandbox refuses to run.
- **Suites:**
  - AI service: 244 passed;
  - adapters: 465 passed;
  - end-to-end: 53 passed, with real workers started through `run()`, so with the fence in
    force.
  Nothing was skipped.
- **On the owner's Docker stack**, rebuilt with S2:
  - one lookup per courier through the public API: all eleven answered (DELIVERED),
    including the three behind a login and the two API couriers;
  - inside the demosite worker container, the fence reached `demo-site` and refused
    `engine:8081`, `rabbitmq:15672`, `169.254.169.254` and `example.com`;
  - `make check-ai` in the rebuilt AI container passed: the sandbox under its limits, and the
    browser through the proxy. The container is still in dry-run.

### Limits

- The AI container ran with `seccomp=unconfined` and `apparmor=unconfined`, which
  bubblewrap needs to create its namespaces inside Docker. Tightened in S2b, below.
- The fence holds adapter *code* to its hosts; it does not stop a worker container from
  being reached by others on the Compose network. Per-adapter broker accounts come in S3.
- Static parts of a page (scripts, styles, pictures) may still come from public hosts the
  courier did not name. That is how ordinary pages load, and it never reaches inside.

## S2b: what runs untrusted gets a kernel filter, and the AI container a profile

After S2 the AI container still ran with Docker's seccomp filter switched off
(`seccomp=unconfined`) so that bubblewrap could create its namespaces. Looking closer found
three more things:

- **Chromium's own sandbox was never on.** Playwright starts Chromium with `--no-sandbox`. Its
  sandbox cannot be switched on here: it fails on this host (Ubuntu's AppArmor restricts user
  namespaces) and inside the container alike. So pages from courier websites were rendered
  with no filter at all. (An earlier answer of mine said Chromium filtered its renderers
  itself. That was wrong.)
- **Any process of the container's user could read the service's tokens** in
  `/proc/1/environ`: a browser taken over by a page, for example. A private `/proc` for the
  sandbox was impossible inside Docker.
- **No init in the container.** Orphaned `bwrap`, `git` and `chrome-headless` processes stayed
  behind as zombies under the service (18 after a few checks). With the new process limit they
  would one day have stopped the service from starting anything.

### What changed

1. **A seccomp filter of our own** (`courier-ai-repair/ai_repair/seccomp.py`), built as a
   classic BPF program, so no library is needed. It refuses, with "Operation not permitted":
   - reading or steering other processes (`ptrace`, `process_vm_readv`/`writev`, `kcmp`,
     `pidfd_getfd`);
   - kernel keyrings, BPF, `userfaultfd`, `perf_event_open`, `io_uring`;
   - new namespaces and mounts (`unshare`, `setns`, `mount`, `pivot_root`, `chroot`, the new
     mount API, and `clone` with namespace flags);
   - kernel modules, `kexec`, reboot, clock, swap, quotas, `syslog`, `personality`, and other
     administration.

   `clone3` gets "not implemented", so the C library falls back to `clone`, which is checked.
   A call of another architecture (32-bit on a 64-bit machine, x32) kills the process; that
   is the classic way around such filters. The syscall numbers for x86_64 and aarch64 are
   checked against the kernel headers in the tests.
2. **The sandbox applies it** (`bwrap --seccomp`), after building the sandbox and before
   starting the AI's code, for that code and everything it starts. Ruff, mypy, pytest,
   threads and subprocesses all work under it.
3. **The browser runs inside bubblewrap too** (`contained_chromium` in `agent/browser.py`):
   - under the same filter;
   - with the file system read-only, except `/tmp` (its profile) and `/dev`;
   - with the home folder hidden (only the browser's own folder is put back);
   - in a PID namespace with a `/proc` of its own, so it sees neither the service nor the
     Playwright driver nor their environment.

   The network is shared, so every connection still goes through `FenceProxy`.
4. **The service keeps to itself.** At start it makes itself non-dumpable
   (`PR_SET_DUMPABLE 0`, `keep_to_itself` in `sandbox.py`). The kernel then refuses other
   processes of the same user access to its memory and `/proc/<pid>/environ`.
5. **The AI container** (`infrastructure/docker-compose.yml`):
   - `seccomp=./seccomp/ai-repair.json`: Docker's default profile plus exactly the calls
     bubblewrap needs (`clone` with namespace flags, `unshare`, `mount`, `umount2`,
     `pivot_root`). Everything else the default refuses stays refused. It is generated from
     a vendored copy of Docker's profile by `infrastructure/seccomp/make_ai_profile.py`
     (see the README there);
   - `systempaths=unconfined`: Docker's masks over parts of `/proc` stop any new `/proc`
     from being mounted. Without them, bubblewrap gives the sandbox and the browser their
     own. The unmasked kernel files are root-only, and the container's user has no
     capabilities;
   - `init: true`: Docker's small init (tini) reaps orphaned processes;
   - `mem_limit: 6g` and `pids_limit: 1024` (`AI_REPAIR_MEM_LIMIT`, `AI_REPAIR_PIDS_LIMIT`).

### Tested

- `courier-ai-repair/tests/test_seccomp.py`, 9 tests:
  - the syscall numbers match the kernel headers, for x86_64 and aarch64;
  - a small BPF interpreter runs the filter. Ordinary calls and threads are allowed; the
    listed calls get EPERM; `clone3` gets ENOSYS; `clone` with `CLONE_NEWUSER` or
    `CLONE_NEWPID` gets EPERM; an i386 call or an x32 call is killed;
  - in the real sandbox: `keyctl`, `io_uring_setup`, `bpf`, `userfaultfd`, `ptrace`,
    `perf_event_open` and `unshare` are refused, while threads and subprocesses work;
  - a non-dumpable process's environment cannot be read by another process of the same
    user;
  - the browser renders a page with JavaScript, every Chromium process is under the filter
    and in its own PID namespace, and nothing is left running afterwards;
  - the container's profile differs from Docker's only by the one added rule, refuses
    `keyctl`, `bpf`, `io_uring_setup`, `userfaultfd`, `kexec_load`, `init_module` and
    `setns`, and is exactly what the script writes.
- **Suites:** AI service 253 passed, none skipped. `make check-update` passed (it runs the
  adapters' checks in the filtered sandbox).
- **On the owner's Docker stack**, with the AI container rebuilt and restarted:
  - Docker applied the profile (seccomp mode 2; it was 0 before) with the memory and
    process limits;
  - `/proc/1/environ` of the service could no longer be read by another process of its
    user;
  - with the profile, bubblewrap works, while `keyctl` and `io_uring_setup` are refused at
    container level;
  - all 8 Chromium processes ran under the filter, in their own PID namespace; the sandbox
    has its own `/proc`;
  - `make check-ai` passed: sandbox, browser, GitHub and model;
  - no zombie processes remained afterwards.

### Limits

- **AppArmor stays `unconfined`** for the AI container. Docker's default AppArmor profile
  forbids every mount, so bubblewrap cannot work under it. A profile of our own would have to
  be loaded into the host's kernel with `sudo apparmor_parser`, which this project does not
  do on its own. The seccomp profile, the filter inside and the dropped capabilities are the
  defences instead. (Since bug fixes 7d there is such a profile, used once the owner loads it.)
- **The host kernel is still the boundary.** Every layer here narrows what code can ask of
  it, but a bug in an allowed call stays exploitable. Keep the host's kernel updated.
- The `bwrap` parent of the browser runs without the inner filter; it only starts Chromium
  and waits. It is under the container's profile.

## S3: one RabbitMQ account per worker

### The problem

All workers connected with one shared RabbitMQ account (`adapter_worker`), which could read
the queues of *every* adapter. The Engine accepted a worker event without asking who sent it.
So any one worker (a broken adapter, or one the AI wrote and a page talked into misbehaving)
could:

- read every other courier's jobs, which hold the users' tracking numbers;
- publish a result for any job of any courier, for example a forged "DELIVERED".

### What changed

1. **An account per worker** (`infrastructure/worker-accounts.sh`, `make worker-accounts`):
   - each `adapter-<key>` service in `docker-compose.yml` gets the account `adapter-<key>`;
   - its password is random, made once, and kept only in
     `infrastructure/worker-accounts/<key>.env`. That file has mode 600, is not in Git and is
     never printed. Compose hands the worker its broker URL from it;
   - the password reaches RabbitMQ on standard input, never on a command line;
   - the account may read only `adapter.<key>.jobs`, `.resume` and `.control`;
   - it may write only to `courier.events`, and there, through topic permissions, only with
     `job.started.v1`, `job.result.v1` and `job.intervention_required.v1`;
   - it may create nothing;
   - every run makes the broker match the files again, including after a reset of
     RabbitMQ's volume. It also removes the old shared account and the accounts of workers
     no longer in the Compose file;
   - `make up`, `make up-ai` and `make deploy` run it before the workers start
     (`make check-update` did too until 5a: it now changes no account before the checks pass);
   - the scaffold gives workers the AI adds the same `env_file`.
2. **The sender is checked twice:**
   - the SDK stamps each event with its account as `user_id`. RabbitMQ refuses a message
     whose `user_id` is not the publishing connection's own, so no worker can claim another's
     name;
   - the Engine (`Sender`, `sender_may_report` in `services/events.rs`) maps `user_id` to an
     adapter. Before the event touches the inbox, it rejects one whose `adapter_key` is not
     the sender's, or whose job does not belong to the sender's courier;
   - an event naming no known account is parked in `engine.events.dlq`;
   - the Engine's own account, which the end-to-end tests run workers with, is not limited to
     one adapter. It can already do everything in the vhost.
3. **The shared account is gone:** removed from `definitions.template.json` and
   `entrypoint.sh`, and deleted from the running broker by the script.
4. **`verify-deps` passes passwords on standard input.** Before, it put the administrator's,
   the Engine's and the workers' passwords on the `docker exec` command line, where any
   user of the host could read them in the process list while the check ran. It now checks
   each worker account's password, rights and topic rights exactly, and that no other
   account has rights in the vhost.

### Tested

- **Engine:**
  - a result from the job's own adapter account completes it;
  - another adapter's account is refused both in its own name and posing as the right
    adapter, and the refused message takes up no inbox id, so the genuine one with the same
    message id still counts;
  - account names are parsed strictly;
  - on the real broker, a valid event with no `user_id` is parked.
  - Suite: 216 passed.
- **SDK, on the real broker, with the dummy worker's own account:**
  - it cannot read demosite's jobs or resume queue, or `engine.events`;
  - it cannot publish jobs, or events with any other routing key;
  - a message claiming `adapter-demosite` is refused by RabbitMQ (PRECONDITION_FAILED);
  - it cannot create queues or exchanges;
  - the old shared account no longer logs in.
  - Suite: 466 passed, none skipped.
- **Other suites:** AI service 253 (scaffold), end-to-end 53, `make check-update`; all
  passed, none skipped.
- **On the owner's Docker stack:**
  - `make deploy` created 11 accounts and removed `adapter_worker`;
  - `make verify-deps` passed;
  - each worker is connected with its own account, with no restarts;
  - one lookup at every one of the 11 couriers was delivered;
  - **the attack, live:** with the demosite worker stopped and a demosite job queued, the
    dummy worker's account published a forged DELIVERED result for it. In its own name, the
    Engine rejected it ("reported on a job that is not its own"). Posing as demosite, the
    Engine rejected it ("in the name of another adapter"). With demosite's `user_id`,
    RabbitMQ refused it. The job stayed QUEUED. When demosite's worker came back, its genuine
    result completed the job and the shipment showed DELIVERED. The two forged messages were
    left in `engine.events.dlq` as evidence.

### Limits

- A worker still sees every job of its *own* courier. That is its work.
- `RABBITMQ_WORKER_USER` / `RABBITMQ_WORKER_PASSWORD` are still in `.env` and `.env.example`.
  Nothing uses them now except the script, to find the old account and remove it. They can
  be deleted from `.env` by hand.

### Follow-up: CI, leftover test queues, parked events

**CI failed on the S3 commit** (Container stack, Infrastructure and Adapters). My live test
had run on a broker the Engine had already set up, which hid three gaps. Each was
reproduced in a fresh clone with an empty broker before fixing:

- **Container stack:** on an empty broker, `courier.events` does not exist until the Engine
  starts, and RabbitMQ refuses topic permissions on an exchange that does not exist, so
  `make worker-accounts` (inside `make up`) failed. RabbitMQ now creates that one exchange
  at boot from `definitions.template.json`, exactly as the Engine declares it (a test
  compares the two).
- **Infrastructure:** CI never created the accounts, so `verify-deps` found none. CI now
  runs `make worker-accounts` first.
- **Adapters:** the broker test needed the accounts and the Engine's queues, and no Engine
  runs in that job. `make test-adapters` now creates the accounts. The test declares the
  queues from the same contract when no Engine has done so yet, rather than skipping.

The replay in the clone then passed all three jobs, `make smoke` included.

**Leftover test queues.** The broker held 13 sets of test queues and exchanges (about 290
objects) with no consumers. There were two causes:

- the SDK's broker tests and the end-to-end suite delete their private topology only at
  the end of a run, so a run that was killed (timeout, Ctrl+C) left everything behind
  (`test-…` twice, `e2e-…` once);
- the hand-run test stacks keep their queues when stopped (`manual`, `systest…`, `mtest`,
  `teststack`).

What changed:

- both suites now put their start time in the prefix (`test-<time>-<hex>.`,
  `e2e-<time>-<hex>.`);
- each run first deletes its own suite's topologies that are older than an hour and have no
  consumers;
- the existing leftovers were removed once, after checking each had no consumers. The 4
  messages in them came from interrupted tests.

The hand-run stacks' databases were not touched.

**Parked events were invisible.** Nothing consumes `engine.events.dlq`. Before, the only
trace of a refused event was one warning at the time of the refusal; a worker that lost its
account, for example, would have failed quietly.

What changed:

- the Engine counts the queues the topology marks `consumer: none` every minute
  (`watch_parked` in `messaging/broker.rs`);
- it logs a warning whenever the count grows;
- `/readyz` reports whether there are any as `events_parked` (audit 2026-12-04 L6: only true
  or false, as the answer needs no key; the count is in the warning). The Engine stays "ready", because
  everything else still works.

Tested:

- the broker test sees the count rise to 3 and return to 0 when the queue is emptied;
- on the Docker stack, `/readyz` shows `"parked_events":2`: the two forged results of the
  S3 attack test, still kept as evidence.

**Suites:** Engine 216, adapters 467, end-to-end 53, and `make check-update`. All passed,
none skipped, no warnings. Afterwards the broker held only the 38 real queues.

## Bug fixes from the first review (B1 to B5)

### B1: "not delivered" was read as delivered

`adapters/india.py` maps a courier's own words to a status. Text such as "Not delivered",
"Shipment yet to be delivered" or "Delivery attempted - customer not available" matched the
word *delivered* and became `DELIVERED`: the worst wrong answer the system can give.

What changed (`status_code` and its patterns):

- "not yet / yet to be / to be delivered" reads as out for delivery or in transit, never
  delivered;
- undelivered now also covers undeliverable, non-delivery, delivery attempt / failed /
  unsuccessful / exception, attempted / failed / unsuccessful delivery, and a negation within
  four words before "deliver";
- any other negated text ("Shipment not picked up", "Not dispatched", "Booking not
  confirmed", "Not received at Salem hub") is no longer guessed at: the courier's own text is
  passed on unmapped, so a person (or the AI) maps it, instead of the system inventing a
  status;
- apostrophes are removed before matching ("wasn't", "couldn't").

Tested: `test_a_negation_never_reads_as_delivered` and
`test_other_negated_wording_is_left_for_a_person` in `tests/test_india_helpers.py`.

### B2: one bad answer stopped a worker's queue

When the adapter's outcome broke the message contract (for example more than 1,000 events),
publishing raised `ValidationError`. The message was neither acknowledged nor rejected, so it
held a prefetch slot until the connection closed; enough of them and the worker took no more
jobs, while the job itself never finished.

What changed (`courier_adapter_sdk/worker.py`, `_run`):

- a `ValidationError` while publishing is logged as `outcome_breaks_contract` (field paths
  and error types only, never values), the job's session is deleted, and the Engine is sent a
  `FAILURE` of class `INTERNAL`, not retryable, naming the fields;
- any other unexpected error rejects the message, which goes to the dead-letter queue;
- either way the slot is freed.

Tested: two tests in `tests/test_worker_concurrency.py` with an adapter that returns 1,001
events: the job fails cleanly and the worker's slots come back.

### B3: a courier could stay "building" for ever

A new courier stays `building` until its adapter's migration is applied. If the AI published
the adapter but the automatic update never deployed it (not running, or its checks failing),
nothing changed it, and no new build task could open for that courier.

What changed (`services/onboarding.rs`, `open_build_tasks`): a courier still `building`
whose published `new_provider` task finished more than `DEPLOY_WAIT_HOURS` (6) ago, with no
adapter, is marked failed. The reason names the commit and says what to check (the automatic
update) and how to retry (`admin retry-provider <code>`). If the adapter is deployed later,
its migration still makes the courier live.

Tested: `a_published_adapter_that_is_never_deployed_does_not_keep_the_courier_building` in
`tests/onboarding.rs`.

**Replaced by S4 (below).** Once a person reviews every adapter, a fixed limit would fail
couriers whose pull request is simply waiting. The 6-hour limit was removed at the owner's
choice; a pull request closed without merging now fails the courier instead.

### B4: released migrations were rewritten

sqlx stores a checksum of every applied migration and refuses to start when a file changed
afterwards. Earlier commits (bbc48b1, 719e46e) rewrote released migrations. Databases created
before them can no longer be migrated.

What changed:

- `infrastructure/check-migrations.sh BASE [HEAD]` refuses any change, removal or rename of a
  migration that exists at BASE, and requires new ones to be named `NNNN_*.sql` with a number
  above BASE's highest. `make check-migrations` compares with `origin/main`; the Engine job in
  CI compares with the commit before the push (or the PR's base) and fetches the full history
  for that;
- `courier-engine migrate` (and the Engine's start) now explains a `VersionMismatch` or
  `VersionMissing`: what happened, and how to repair (restore the file from git history, or
  create a test database anew).

Tested: the script refuses bbc48b1 and 719e46e and passes f950bf4; the message was checked on
an old database, which was left unchanged.

### B5: one session-store account and one session key for all workers

Every worker logged in to Redis as the default user, with full rights, and all shared one
`WORKER_SESSION_KEY`. Sessions hold the cookies of courier logins, so any worker could read,
decrypt or overwrite every courier's sessions. Redis also ran as root inside its container,
and its health check put the password on the command line.

What changed:

- `infrastructure/worker-accounts.sh` now also gives every worker a Redis account
  `adapter-<key>`, limited to `courier:session:<key>:*` and `courier:resume:<key>:*` and to
  the commands the SDK uses (`get set del exists eval evalsha ping client|setinfo`; since bug
  fixes 6d `watch unwatch multi exec` in place of `eval evalsha`), and a
  session key of its own. Both go into `infrastructure/worker-accounts/<key>.env` next to its
  broker URL; Redis gets only SHA-256 hashes, in `redis-users.acl`;
- `make up-deps` writes the files before Redis starts (`worker-accounts.sh --files`); the
  full run loads them with `ACL LOAD`;
- Redis starts as `redis-server` (so as the `redis` user) with the ACL file; the health
  check passes the password through `REDISCLI_AUTH`;
- the Compose file no longer gives workers `WORKER_SESSION_STORE_URL` or
  `WORKER_SESSION_KEY`; every worker waits for Redis; the scaffold writes new workers the
  same way;
- `make verify-deps` checks that each worker can log in and is refused another courier's key.

Tested: `test_a_workers_session_store_account_reaches_only_its_own_keys`; on the Docker
stack, every worker's login works and another courier's key gives `NOPERM`.

Waiting sessions in Redis were lost when it was recreated; those lookups restart and ask
again (`SESSION_LOST`), as designed.

### Checked

- Engine 217, adapters 493, AI service 253, end-to-end 53, `make check-update`,
  `make check-migrations`: all passed, none skipped;
- the CI jobs replayed in a fresh clone with fresh services (Infrastructure, Adapters,
  Container stack), where no account file existed yet;
- one lookup at each of the 11 couriers on the Docker stack: all `DELIVERED`.

## S4: the AI proposes, a person merges, this machine pulls only what was merged

The AI repair service pushed its work straight to `main`, and the automatic update pulled
and deployed anything that passed the gate and the sandboxed checks. The model reads
courier web pages and API answers, which are not trusted: a page written to steer it
(prompt injection) could make it write code that keeps every rule the gate checks and still
does harm, for example an adapter that reports wrong statuses. No person had to look at it.

What changed:

- **The service opens a pull request** (`ai_repair/service.py` `_propose`,
  `ai_repair/github.py`). Its commit goes to a branch of its own, `ai-repair/<task>-<time>`;
  `Workspace.push` refuses the base branch and is never forced, so an existing branch is
  never replaced. The pull request says the code was written by a model that read untrusted
  pages, and shows the model's summary in a code block: GitHub renders no mention (which
  would notify someone), link or image in it. The replay-on-a-moved-main loop is gone;
  GitHub shows conflicts on the pull request.
- **A closed pull request is reported** (`__main__.py` `report_closed_pull_requests`). Every
  `AI_REPAIR_REVIEW_CHECK_S` (300 s) the service lists its closed, unmerged pull requests
  and tells the Engine (`POST /internal/v1/repairs/{id}/not-merged`, repair token only).
  The Engine (`repairs::not_merged`) marks the task failed and audits `repair.not_merged`;
  a courier being built from it becomes `failed` (`admin retry-provider` starts again). The
  pause before another repair of that adapter counts from the close, so a turned-down fix
  is not proposed again at once. Telling the Engine twice changes nothing.
- **No time limit while a person reviews.** The 6-hour limit of B3 was removed (owner's
  choice): a courier stays `building` as long as its pull request is open.
- **The automatic update pulls only merged pull requests** (`deploy_gate.not_merged`, run by
  `auto-update.sh` before the existing gate). Every new commit on `main`, whoever made it,
  must belong to a pull request merged into `main`, and not merged by the AI service's own
  account (`AUTO_UPDATE_AI_LOGIN`). A commit pushed straight to `main` is not pulled; a
  person looks and runs `auto-update.sh --approve COMMIT`. If GitHub cannot be asked, the update
  tries again later instead of refusing. The deploy gate and the sandboxed checks still run
  after it.
- `make check-ai-push` now pushes a test branch and opens a pull request, then closes it and
  deletes the branch.

New settings: `AI_REPAIR_BRANCH_PREFIX` (`ai-repair/`), `AI_REPAIR_REVIEW_CHECK_S` (300),
`AI_REPAIR_GITHUB_API_URL`; on this machine `AUTO_UPDATE_GITHUB_TOKEN` (read-only, needed for
a private repository), `AUTO_UPDATE_AI_LOGIN`, `AUTO_UPDATE_GITHUB_REPO` (default: from
`origin`), `AUTO_UPDATE_REQUIRE_PULL_REQUEST` (`false` only for a repository not on GitHub).
`AI_REPAIR_PUSH_BRANCH` now names the branch pull requests are opened against.

What only the owner can set on GitHub (nothing in this repository can enforce it):

- the AI's token: fine-grained, this repository only, **Contents** and **Pull requests**
  read and write, nothing else;
- a rule on `main` that **requires a pull request before merging**, with no bypass. Without
  it the token could still push to `main`; the service never does, and the automatic update
  would refuse such a commit, but GitHub itself would accept it.

Tested:

- service: the work lands on its own branch and `main` is untouched; the pull request's
  text; a summary with a mention, an image and backtick runs stays plain text; `main`
  moving meanwhile does not matter; the base branch is never pushed to or deleted and an
  existing branch is never replaced; a token without the right fails the task and says
  where the work is; a dry run pushes and opens nothing (`tests/test_service.py`);
- client, watcher and gate (`tests/test_pull_requests.py`): the token is only in the
  header and never in an error; only the service's closed, unmerged pull requests are
  reported, once each; a direct push, a merge into another branch and a merge by the AI's
  account are refused; GitHub being down gives exit status 3;
- Engine: a courier waits 30 days for review and stays `building`; a closed pull request
  fails it with the link, only with the repair token, once; a closed repair pauses before
  the next (`tests/onboarding.rs`, `tests/repairs.rs`);
- `auto-update.sh --once` against a stand-in GitHub API and a local "GitHub" repository: a
  direct push is refused and nothing is pulled; GitHub down means "try again later"; a merge
  by the AI's account is refused; a merge by a person is pulled and deployed.

## Bug fixes 2: the open findings of the first review

The first review (items 1 to 12) was checked against the code after S4; these were still
open or had come back.

1. **Our own errors locked users' logins.** The SDK reported every refusal by the Engine
   (worker token rejected, no resolver, no credential reference, an answer fetch refused) as
   `AUTH_INVALID`, and the Engine marks a login refused on `AUTH_INVALID`, which stops every
   lookup with it until a new login is stored. `CredentialDenied` is now `INTERNAL`; only an
   adapter's own `AuthInvalid` (the courier said no) is `AUTH_INVALID`.
2. **Retries and resumes skipped the checks of a new lookup.** The retry scheduler
   (`retry_scheduler::open_one`) now closes a job as FAILED when its courier or adapter was
   switched off (`INTERNAL`), or the courier refused the stored login meanwhile
   (`AUTH_INVALID`, without signing in again); it holds a retry while the adapter is under
   repair. An answer to a challenge for such a lookup is refused with 409
   `lookup_cannot_continue` and not stored (`interventions::submit`).
3. **The repair pause lifted when the pull request was opened.** A repair proposed in a pull
   request now pauses its courier's lookups until the pull request is merged (plus
   `DEPLOY_GRACE_MINUTES`, 15, for the update to deploy it) or closed. There is no limit while
   it waits for review (owner's choice); a task nobody works on still pauses at most 6 hours.
4. **A merged but never deployed courier waited for ever.** The service now also reports
   merged pull requests (`POST /internal/v1/repairs/{id}/merged`); the Engine records
   `merged_at`. A courier still `building` 6 hours (`onboarding::DEPLOY_WAIT_HOURS`) after the
   merge is marked `failed` with a hint to check `make auto-update`; it goes live by itself
   if the adapter arrives later.
5. **Adapter results.** An event is identified by status, time, description and location
   (`tracking_event_key`, computed in SQL for every insert; migration 0033 recomputes the
   stored keys the same way), so two scans at the same time at two hubs are both kept. Pages
   that list the newest scan first are reversed before sorting (`tables.in_time_order`, also
   demolocker), so same-day scans keep their order. Of several dated tables the one with the
   most rows is the history. "Returned" (final) is read only for a return that ended ("returned
   to shipper/origin/sender/consignor", "RTO delivered") and not after a negation in the same
   clause; any other mention of a return or RTO is passed on as written, for a person to map.
6. **Size.** Evidence is cut by its JSON-encoded size (`MAX_EVIDENCE_BYTES`), not characters.
   A result over the message limit first drops the page (a SUCCESS keeps a short note, as the
   contract requires a raw_response) and keeps its events; only if it is still too large is it
   replaced by a FAILURE.
7. **Worker robustness.** A failed publish is tried once more on a fresh channel. If the
   broker refuses again while the connection is up, only that job's message is rejected (to
   the dead-letter queue, where the Engine's retry policy applies) and the other jobs go on;
   a lost connection still rebuilds the session. Before a resume hands the user's answer to
   the courier it is marked used in the session store: a later copy of the same resume reports
   `SESSION_LOST` (the Engine asks again) instead of submitting a one-time code twice. A consume
   channel the broker closed is handled like a lost connection.
8. **Engine schedulers.** The retry and polling schedulers handle each job in its own
   savepoint: one that fails is looked at again later and does not undo or block the batch.
   They lock the providers' rate-limit rows in one order first (`providers::lock_in_order`),
   so they cannot deadlock each other. The outbox relay claims rows with a 60-second lease
   instead of holding row locks while it waits for the broker; an unroutable message (no queue
   bound) no longer ends the batch and is parked after 5 tries (`status = 'parked'`, counted in
   `/readyz` as `outbox_parked`, logged). Once the cause is fixed, set them back to `pending`.
9. **Repairs ran twice.** Each claim gets a token (`claim_token`); the result and the login
   are accepted only with the current claim's `X-Claim-Token`, so a late result of a claim that
   went silent is refused. A task is handed out at most 3 times (`MAX_CLAIMS`), then fails.
   The service retries the "published" report, and a task claimed again first looks for its
   own pull request (`ai-repair/<task>-…`): an open or merged one is reported instead of doing
   the work again; one a person closed fails the task.
10. **The repair login.** `credentials::login_for_repair` uses only the platform's login; for
   a new courier the login of the organization that added it; for a repair the login of an
   organization whose lookups failed with the broken adapter (its failure samples in the 24
   hours before the task). Another organization's login is never used for work it did not ask
   for. An operator's `admin request-repair` without such samples gets only the platform login.
11. **Broken adapters that were never repaired.** NOT_FOUND now carries the page that said so
   (the Engine keeps it as a repair sample when the shipment was found before). demolocker
   looks for "try again later", "blocked" and the like only in the page's message area (title,
   headings, elements marked as a message, or a bare page), and demosite for "not found" only
   in the result area: a word elsewhere on a changed page no longer hides the change. A 400
   from demosite's `/verify` is a lost session only for the site's "expired" page; any other
   is SCHEMA_DRIFT with the page.
12. **A merge by the AI counted as a person's.** With the pull-request check on, the gate
   requires `AUTO_UPDATE_AI_LOGIN`: unset or malformed, it exits 4 and nothing is pulled. The
   AI service's token here is the owner's own account, so the setting is `same-as-owner`: the
   gate then cannot tell the AI's merge from the owner's and says so on every run. Setting a
   bot account's login later gives the strict check.

What the owner must do:

- add `AUTO_UPDATE_AI_LOGIN=same-as-owner` to `.env` (the automatic update pulls nothing
  until it is set);
- on GitHub, in the rule for `main`: require a pull request before merging and turn on **Do
  not allow bypassing the above settings**, so that an admin's token (yours, which the AI
  service uses) cannot push to `main` or merge without the rule.

Tested (each fails without its fix; the key Engine ones were checked by undoing the fix):
`tests/lifecycle.rs` (refused login and switched-off courier on retry, a held retry, one bad
retry or poll in a batch, two events at one time, the relay's lease and parking, `/readyz`),
`tests/interventions.rs` (409 for an answer that cannot continue), `tests/repairs.rs` (the
pause through review, merge and deploy; claim tokens and the 3-claim cap; the repair login of
the right organization), `tests/onboarding.rs` (merged and not deployed: failed, then live),
the SDK (`test_credentials.py`, `test_evidence.py`, `test_worker_concurrency.py`,
`test_worker_interventions.py`, `test_resume_lease.py`, `test_worker_integration.py`), the
adapters (`test_india_helpers.py`, `test_demolocker_adapter.py`, `test_demosite_adapter.py`)
and the AI service (`test_clients.py`, `test_pull_requests.py`, `test_service.py`).

Limits: the pause after a merge assumes the update deploys within 15 minutes; the Engine does
not see the new adapter version before a lookup runs with it. Parked outbox messages are only
counted and logged, nobody is alerted. A repair task's login is found through failure samples,
which are kept for 10 per adapter.

## Bug fixes 3a: adapters and the worker SDK

A review of Bug fixes 2 after it was pushed found that some of its fixes had brought in new
problems. Bug fixes 3 is done in three smaller phases; each is read by an independent
reviewer before it is committed (this one went through four such reviews; each found
something the one before had brought in, and each was fixed before the commit).

1. **Final statuses for parcels still on their way.** "Return to origin initiated", "Return
   to shipper in progress", "Returned to origin - OFD", "Will be returned to shipper" and
   "Return not delivered to shipper" came out RETURNED; "Will be delivered tomorrow",
   "Partially delivered" and "Delivered to courier partner" came out DELIVERED. Both are
   final and stop all lookups. Now (`adapters/india.py`):
   - RETURNED only when the *whole* status is an ended return (`_ENDED_RETURN`: "returned to
     shipper/sender/consignor/seller/vendor", "RTO/RTS/return delivered or completed", "return
     to origin delivered", "return received by shipper", "delivered back to the consignor"),
     with only neutral words before it ("shipment has been", "undelivered -") and only dates,
     times and closing words after it. "R.T.O." is RTO.
   - "Returned to origin" alone is not final: couriers write it while the parcel is still on
     its way back to the origin hub.
   - DELIVERED is not read for a delivery still to come or done in part ("will", "scheduled",
     "partially", "partly", "1 of 2", "(1/2)", "2/3 pieces"; a date such as 25/11/2026 is
     no piece count), nor for one to or at a hub, DC, facility or warehouse, a handover to a
     branch, delivery centre, post office or another carrier, one to the sender's side, or a
     mis-delivery ("Mis-delivered", "Delivered to wrong address").
   - Everything else that mentions a return is passed on as written, for a person to map
     (`admin map-status`), which is never final.
   `tests/test_status_phrases.py` holds the wordings each change must pass: ended returns,
   returns not ended (in progress, future, partial, negated, at a place), deliveries not done,
   and the common wording of the other codes.
2. **One unreadable row hid the history.** `adapters/tables.py` picked the readable table
   and skipped an unreadable one, so a history with one date in a new format was replaced by
   a one-row summary, without an error and without a repair. Now the history is the largest
   table about the shipment; tables of charges (a column named by a whole money word:
   "Amount", "Charges", "GST", not "Branch In-charge"), of forecasts ("Expected date") and
   tables none of whose dates can be read unless most of their rows read like scans (not a
   list of holidays, nor notices mentioning a "transit hub") are left out. If the history, or a table as large as it, has a row that cannot
   be read, that error is raised with the page.
3. **Smaller.**
   - demolocker: a large inline style no longer makes a block page "long", so its message
     in a plain paragraph is read. Menus, headers, footers and scripts still count: a
     redesigned or script-built page is a changed page for the repair, not a maintenance
     page. Comments are not text; the title and headings are read on short pages too.
   - `context.py`: a JSON answer with a lone surrogate ("\ud83d") no longer fails the job (it
     becomes "?"); one nested deeper than 200 levels is kept as text, as a result carrying it
     could not be sent.
   - `worker.py`: jobs whose publishes fail together open one new channel, not one each; the
     old channel is closed after the publish timeout, so other jobs' publishes still waiting
     on it are not cut off.

Tested (each new test fails without its fix): `tests/test_status_phrases.py`,
`tests/test_india_helpers.py`, `tests/test_demolocker_adapter.py`, `tests/test_evidence.py`,
`tests/test_publisher.py`.

Limits: status wording is free text, so these rules decide on the safe side. A clear ended
return with extra words ("Returned to shipper at Mumbai") and "Returned to origin" are passed
on raw and need a mapping once. A holiday list with readable dates and more rows than the
history (none of whose rows reads like a scan) would still be taken as the history, and rows the table finder skips (a date
spanning several rows, an empty cell) are dropped without an error, as before. A block page
whose menu and footer make it long, with its message in a plain paragraph, is schema drift
(a repair that finds nothing to fix) rather than "blocked": the safe side.

## Bug fixes 3b: which pull request is the AI's

1. **A stranger's pull request could pass for the AI's.** The service found its pull requests
   by branch name (`ai-repair/<task>-…`) only, and GitHub lists pull requests from forks too.
   Anyone who can see the repository could open a pull request from their own copy with such
   a branch name and close it, so that the Engine failed the AI's real repair or new courier;
   or leave it open, so that a task claimed again reported it as the AI's proposal. Now:
   - **AI service** (`github.py: GitHub._ours`): a pull request counts only when its branch is
     in this repository (`head.repo.full_name`); one from a fork, or from a fork that was
     deleted, never does.
   - **Engine** (`repairs::merged`, `repairs::not_merged`): a report must name the commit the
     pull request proposed, and only the task's own published commit counts. Any other is
     refused (409 `commit_mismatch`) and audited, and changes nothing; a task reported
     merged is never failed afterwards. This is a second line: the service sends only what
     its own check found, so a mistake there cannot fail or release a task either.
2. **A merge could be missed.** Merges were found in the last two pages of closed pull
   requests; with the service down while many pull requests closed, a merge fell off the
   list and that courier's lookups stayed held for ever. Now the Engine lists the tasks
   awaiting review (`GET /internal/v1/repairs/awaiting-review`, repair token), and the
   service asks GitHub about each task's own commit (`GitHub.pull_request_of`:
   `GET /commits/{sha}/pulls`, this repository's pull requests into the branch only). A
   merged one is reported merged, an open one waits. GitHub does not list a pull request
   closed without merging by a commit that is not on the default branch, so that one is
   found from the task's own branch (`GitHub.closed_from`: the repository's branches named
   `ai-repair/<task>-…`, then the pull requests from each; it must hold the task's commit, so
   an earlier attempt's closed pull request does not count). The list is newest first and
   holds only full commit ids; when GitHub itself fails (unreachable, 5xx, token refused),
   the round ends at the first task instead of waiting out a timeout for each.
3. **`AUTO_UPDATE_AI_LOGIN` is trimmed once** (`deploy_gate._github_for`, and again where it
   is compared): a stray space from the environment could pass the check and then match no
   merge, so a merge by the AI's own account would have counted.

Tested (each fails without its fix): `tests/test_pull_requests.py` (a fork's closed and
merged pull requests with the AI's branch name and commit; a fork's open one when a task is
claimed again; a pull request into another branch; the reports carry the commit; the trimmed
login), `tests/repairs.rs` and `tests/onboarding.rs` (a report with another commit is refused
with 409 and audited and changes nothing; the list of tasks awaiting review, behind the
repair token).

Limits: a task is reported only once GitHub links its commit to a pull request of this
repository. If a person deletes the AI's branch after closing its pull request unmerged, the
close is not found and the courier's lookups stay held (no limit while in review, the
owner's choice) until the branch is pushed again; there is no admin command to fail such a
task yet (an open item). A person who builds their own pull request on top of the AI's branch inside the
repository is trusted like the AI's own (only people with write access can push branches
there).

## Bug fixes 3c: the Engine

1. **A courier built again failed again at once.** A courier is marked failed when its
   merged adapter is not deployed within six hours. `admin retry-provider` (or a new login)
   starts a new build round, but the check still saw the old round's merged task and failed
   the courier again before a new task opened. The check now looks at this round's tasks
   only (`onboarding::open_build_tasks`, `build_started_at`).
2. **An answer to a challenge skipped checks a retry makes.** A person's answer (one-time
   code, CAPTCHA) resumed the lookup when no login was left (revoked meanwhile) or while the
   adapter was being repaired. Retries and resumes now share one check
   (`retry_scheduler::may_continue`): switched off, login refused, no login, under repair.
   An answer refused for any of these is not stored (409 `lookup_cannot_continue`); the
   lookup stays waiting until the challenge expires.
3. **The outbox relay could undo another relay's work.** A relay whose lease ran out while
   it waited for the broker (60 s) wrote its late failure over the row anyway: a message
   another relay had since sent could be parked, its back-off reset, or its claim released
   while that relay was still publishing (a duplicate). Every update after a failure now
   applies only while this relay's own claim still holds (`available_at` as the claim's
   mark); a confirmed publish still marks the row sent (only once). Only "unroutable" tries
   count toward parking now (`unroutable_attempts`, migration 0034): a message that waited
   out a broker outage is no longer parked on its first unroutable answer. A parked message an
   operator sets back to `pending` starts a fresh count (a trigger in migration 0034).
4. **A rare deadlock.** Polling locks a shipment, then its courier; the retry scheduler held
   the courier and then waited for the shipment when it closed a retry. It no longer waits:
   a shipment another transaction holds gets its next poll time from that transaction
   (`polling::schedule_next_poll_unless_busy`).
5. **`/readyz` read the whole outbox** to count parked messages on every probe. A partial
   index (`ix_outbox_parked`, migration 0034) serves the count.

Tested (each fails without its fix): `tests/onboarding.rs` (a courier failed for an
undeployed adapter is built again), `tests/interventions.rs` (an answer with no login left,
or while the adapter is repaired, is refused and not stored), `tests/lifecycle.rs` (a late
failure leaves another relay's sent or newly claimed row alone; outage tries do not park; an
unparked message starts a fresh count; closing a retry
does not wait for a locked shipment).

Limits (found in review, not changed here): a courier's build round can show the last
failure of an earlier round as its reason, and `admin retry-provider` while an earlier
round's pull request is still open lets two pull requests for the same courier be open.

## Bug fixes 4a: the deploy chain

1. **`--approve` took whatever GitHub had when it ran**, not what the person had looked at: a
   commit that arrived in between was pulled without being checked. Now it is
   `--approve COMMIT`, with the commit the refusal printed. The refusal records where this
   checkout was and what GitHub had; nothing is approved if the commit is not the one the
   last refusal printed (the loop may have refused a newer range meanwhile, shown only in its
   own terminal), or if GitHub or this checkout has moved since, or GitHub cannot be reached. The next look then checks and
   shows the whole range again, so a person's revert is taken together with what it reverts,
   never the bad commit alone.
2. **A squash-merged AI pull request could pass as a person's.** The gate knew the AI's commits
   by its address or its `Repair-Task:` line; a squash merge under the owner's account
   (`same-as-owner`) with a rewritten message keeps neither. Now a commit whose merged pull
   request came from one of the AI's branches (`AI_REPAIR_BRANCH_PREFIX`, `ai-repair/` by
   default) is checked as the AI's whatever name is on it (`deploy_gate.reviewed`). A merge
   commit of such a pull request is not: the AI's own commits in it are checked one by one.
   A person's fix-up commit inside an AI pull request that is squashed is checked with it:
   if it reaches beyond the adapter, it is refused and waits for `--approve`.
3. **Local changes were deployed unchecked.** The checks look at the commit; the images are
   built from the folder. Now nothing is pulled or deployed while a file that goes into the
   images (the components' folders, `infrastructure/`, the `Makefile`, `.dockerignore`) has
   local changes or untracked files; files elsewhere (notes at the top level) do not count.
4. **The gate ran code from commits nobody had reviewed** (older than 4a; found in its
   review). For a new courier it loads the templates of the commit before the AI's, which
   could be a commit pushed straight to main, or an AI commit that was itself refused. Now
   the content check runs only when every new commit came through a merged pull request, and
   stops at the first refused commit (the later ones are not checked). `--approve` does not
   run the content check at all: it is the person's own review. The refusal says so and prints
   the command that shows every change (`git log -p FROM..TO`). With
   `AUTO_UPDATE_REQUIRE_PULL_REQUEST=false` (a repository not on GitHub) every commit is
   trusted as reviewed, and the templates are loaded from them.
5. **A check that could not run became a permanent refusal.** Only status 1 (refused) waits
   for a person now; anything else (a missing tool, a git error, an unforeseen error in the
   gate, which now exits 2) is tried again at the next look.
6. **Two runs could update at once** (the loop and a `--once`). Each round holds a lock in
   `.git`; `--approve` waits for a round under way (up to 30 minutes). The gate, the checks
   and the deploy do not inherit it, so a process a deploy leaves running (the test stack's
   workers) cannot hold it.
7. **Failed checks could not be retried** without deleting a file in `.git`:
   `--approve COMMIT` with this checkout's commit (printed with the failure) runs them again
   and pulls nothing newer. A deploy that failed is tried again even while GitHub cannot be
   reached.
8. **"Done" while a worker crash-loops.** `docker compose up --wait` calls a container without
   a healthcheck ready once it has started (tried: one that exits after two seconds and
   restarts for ever passed). `make deploy` now ends with `infrastructure/deployed-ok.sh`,
   which looks twice, 20 seconds apart, at the services the deploy starts (not the AI
   container's profile, nor containers left from a removed service), and fails on a restart,
   a stop, an unhealthy container or a one-shot service that failed. The update then says DEPLOYING FAILED and
   tries again; nothing is rolled back (automatic rollback is deferred, Phase D).

Tested (each fails without its fix): `tests/test_auto_update.py` runs the real script in a
clone of a throwaway repository with a stand-in gate (approve exactly what was refused, not
when GitHub moved on; status 2 tried again; local changes in each built folder stop it, a
note at the top does not; the lock; failed checks run again on approval) and the real
`deployed-ok.sh` with a stand-in docker; `tests/test_deploy_gate.py` (a squash-merged AI pull
request is checked as the AI's; the service's branch prefix setting; a merge commit of an AI
pull request; an unforeseen error is "could not be checked"; the templates of a commit pushed
straight to main, or of a refused AI commit, are never loaded).

Limits: an AI pull request is known by its branch; if a person renames the branch or moves
the AI's commits to a branch of their own and squash-merges it with the trailer removed, the
gate takes it for theirs (only someone with write access can). A check that fails because of
the machine (Docker down) waits for `--approve COMMIT` like a failing test.

## Bug fixes 4b1: what the AI's code may do

1. **The guard could be walked around through the interpreter.** It banned names and
   attributes with double underscores, but a generator's frame (`gi_frame`) leads to the
   builtins (`f_builtins`) and from there to `__import__`, so
   `g().gi_frame.f_builtins["__import__"]("subprocess")` passed and ran a program. Now
   (`guard._attribute_refused`): no attribute of the interpreter's frames, generators,
   coroutines, tracebacks or code objects (`f_*`, `gi_*`, `cr_*`, `ag_*`, `tb_*`, `co_*`),
   also not when read by a class pattern (`case object(gi_frame=f)`, which reads an
   attribute without a dot); no name with double underscores except `__name__`, `__file__`,
   `__all__` and `__doc__` (`__build_class__` and the like are the interpreter's machinery);
   and not `help()`, which imports any module by name.
2. **A new test file inherited every module the existing ones import** (except four), so a
   test of the demo site's adapter could use `asyncio.create_subprocess_exec`. Now a list of
   modules that start programs, open sockets or files, or reach the interpreter is never
   inherited; `asyncio` and `threading` still are (the demo site's tests run its server in a
   thread), but their functions that start programs, open connections, run code in other
   threads or trace frames are banned by name.
3. **Naming the recorded page in a comment satisfied the fixture rule.** The fixture's name
   must now be in a string of the tests.
4. **The trial run could be passed by saying "blocked".** An adapter that raised `Blocked`
   (or `RateLimited`, a timeout …) for every number was inconclusive, not failed, and was
   published. The requests pass through the trial, so it knows what the courier answered:
   "the courier could not be asked" now counts only if, for that same number, the courier
   really redirected, answered 403, 408, 425, 429 or 5xx, failed to connect, or took more than
   10 seconds to answer. Requests the service itself refused (an address not approved, the
   request allowance spent) do not count. Otherwise the trial fails and the agent is told to
   read the answer.
5. **Two new couriers could get the same migration number.** Each pull request numbers its
   migration above the branch it started from; with both merged the Engine has two
   migrations of one version. The automatic update's gate (`duplicate_migrations`, whatever
   the merge method) and `check-migrations.sh` (CI) now refuse a tree where two migrations
   share a number; a person renumbers the newer one.

6. **Private attributes led anywhere.** The guard refused `__x` but not `_x`:
   `typing.get_args(typing.List["…"])[0]._evaluate(…)` ran any text as code, and
   `ctx.http()._transport._fence.trusted.add(…)` opened the worker's fence for the whole
   process (both verified by the review). Now (`guard._check_private_use`) a private
   attribute is allowed only as `self._name` inside a method, for a name the file gives itself
   (`self._name = …`, `def _name`), and never one of the SDK's, httpx's, httpcore's or typing's
   own private names (`_PRIVATE_OF_OTHERS`; a test recomputes them from the workers'
   environment, so a new SDK or httpx version cannot slip past). `self` may name nothing but
   a method's own object (no `self = ctx`, `for self in …`, lambdas or static methods with a
   `self`). A test may also call `ctx._close`. `str.format` is not allowed in an adapter
   (`"{0._resolver}".format(ctx)` reads attributes inside a string); f-strings are checked like
   other code. `.evaluate` is refused too (Python 3.14's public `ForwardRef.evaluate`).

7. **Modules held by objects.** The guard followed modules only where they were imported; an
   object can hold one under a public name: `soup.css.api.cm.re.enum.bltns.eval(…)` reached the
   builtins and ran code (verified by the review). Now no attribute may be named like a
   standard module (`sys.stdlib_module_names`, except names that are ordinary methods too and
   lead to harmless modules: `http`, `time`, `json`, `re`, `string`, `select`, `copy`, `token`,
   `abc`, `datetime`), nor like a builtin that opens a door (`.eval`, `.exec`, `.getattr` …),
   nor `HTTPConnection`/`urlopen`. A walk over every public attribute chain, six deep, from
   what an adapter has (the context, its logger and client, pages, answers, `re`, `json`,
   `datetime` …) then found no way to builtins, os, sys, subprocess, socket, typing, operator
   or functools.
8. **A class pattern read fields by position.** `case JobContext(_, …, resolver):` reads the
   context's `_resolver` through `__match_args__`, with no private name written (verified).
   Positional class patterns are now allowed only for builtin types (`str(x)`).
9. **An address in a comment widened the fence.** The worker's fence takes its hosts from the
   adapter's whole file, comments included, while the guard looked only at strings (verified:
   a commented `http://127.0.0.1:6379` let the adapter reach that port). The guard now checks
   every address anywhere in the text.

10. **A module under another name escaped every module rule.** The guard knew a module only
    by the name it was imported as: `h = httpx; h.AsyncClient()` made a client outside the
    worker's fence (verified: it reached a local port the fence refuses), `m = http;
    m.fence.Path(...)` read files, `t = typing; t.get_type_hints` evaluated text. Now a
    module's name may only be used as `module.<name>` or in an annotation; no attribute is
    named like an allowed package or an SDK module (`httpx`, `fence`, `worker` …, so one file's
    imports are not reached as `parser.http.fence`), nor `new_client`; and a module may not be
    imported from the adapter's own files (`from .parser import http`).

11. **A transport the adapter brings, and copies of every field.** In the worker,
    `ctx.http(transport=…)` wrapped the given transport in the host-name check only, not the
    check made when connecting (private addresses, DNS rebinding). With a fence installed a
    given transport is now refused (`fence.apply`); the adapters pass `self._transport`, which
    is `None` in the worker and set only by their tests, which run without a fence.
    `dataclasses.asdict`/`astuple` are refused in AI-written code: they copy private fields
    (the context's `_resolver`) into a dict. Today the copy fails on a lock the logger holds,
    but that is luck, not a rule.

12. **Annotations run.** The guard let annotations name `httpx.AsyncClient` (naming a class
    calls nothing), but without `from __future__ import annotations` Python evaluates them:
    `x: httpx.AsyncClient().get(url)` made a client outside the fence at import (verified: a
    request to the cloud metadata address was never refused). An annotation may now name types
    only: names, attributes, subscripts, constants, tuples, lists and `|`. The SDK's
    `contracts` submodules count as modules too.

13. **The guard and the fence read different hosts.** In `http://attacker.example@api.acme.example/`
    the guard took the host after the user part (the approved one) and the fence took
    `attacker.example`, which it then let through for addresses put together at run time
    (verified, with the cloud metadata address too). The fence now skips a user part as httpx
    does (`fence._ORIGIN`; like httpx, `/`, `?` and `#` end that part, so
    `http://courier.example?x@other/` names the courier only: the first version of this fix
    let `other` in, found by the next review), and the guard counts every host either reading
    finds, using a copy of the fence's own pattern (`guard.FENCE_ORIGIN`; a test fails when the
    two differ), so a user part naming a host must be approved as well.

14. **An approved local host was every port on it.** The guard approved host names; the fence
    lets an address inside (127.0.0.1, a private address, `.internal` …) through on the port
    written with it only, so a repair of a demo adapter at `127.0.0.1:8090` could add
    `127.0.0.1:16379` and reach it (verified). Now, for addresses inside, the host and port
    together must already be named by the adapter's files, or be the new courier's own
    address (`guard.local_origins_in`, `check_proposal(origins=…)`). Public hosts are
    unchanged (approved by name).

The reviews also found that `dataclasses.replace(ctx, job_id=…)` or setting
`ctx.credential_ref` is accepted. That gives nothing: the Engine chooses the login from the
job's own provider and organization, only for a job of this adapter that is in flight, and
the adapter sees each of those jobs' contexts anyway.

Tested (each fails without its fix): `tests/test_guard.py` (eleven ways into the interpreter,
in an adapter and in a test; neighbours that only look alike still pass; asyncio and
threading functions in a new test file; modules not inherited; the fixture in a comment;
twenty ways to a private attribute; self's own private names still work; modules held by
objects, a positional class pattern, an address in a comment; ordinary methods named like
modules still pass; a module under another name, from another file of the adapter),
`tests/test_trial.py` (an adapter that says "blocked" while the courier answers normally, or
without asking, or after spending the allowance; trouble with one number does not excuse
another; a real 403, a redirect and slow answers stay inconclusive), `tests/test_deploy_gate.py`
and `tests/test_auto_update.py` (two migrations with one number).

Limits: the guard is still a list of what is refused, not a proof; the sandbox, the worker's
fence and a person's review of the pull request stand behind it. An adapter could ask for an
address the courier refuses (a 403, or a plain-http address that redirects) on purpose and
then report the number as blocked; the review of the pull request is what catches that. A
test may read files the trial's sandbox shows it (`pathlib`); the sandbox holds no secret.
Addresses put together at run time (`f"http://{host}"`) pass the guard; the worker's fence
refuses them.

## Bug fixes 4b2: the AI service and its sandbox

1. **A login value reached the model in pieces.** The agent's tools replace the courier's
   login with `{{login.…}}` placeholders before the model reads anything, but only in the
   forms Python writes. A browser form keeps `*` and writes `~` as `%7E`, so six of ten
   characters of such a password were shown. Now (`tools.encodings`) every form a browser,
   JavaScript, PHP, Go or Python writes is hidden, in any Unicode form (NFC, NFD, NFKC):
   form encoding (also in Latin-1), `encodeURIComponent`, `encodeURI`, a browser's address bar
   (only spaces encoded), upper- and lower-case `%xx`, encoded twice, HTML character
   references (decimal, hexadecimal, named; `&#34;`, `&#039;`, `&ccedil;`), `&apos;`, `\'`,
   JSON with `\/`, with upper-case `\uXXXX` and with Go's `\u003c`. Values of four characters
   or more, and their pieces, are found in any letter case (also where upper case changes the
   length: `Straße`, `STRASSE`); a letter the matcher folds otherwise than Python's `lower()`
   (`ſ`, `İ`) crashed the task in the first version of this (fourth review). Values shorter than four characters were not hidden at all; now
   they are hidden as a whole word, also right after a `%xx` escape (`%3Dab`), and a number of
   that size not inside a version such as `HTTP/1.1`.
   `hide` first finds every occurrence, overlapping ones too, and only then replaces each
   covered stretch. A match lying wholly inside the placeholder of a real field is the only
   one left alone. Three reviews found leaks in the ways tried before this: replacing in
   turn rewrote placeholders already written (`{{login.{{login.pw}}}}`); keeping placeholders
   by matching them first let a page show a value inside a fake placeholder, or the value
   `}abc` after a real one. Pages are hidden before the untrusted block is made, as the
   block changes `<<<` (item 2), which could change a value next to it. What `finish` shows
   is hidden too.
2. **A page could close its own untrusted block.** What a courier sends is shown to the model
   between `<<<UNTRUSTED DATA>>>` markers. A page that contained `<<<END OF UNTRUSTED DATA>>>`
   ended the block early, and the text after it read as the service's own. Now
   (`tools.untrusted`, used by the prompts too) `<<<` and `>>>` inside the block are replaced.
3. **One bad request ended the whole task.** An address httpx cannot parse (`InvalidURL` is
   not an `HTTPError`), a header that is not ASCII, or JSON with `NaN` raised out of the
   agent's http tool. Now each is "The request failed", and the agent goes on.
4. **The trial blamed the courier for the adapter's bad requests.** A request from the
   sandbox with malformed headers, a header name or method that is no HTTP token, or a
   control character stopped the run without stopping the sandboxed program, or counted as
   "the courier could not be reached". Now (`Trial._forward`) such a request is refused as
   not reached: the adapter's fault. A TAB in a header value is legal and is sent.
5. **An unreadable claim crashed the service, again at every restart.** `claim()` read the
   Engine's answer without checking it. Now an answer that is not the expected object is
   `EngineUnavailable`: logged, and the service goes on.
6. **A stop after the push orphaned the pull request.** On SIGTERM the service reported its
   task failed, even when the work was already pushed and its pull request opened, so the
   pull request had no task. Now (`Repairer.pushed_task`) a task stopped after its push stays
   claimed, and the next claim finds its pull request (`earlier_proposal`). If GitHub opened
   the pull request but its answer was lost (a timeout), the service looks for the pull
   request from that exact branch and reports it.
7. **IPv6 forms of an inside address were taken as public.** Python calls `64:ff9b::7f00:1`
   (NAT64) and `::127.0.0.1` (IPv4-compatible) global, though they lead to 127.0.0.1. Now the
   agent's net, the worker's fence and the guard judge each IPv4-in-IPv6 form (mapped, 6to4,
   Teredo, NAT64, compatible) by the IPv4 address in it (`_leads_inside`).
8. **A courier name could hold a NUL or invisible marks.** A NUL broke the migration
   (PostgreSQL refuses it). A zero-width or right-to-left mark makes one name look like
   another. Names with control, format or unassigned characters are now refused, and NUL is
   dropped from the notes and the sample page. Names in any script still pass.
9. **WebRTC went around the proxy.** The agent's browser sends its HTTP through the fence
   proxy, but a page's WebRTC sends UDP directly (verified: a page reached a local UDP port).
   Chromium now starts with UDP outside the proxy switched off (`browser.NO_UDP`).
10. **The sandbox's `/dev` had no size limit.** bubblewrap's `--dev` makes a writable tmpfs
    that a test could fill with the container's memory. `/dev` is now read-only, with a
    16 MiB `/dev/shm` (verified inside the AI container too).
11. **The sandbox could hang the service or keep a program alive.**
    - `run()` kept all of a test's output in memory. Now only the last MiB is kept.
    - `converse()` wrote each answer with a blocking write, so a program that stopped reading
      blocked the service past every deadline. Answers now go through an outbox that is
      written only when the program can take them.
    - An answer that could not be made raised and left the program running. Now it ends the
      run and kills the program's process group (`sandbox._end`).
    - A program that ends without taking its last answer is judged by how it ended.

Tested (each fails without its fix):
- `tests/test_agent.py`: browser encodings, short values, placeholders and versions left
  alone, the markers, requests that cannot be sent;
- `tests/test_clients.py`: unreadable claims, a stop after a push;
- `tests/test_service.py`: a pull request whose answer was lost;
- `tests/test_net_fence.py`: IPv6 forms, and a real Chromium sending no UDP;
- `courier-adapters/tests/test_fence.py`: the same IPv6 forms;
- `tests/test_scaffold.py`: names;
- `tests/test_trial.py`: malformed requests, TAB;
- `tests/test_sandbox_limits.py`: `/dev`, `/dev/shm`, output cap, a program that stops
  reading, an answer that fails, an unread last answer.

Limits:
- An interrupt between the push and opening the pull request leaves a branch without a
  pull request. The next claim does the work again on a new branch, and the old branch stays
  until a person deletes it.
- A claim the service cannot read stays claimed until the Engine hands it out again.
- A short login value is also hidden where it happens to be a whole word elsewhere (a
  password `200` hides the status code 200, a value `in` the word "in"); the model then sees
  less, never the value. A login sent as Basic authentication (Base64) is not hidden; the
  tools do not show request headers.

## Security fixes 5a1: what a courier's adder and the AI can steer

Found by an audit of the whole system after 4b2. Each was shown to work before the fix.

1. **A courier's name could add a service to the Compose file.** The name goes into a comment
   above the new worker service. U+2028 (line separator) passed every check, but YAML reads
   it as a line break, so a name such as `Foo`, U+2028, `  pwn:`, U+2028, `    image: alpine` … wrote a
   service of its own, privileged if the name said so (tested with `docker compose config`).
   The deploy gate compares with what the templates write, and they wrote the same text.
   Now (`scaffold.valid_name`) a name may also hold no line or paragraph separator and no
   space other than " ". Zero-width non-joiner and joiner stay allowed: Malayalam, Hindi and
   other Indian scripts are written with them. The gate checks the name by its own rules too, so templates of an
   older commit that allowed such a name do not decide; a template that refuses a name is a
   refusal, not an error that is tried again for ever. (The Engine's own check follows in
   5a2.)
2. **Two `@` in a tracking address approved the cloud metadata address.** For
   `http://c.example@169.254.169.254:80@c.example/` the Engine and the scaffold saw
   `c.example`, while the agent's net approved `169.254.169.254:80` from the same text. And
   every origin the whole text named was approved, so `https://c.example/t?u=http://169.254.169.254:80/`
   did the same through its query (found by the review of this fix). Now
   (`scaffold.tracking_origin`) the address is kept only if its authority is exactly the host,
   one of the approved ones, and perhaps a port from 1 to 65535: a lower-case scheme, no user
   part, no backslash, no space. The agent is given that one origin, never what the rest of
   the text names.
3. **AI-written tests could check nothing.** The guard counted tests: a test whose body was
   `pass` counted. Now (`guard._check_tests_check`) every test in the test files a proposal
   writes contains an `assert` on something it computed (not `assert True` or `1 == 1`) or a
   `pytest.raises`, in the test's own body (an assert in a function defined inside it, which
   the test may never call, does not count); no test may be skipped or marked to fail (`skip`,
   `skipif`, `xfail`, `importorskip`, by attribute or by `from pytest import`) or end the run
   (`pytest.exit`, which ended the whole run with success); an assert on a tuple, list, set,
   dict or f-string, never false, does not count either, and the deploy gate's check fails on `xfailed` and `xpassed` as on
   `skipped`, and passes only if every test `pytest --collect-only` listed passed exactly once,
   as pytest's own JUnit XML report shows (written into a folder of the gate's, before any code
   a test leaves behind runs at exit). The reviews of this fix found a test could end the run
   early with success (`pytest.exit`, emptying `request.session.items`), swap the remaining
   tests for repeats of one trivial test so the count matched, or print a false summary from
   a `__del__` after pytest's own, or register a plugin of its own (through the
   `pytestconfig` fixture) that rewrote failed results to passed: each of these is refused.
   Tests may not use `from_parent`, `Function`, `Item`, `pytestconfig`, `pluginmanager`,
   `hookimpl`, `hookspec`, `ihook`, `register`, `option` or `getfixturevalue`, define a
   `pytest_*` hook or `__del__`; the gate reads the report only as a plain file (no link) of
   at most 50 MiB. Then the sixth review made a test file mark every failure of the run
   passed by rebinding `pytest.TestReport.outcome` through a name of its own
   (`R = pytest.TestReport; R.outcome = ...`). Two changes answer the whole kind, not only
   that trick:
   - **Each test file runs in a pytest of its own** (collected, run and judged by its own
     JUnit report, each in the sandbox; the gate finds the files itself). A file can at most
     misreport its own tests; every other file is judged by a pytest it never ran in. An
     adapter's code cannot import pytest, and besides its own tests only the fence's tests
     (demosite) and the worker's tests (dummy) import an adapter.
   - **Nothing shared may be changed through another name.** Attributes are set only on
     `self`; no item is set in what was imported (relative imports too) or in a name bound to
     it without a call (`T = india.TABLE`, a loop over `[pytest.TestReport]`; a call's result
     is new and may be changed); a method of a class in the file may not be called through
     the class's own name (which would make any object its `self`); and the private names of
     `..india` and `..tables` may not be imported. A first, stricter version refused code written in good faith (a
     fake transport counting its calls, a changed `response.json()`); the seventh review
     found that, and it is allowed now.
   - **What the guard cannot promise.** Python is too open for a list of refusals to stop
     every way a file can reach its own process's objects: through an alias or a subclass of
     a class, a method can still be called with any object as its `self` (eighth review), and
     a method call such as `.update()` changes a shared object without a store. These reach
     only the process of the file that does it: a test file can make its own tests read
     passed, which is no worse than tests that test little (the limit below; the pull
     request's review judges the tests), and adapter code only its own tests and its own
     worker. What another file's tests say, they cannot change.
   - **The whole check has a budget** (an hour by default) besides each process's own limit:
     with two processes per test file, slow tests could otherwise hold an update for hours. The text summary is checked as well,
   and the broker tests on the host (written by people) by their count. The recorded page must be named in a string the tests use: a docstring or a string
   standing alone (an f-string too) no longer counts; a call standing alone,
   `parse(fixture("page.html"))`, does. The agent's rules say so. Test files the proposal does not touch (written or
   reviewed by people) are not judged.
4. **What the courier's adder wrote was trusted text in the prompt.** The name, the tracking
   address and the notes of any signed-in user are now inside an untrusted block, and the
   rules say such blocks are never instructions.
5. **An adapter keyed `worker` could read the worker's secrets.** The guard let an adapter read
   any variable starting with its key: `WORKER_TOKEN`, `WORKER_AMQP_URL`, `WORKER_SESSION_KEY`
   for the key `worker`; and the worker's fence trusted the hosts of every such variable,
   `WORKER_ENGINE_INTERNAL_URL` included. Now an adapter may read `<KEY>_BASE_URL` only (all
   adapters read only that), and the fence trusts only that variable.
6. **The browser could write to the host's /tmp.** The agent's Chromium (run with
   `--no-sandbox` inside bubblewrap) had the host's /tmp bound in. That /tmp holds the task's
   clone and the home git reads its settings from: a browser taken over by a page could have
   sent the push, and its token, elsewhere. Now its /tmp is a tmpfs of its own (256 MiB) with
   only the profile folder Playwright names with `--user-data-dir` bound into it.

Tested (each fails without its fix):
- `tests/test_scaffold.py`: names with line or odd spaces; Indian names with joiners kept;
  addresses with a user part, a backslash, a space, another host, an upper-case scheme or a
  port out of range; ordinary addresses kept; the origin from the authority alone; the
  prompt's untrusted block;
- `tests/test_service.py`: a new courier's agent is given only its address's own origin, not
  the metadata address in its query;
- `tests/test_deploy_gate.py`: a name with U+2028 from older templates; an xfail test; a test
  that calls `pytest.exit`, empties the session's tests, repeats one test in place of the
  others, or prints a false summary at exit; which pytest outputs count as a run (the real
  adapters' suite, 611 tests, matches its report exactly);
- `tests/test_guard.py`: tests that check nothing, an assert in a nested function, another
  object's `raises`, skipped or xfail tests, a skip imported from pytest, `pytest.raises`
  counts, the fixture in a docstring or a bare f-string, every variable but `<KEY>_BASE_URL`;
- `courier-adapters/tests/test_fence.py`: only the adapter's own address is trusted;
- `tests/test_net_fence.py`: a stand-in browser writes its profile and its own /tmp, not the
  host's /tmp.

Limits: an `assert` can still be empty in meaning (`assert x == x`, an assert under
`if False:` or inside `try ... except AssertionError`); the review of the pull request judges
whether the tests test the adapter.

## Security fixes 5a2: the Engine's own checks, and the update check

1. **The Engine checks a courier's name and address by the same rules.** It is the first to
   see what a user types, and the AI service's templates are not the only reader.
   `onboarding::valid_name` now refuses control, format, private and unassigned characters,
   line and paragraph separators and any space but " " (joiners allowed), using the
   `unicode-properties` crate (already in the build through sqlx, now named), and counts the
   100 characters as the AI service does (it counted bytes). `host_of` refuses an address that
   is not plain ASCII, has a control character, a space or a backslash, a user part (`@`) in
   its authority, or a port that is not 1 to 65535 in at most five digits. Before, it took the
   host after the last `@`. One difference remains: the crate knows a newer Unicode than the
   AI service's Python, so a character assigned only recently passes the Engine and is then
   refused by the AI service (the request fails; nothing unsafe is written).
2. **`make check-update` changed the services before the checks passed.** After a pull it ran
   `make up-deps` and `make worker-accounts` first: PostgreSQL, RabbitMQ or Redis could be
   recreated from the pulled, unchecked Compose file, and broker accounts of workers missing
   from it were removed. Now the sandbox check runs first (it needs no service), then the
   services are started without recreating any that exist (`--no-recreate`; a missing one is
   still created from the pulled file), then
   `worker-accounts.sh --keep` makes the accounts match their files (after a reset of
   RabbitMQ's volume too) while keeping every worker that has files, also one the pulled
   Compose file dropped, in RabbitMQ and in Redis, then the broker tests. Removing is left to
   `make deploy`, after the checks (so until a deploy, a dropped worker's accounts are made
   again at each check: they are kept, not widened).

3. **A courier keyed `india` or `tables` would have replaced shared code.** Python takes a
   package `adapters/india/` before the module `adapters/india.py`, so a new courier named
   "India" would have given every adapter that imports `..india`, in every worker, the AI's
   code in its place; in the gate it hid other files' failures (found by the seventh review).
   These keys are now refused by the Engine (`RESERVED_CODES`), the guard and the scaffold
   (`RESERVED_KEYS`), and the deploy gate refuses any adapter named like a module in the
   parent commit's `adapters/` folder. Tests on both sides check that the lists match the
   modules in the folder.

Tested: the Engine's unit tests (names, addresses, the reserved codes against the modules in
the folder) and `tests/onboarding.rs` (the API answers 422 for a name with U+2028 or U+200B,
an address with a user part, and the code `india`); `make check-update`
on the owner's checkout; `--keep` on a copy of the Compose file without demovault kept its
Redis user, and without `--keep` it was dropped.

## Bug fixes 4c1: logins and access

Found by the audit after 4b2. Each was shown to happen before the fix.

1. **A refused login was still handed to lookups queued before.** When the courier refused a
   login, only new lookups stopped; lookups already queued signed in with it again, and every
   failed sign-in can count towards locking the courier account. Now:
   - `credentials::resolve` refuses a login marked refused (audited reason
     `credential_refused`);
   - `credentials::mark_refused` closes the lookups in flight (QUEUED or PROCESSING) of the
     same courier and the same login owner (the organization's shipments for its own login,
     the public ones for the platform's) as a retryable `AUTH_INVALID`, closed by the Engine
     (new `attempt_closed_by` value `engine`, migration 0035). The retry scheduler then
     decides as for any retry: a courier that needs a login ends the lookup, one where it is
     optional looks up again without it. Jobs another transaction holds are skipped, not
     waited for (two refusals at once would wait on each other); `resolve` still refuses
     them the login. The audit row counts the lookups closed;
   - a job never carries a refused login's reference (`DispatchTarget::credential_ref`), in
     new lookups, retries and resumes after a challenge.
2. **One organization's login made the shared courier demand a login from everyone.** A
   courier was marked `requires_credential` whenever a login came with it, so every other
   organization got `409` until it stored a login of its own, even if the courier works
   without one. Decided by the owner: a courier needs a login only when its adder says so
   (`needs_login`), or when the login given is the platform's (an admin's). The AI is told
   when the login is optional (`login_optional`: track without signing in when the job
   carries no login), and the migration it writes records `requires_credential` the same way.
3. **Only admins add couriers.** Every organization shares a courier and its adder chooses
   its address and hosts. Decided by the owner: `POST /v1/providers` now answers `403
   not_allowed_to_add_couriers` to an ordinary organization user. A new role `org_admin`
   (migration 0035; `admin set-role --role org-admin --organization ...`) may add couriers
   and is an organization user in every other way (no challenges: those stay with platform
   admins).
4. **Another organization's login restarted a build waiting for a login.** Storing any login
   restarted it, and the build then failed again: it may only use the platform's login or the
   adding organization's. Now only those restart it, and the build is told "a login exists"
   only for those.
5. **An organization could not take back its own login.** `DELETE
   /v1/providers/{code}/login` revokes the caller's organization's login (an admin's: the
   platform's), audited with the user; `404` if there is none. New requests of the
   organization then use the platform's login, or none. Shipments it tracked with its own
   login stay its own: for a courier that needs a login they wait (409 when refreshed) until
   it stores one again; where the login is optional they go on without one.

Tested: `tests/repairs.rs` (a refusal closes the other lookups with that login and not
another organization's; the retry ends the lookup with one outbox message; an optional
refused login is not sent), `tests/credentials.rs` (`credential_refused`),
`tests/onboarding.rs` (who may add; when a login is required; another organization's login
restarts nothing and is not offered to the build; taking back one's own login), the AI
service's `tests/test_scaffold.py` (`login_optional`, the migration and the prompt). Every
change was checked by breaking it on purpose (13 mutations, all caught).

## Bug fixes 4c2a: messages

Found by the audit after 4b2, checked on the real RabbitMQ before the fix (the new broker
tests were run against the old code).

1. **What the audit said, and what was true.** The audit said a database outage of a few
   seconds lost results: five requeues 200 ms apart, then the parked queue. Not so: RabbitMQ
   4 does not count a nack with requeue towards the delivery limit (noted in Phase 3), and on
   the old code a result held back by a locked table for eight seconds was handled once the
   table was free. The opposite was wrong: an event whose handling always failed (for a
   reason other than the database) was requeued every 200 ms **for ever**, an error in the
   log each time, and the same in the job dead-letter queues (M10).
2. **Now** (`messaging/broker.rs`): `is_transient` says whether a handler error has nothing
   to do with the message. Only errors from the message's data are permanent: data
   exceptions (22xxx, e.g. a NUL), constraint violations (23xxx), an exception raised by a
   trigger (P0001) and a row the message names that does not exist. Anything else (the
   database away or restarting, read-only after a failover, refusing the Engine's password,
   a table missing because the Engine is ahead of its migration, a deadlock, the pool
   exhausted) gives the message back to its queue after a wait that grows per consumer (200
   ms doubling to 10 s), with a nack-requeue RabbitMQ 4 does not count: it is tried until the
   database is back and never lost, with one warning per outage in the log. A first version
   held each message for up to 20 minutes instead; the review found that the deliveries
   prefetched behind it (20) then reached RabbitMQ's 30-minute acknowledgement timeout, whose
   redeliveries do count, and that a rotated password or a failover would have parked every
   result. A permanent error is tried 5 times a second apart; then an event is parked in
   `engine.events.dlq` (counted by `/readyz`) and a dead-letter is dropped with an error in
   the log (its attempt is closed by the reaper). At shutdown a message being handled is
   given back the same way, so restarts do not use up its deliveries.
3. **A closed publishing channel stopped every message (L11).** After some refusals RabbitMQ
   closes the channel, not the connection: a message for a missing exchange stopped every
   message behind it for good. The relay now ends the session when its channel is closed (a
   new one is built), and a message the broker refuses itself (`NOT_FOUND`,
   `PRECONDITION_FAILED`, e.g. over its size limit) counts as unroutable, so it is parked after
   5 tries instead of restarting the session for ever.
4. **Parked outbox messages were never deleted (L13).** They are now deleted 30 days after
   they were created (`PARKED_OUTBOX_DAYS`; not when retention is switched off); their lookups
   were closed by the reaper long before.

Tested: `tests/broker.rs` on the real broker (a result waits while its table is locked for
eight seconds, and while the Engine cannot get a database connection, and is handled, not
parked; which errors are permanent, checked on real database errors; an event that always fails is parked; a dead-letter
that cannot be recorded is dropped after five tries; a message for a missing exchange does
not stop the next one), `tests/polling_mappings_retention.rs` (old parked rows deleted, recent
ones kept). Every change was broken on purpose once (12 mutations), and each was caught.

A result whose text held a NUL failed every time (PostgreSQL refuses it): tried for ever
before, parked after 4c2a. Fixed in 4c2b below.

## Bug fixes 4c2b: what is stored

Found by the audit after 4b2; each test below fails on the code before the fix.

1. **NUL characters (M3).** PostgreSQL stores no NUL in text or jsonb.
   - From workers: a courier page with one in a status text or the raw answer made the
     result fail every time. `contracts::parse_json` now removes NULs from every string and
     key of what workers send (and the Engine's own job messages read back from a DLQ),
     keeping the result; a dead-letter that is not JSON, and every dead-letter's headers,
     are stored without them too.
   - From the AI service: the summary and failure reason of a repair (which may quote a
     courier's page or the sandbox) are sent without NULs; a NUL there left the task
     unfinished.
   - From the API: a NUL in any JSON body (a reference, a key) was a 500; the shared
     extractor (`ApiJson`, also the internal API) now answers 422. A NUL in a courier's code
     in the address of `PUT`/`DELETE /v1/providers/{code}/login` answers 404.
2. **A future-dated event pinned the status (L12).** The status is that of the latest event,
   so an event an adapter dated 2099 (a misread year, a day and month swapped) stayed latest
   for years, whatever came after. `recompute_shipment_status` now counts an event dated
   more than a day after the Engine recorded it as happening when it was recorded (the day
   leaves room for a courier's local time read as UTC); `last_event_at` and the event list of
   the API follow the same order, and several such events of one result keep the courier's
   order among themselves. The event itself is kept with the date the courier gave. (No
   stored shipment was affected, so nothing had to be recomputed.)
3. **A mapping changed while a result was stored (L15).** The result's events read the
   mappings when inserted; the mapping change re-normalizes the events it can see. At the
   same moment, neither saw the other: the event kept UNKNOWN (or the removed mapping's
   status) for good. `mappings::lock_mappings` is a transaction-long advisory lock per
   courier: a mapping change takes it exclusively, storing a result shares it, both before
   any shipment lock (so they cannot deadlock). Results never wait for each other, only for
   a mapping change.

Tested: `tests/api.rs` (422 for a NUL in a body or a key, 404 for one in a courier's code),
`tests/repairs.rs` (a result with NULs in its texts, location key and raw answer is stored
without them and completes the job; an unreadable dead-letter with a NUL is recorded; an event
dated 2099 recorded two hours ago does not outrank one delivered an hour ago; a mapping change
waits for a result being stored and then fixes its event; a result waits for a mapping change
and then uses it; future-dated events of one result keep the courier's order),
`courier-ai-repair/tests/test_clients.py` (NULs removed from a summary and a reason). Eleven
mutations, all caught.

## Bug fixes 4c3: repairs

Found by the audit after 4b2; each test below fails on the code before the fix.

1. **Failures at the same moment (M4).** `repairs::record_failure` stores a sample and then
   counts the shipments that failed. Two results stored at once each counted without the
   other's sample: with one shipment already counted, the second and third each saw two, fell
   short of the threshold of three, and no repair opened. Now one failure of an adapter is
   stored at a time (a
   transaction-long advisory lock per adapter, taken last in `events::on_result`, while
   nothing else is waited for).
2. **Samples of one shipment (M9).** The ten newest samples were kept per adapter: one
   shipment looked up again and again filled them all, pushed the others out, and the
   repair saw only its page. Now one sample per shipment is kept (its newest; per shipment,
   not per number, so each organization's shipment of a number keeps its own). A sample
   from before a task that is waiting or running is not replaced by a newer one of its
   shipment: it is what ties an organization's login to the repair
   (`credentials::login_for_repair`). (The ten-sample limit can still remove it, as before.)
3. **A held lookup was lost (M5).**
   - A lookup asked for while the adapter is being repaired is handed to the poller, which
     dropped a shipment with nothing new for the courier's `poll_give_up_days`: the lookup
     never ran. The poller now gives up only when every subscriber has had a lookup since
     they asked (`lookup_owed` in `polling.rs`).
   - An answer to a challenge during a repair was refused, and the lookup expired with the
     challenge (ten minutes; a repair takes far longer). Now the answer is not used (it
     belongs to the adapter being replaced), the challenge is closed, and the lookup is held
     like a retry and looked up afresh once the repair is done, its try and its challenge
     given back (`interventions::hold_for_repair`). The person gets 409
     `lookup_held_for_repair`, which the human interface explains. The retry may ask them
     again; with a long queue at a rate-limited courier the code can expire before it is
     used (see 4), which costs one more challenge.
4. **A resume skipped the rate limit (M6).** The lookup sent on after a person's answer took
   no slot of the courier's `min_dispatch_interval_ms`; now it takes the next free one, as
   every other lookup does.
5. **A published fix blocked its version for good (M7).** No repair of that version opened
   again, even when the merged fix never arrived. The AI service refuses a fix that does not
   raise the version, so a deployed fix fails under its own number; the same version failing
   on means the fix is not running: not deployed yet (a new repair cannot help) or taken back
   (it can). It now blocks while in review and for a day after the merge; after that,
   failures of that version from after the deploy grace count again.
6. **A short commit id (M8).** The Engine took any text as the commit of a published task;
   the service asks GitHub only about full ids, so the courier stayed paused (or its build
   waiting) for good. The internal API now answers 422 for anything but 40 lowercase
   hexadecimal characters; the task keeps running for a report with the full id.
7. **The repair token (L4).** A token shorter than 32 characters refused every request of
   the service without a word; the Engine now refuses to start with it (unset or empty still
   turns the endpoints off). Spaces around the configured token are not part of it.
8. **A task claimed without its version (L14).** `admin request-repair` wrote the version
   after the task; a claim in between got none. It is written with the task.
9. **No way to end a task by hand (L5).** `admin fail-repair --id <id> --reason <why>` ends a
   waiting, running or unmerged published task: its courier is no longer held for it, a
   courier being built from it fails (`admin retry-provider` starts again), and a late report
   of the service is refused. A merged fix is not undone. `admin list-repairs` shows the ids.
   A pull request the service opened (or still opens) for it is no longer followed: close it
   on GitHub rather than merge it.
10. **`repairs::request_new_provider`** (used by tests only) checked names and hosts less than
    a courier added through the API; it now uses the same checks (`onboarding::valid_name`,
    `public_host`).

Tested: `tests/repairs.rs` (failures waiting for each other and then opening the repair; one
sample per shipment and not across adapters; a fix not running a day after its merge
repaired again, failures within the deploy grace not counted; a hand-made task with its
version from the start; failing tasks by hand in each state; a lookup asked for during a
repair running after it for a quiet shipment, and only once; short, upper-case, 39, 41 and
non-hexadecimal commit ids refused; a padded token; names with a line separator or a
direction mark and internal hosts refused), `tests/interventions.rs` (an answer during a
repair holds the lookup, which runs again after the repair although it was on its last try
and its only challenge; the resume waits for the courier's slot), `src/config.rs` (which
tokens are a problem), `courier-human-interface/tests/test_app.py` (the new refusal is
explained). Twenty-four mutations, all caught.

## Bug fixes 4c4: the API

Found by the audit after 4b2; each test below fails on the code before the fix.

1. **The same courier added twice at once (L1)** answered 500 to the second (the unique code,
   after both passed the check); now 409 `provider_exists`.
2. **A courier added, and still 500 (L7).** Asking for its build right after could fail; the
   courier was added, but the caller got 500 and on trying again 409. The failure is logged and
   the answer is 202; the background loop asks for the build shortly.
3. **Lists without a limit (L2).** `/v1/tracking-requests/{id}/events` and `/jobs`,
   `/v1/providers` and `/v1/interventions` returned everything (a shipment polled for months
   has thousands of jobs). Each now gives up to 200 (`limit` 1-200) with `next_cursor`, like
   the tracking requests. The default is the maximum, so clients that read `items` see what
   they saw before unless there are more than 200.
4. **Who sees a courier (L6, L8).** A switched-off courier is unknown to users everywhere: it
   is not listed, a tracking request gets 404 (as before), and now also storing or taking back
   a login answers 404 `provider` (it stored a login, which told that it existed). A login an
   organization stored before is still taken back (204). A platform admin may still store one.
   A courier being built, or whose build failed, is shown and accepts requests only for the
   organization that added it (or every organization when the platform added it); once live,
   everybody's. This holds also while its adapter is registered and the courier is not yet
   marked live. A platform admin sees and uses every courier switched on. (The code of such
   a courier is still taken: adding it again is 409.) The human interface follows the pages
   of open challenges.
5. **A user moved to another organization (L9)** kept following the old one's own shipments
   (looked up with its login). `admin set-role` now cancels their requests for shipments of
   any organization but the new one; shared shipments stay.
6. **Names that resolve to an address written in them (L10)**, such as `127.0.0.1.nip.io` or
   `app-10-0-0-1.sslip.io`, and services that answer with this machine for any name
   (`localtest.me`, `lvh.me`, ...), are refused as courier hosts. The adapters and the AI's
   fetches already check every address they connect to; this refuses them when the courier
   is added, with a clear answer.
7. **The retry jitter (L16)** was applied after the courier's maximum delay, so a retry could
   wait 20 % longer; it is applied inside it now, and retries at the cap are spread over
   80-100 % of it instead of all waiting exactly the maximum.
8. **An outdated message (L17).** `provider_unavailable` said "not authorized for scraping"
   (Phase 13 removed that permission); it now says the courier is switched off or needs a login.

Tested: `tests/bug_fixes_4c4.rs` (two additions at once; a build that cannot be asked for;
visibility to the adding organization, another one and a platform admin, building, failed,
live and switched off, for the list, requests and logins; pages of events, including one
dated years ahead, jobs and couriers, and wrong limits and cursors; a user moved within and
out of an organization; thirty retries within the maximum), `tests/interventions.rs` (pages
of open challenges), `courier-human-interface/tests/test_app.py` (every page shown),
`tests/onboarding.rs` (another organization's login for a courier being
built is refused by the API, and still not used by the build when stored), `onboarding.rs`
unit tests (hosts naming an address, and ordinary hosts that must pass). Twenty-three
mutations caught; one (a redundant error branch) showed code that changed nothing and was
removed.

## Bug fixes 6a: the AI and its secrets

Found by the audit after 4c4 (four auditors, one per part of the system). The round was
called 5a-5d while it was planned; it is labelled 6a-6d because "5a" already names the
security fixes 5a1 and 5a2. Each test below fails on the code before the fix.

1. **Code hidden by an encoding line (high).** The guard parses the AI's file as text; Python,
   importing it, follows a `# coding:` line on its first two lines. With `# -*- coding: utf-7
   -*-`, `# +AAo-import socket` is a comment to the guard and an import to Python: every rule
   of the guard could be passed by (reproduced). Now only plain UTF-8 is accepted: a file that
   declares another encoding (latin-1, utf-7, an unknown one), starts with a byte order mark,
   or is not UTF-8 is rejected by the guard (`guard.encoding_problem`) and refused again by the
   deploy gate for every Python file of an AI commit. What decides is that Python's own reading
   of the bytes gives the same syntax tree as the UTF-8 text the guard checked: the review
   found that a lone CR before the line (`\r# coding: utf-7`) passed a check of the declared
   encoding alone, since Python ends a line at a lone CR and `tokenize` does not.
2. **Another organization's shipments in a repair (medium).** The failure samples and trial
   numbers of a task came from every organization, and were used with one login: organization
   B's private page went to the AI (and into the repository as a fixture), and B's numbers
   were looked up with organization A's account. The claim now records whose login the task
   gets (`repair_tasks.login_scope`, migration 0036), preferring one whose own lookups failed;
   samples and trial numbers are only shared shipments and that owner's; the login handed out
   later must be that owner's (a task claimed before this change chooses as before). A repair
   whose failures were all another organization's, now without a login, gets none of them
   and fails with "came without an answer to repair from" instead of using them.
3. **A login echoed in an answer that is not text (medium).** The trial run hid login values
   only in text answers. A courier echoing the password in, say, `application/octet-stream`
   handed it to the adapter in the sandbox, which could give it back in a form no hiding
   finds (hex), through the trial report to the model, and from there into the commit and the
   pull request. Such an answer is not passed on now (an empty body) when it holds a login
   value of four characters or more, or a piece of one, read as Latin-1, UTF-8 or UTF-16
   (a shorter value is in most images by chance, and would have withheld CAPTCHA images).
   The model's summary is hidden too before it goes into the commit message and the pull
   request.
4. **Found while fixing 3: what comes back from the sandbox.** Each trial number's line in the
   commit message and the pull request carried an exception's class name and a challenge's
   kind as the sandbox sent them (any text, any length, outside the quoted block); a count
   of events that was not a number, or an outcome that was not an object, ended the trial
   run with an error. Names are now kept to identifiers of up to 60 characters ("?"
   otherwise), counts to whole numbers, and a malformed outcome counts as a crash.

Left as they are: a courier that sends the login back transformed (hashed, inside a
compressed file, as UTF-16 at an odd offset) is not recognised, nor a value under four
characters in an answer that is not text; the adapter in the sandbox could then read it.
That needs the courier itself to do it. A repair an admin asks for when only one
organization's lookups failed, more than a day before, gets no samples (that organization's
login may only be used for failures of the day before the task) and fails with "came without
an answer to repair from".

Tested: `tests/bug_fixes_6a.rs` (two organizations and a shared user failing; a platform login
with only one organization failing; no login left; a new courier's build; the login changed
after the claim; a task from before the migration; wrong owners refused by the database),
`courier-ai-repair/tests/test_guard.py` (eleven first lines that change the encoding, three of
them after a lone CR; a byte order mark; four that must pass; text outside ASCII; 240
combinations of first lines, each either refused or read by Python as the guard read it),
`test_deploy_gate.py` (six AI commits refused, one in plain UTF-8 that passes),
`test_trial.py` (the login echoed as bytes, in UTF-16, in part and as a four-character value;
four kinds of answer without it, and an image holding short values by chance, passed on
unchanged; nine malformed outcomes), `test_service.py` (a login in the model's summary).
Twenty-four mutations, all caught; two first versions of checks that changed nothing were
removed.

## Bug fixes 6b: the workers

Found by the same audit as 6a. Each test below fails on the code before the fix.

1. **Answers of any size (high).** The 2 MB limit on a courier's answer was checked once the
   whole answer was in memory, and httpx unpacked compressed answers without a limit: a page
   of gigabytes, or 200 KB of gzip that unpacks to 200 MB, ran a worker out of memory (with
   every lookup it was running). The SDK's client now asks only for gzip and deflate, unpacks
   them itself as the answer arrives and stops one byte past 2 MB, counting also what comes
   after the end of the compressed data (dropped, as httpx does; the review found that zlib
   kept all of it, uncounted) and refusing more than 4 MB arriving (compressed blocks that
   unpack to nothing). An answer in br, zstd or two encodings at once is refused once a body
   arrives, since httpx would unpack some of them uncounted; names httpx does not know
   ("utf-8", "none", seen on real servers) leave the answer as it is, as before
   (`http._SizeLimited`, `_Capped`). Proxies get the same limit. A compressed answer that is
   broken, or is not the encoding it names, is the courier's error (HTTP_5XX, retried).
2. **Pages built to be slow (medium).** Finding the history table asked every table for its
   rows and every row for its table, which grew with the square of the page: 20,000 tables
   inside each other took minutes and held up every other lookup of the worker. One walk
   over the page now gives each table its own rows (`tables._tables`); tables more than 12
   inside each other, and tables after the 1000th, are not looked at. The review found a
   second square: a row's end tag may be left out, and the parser then puts the next row
   inside the last cell, so each cell's text held all the rows after it (860 KB took 46 s).
   A cell's text now leaves out the rows of its own table (`tables._cell_text`). Hostile
   2 MB pages now take one to three seconds (most of it reading the HTML); the 23 HTML pages
   of the repository give the same events as before.
3. **The login's e-mail on the courier's page (medium).** Pages of couriers that need a
   sign-in show who is signed in ("Signed in as ..."). The page went whole to the Engine as
   the raw answer, or as evidence of a failure, and from there to the AI repair service as a
   failure sample. The worker now replaces every value of the job's login with `[login]` in
   the raw answer, the events' text, the evidence of a failure or a "not found", an adapter's
   error message, a challenge's prompt (the user sees it and may not own the login) and the
   traceback the worker logs (`courier_adapter_sdk/hiding.py`), whatever type the adapter
   gave the answer's body (text, bytes, a document, a model: taken as it will be sent).
   Values of six characters or more (spaces around a stored value left out), as whole words,
   in any case, each character written in any of the usual ways (as itself, as a numeric
   entity with or without leading zeros or ";", as a named one, in a URL, a form or JSON
   text), behind Cloudflare's e-mail protection (also cut short), and the part of an e-mail
   address before the "@" ("Signed in as john.doe"). A phone number (eight digits or more)
   is also hidden written in groups ("98765 43210", "98765-43210") and after its country's
   code or a trunk "0" ("+91[login]"); so is a Cloudflare value cut inside a byte. Each character's
   spellings are tried once, in an atomic group: a page that almost writes a value with many
   "&" in it made the search take twice as long for each one, and could stall the worker. Where text may
   have been cut short inside a value (evidence the SDK cut, a prompt, a message or an
   event's text at its contract limit, an adapter's page) the beginning of a value at its end
   is replaced too, unless that piece is made only of letters or only of digits (an ordinary
   word: "Delivery" of "delivery.ops@..."); elsewhere a last word that only begins like the
   login is kept. A password-type value made only of letters or only of digits is not
   searched for, nor the part of an address before the "@" made only of letters
   ("shipping"): replacing an ordinary word or number (a postal code) everywhere would garble
   the result and, by its gaps, tell readers the password. An answer an adapter gives as
   documents rather than typed objects is read as one first; one that is none fails the
   contract as before, and nothing of it is sent. (Found on the way, older than this change:
   an answer whose events were no list, `None` for one, made the worker fail while reporting
   it; the lookup went to the dead letters and was tried again, the same way each time. It
   is now reported as an answer that breaks the contract.) The log of a failed cleanup the adapter
   registered is cleared of the login too. A resumed lookup with a login has ten seconds
   more on its lease, the time the worker may take to fetch the login.
   A resumed lookup goes on with the session saved when it signed in and need not ask for
   the login again. The saved session records which login the adapter was given (a
   reference, not the secret; taken out before the adapter sees the session, outside its
   size limit, and kept when the resumed lookup asks again); on resume the worker fetches
   the login itself if the adapter did not, within ten seconds (`learn_login`). The Engine
   now says which login it handed out (`credential_id`): if that, or the reference the resume
   names, is not the one the session signed in with (the login was replaced, removed or
   refused meanwhile), or the login cannot be fetched, the page, the message or the prompt
   is withheld, and evidence is not sent at all (the events are kept: they are the result).
   Nothing is fetched for a new lookup whose adapter did not get the login, nor for a resume
   that stopped before the adapter ran, whose messages are the SDK's own and are sent as
   they are. Two keys of a JSON answer made the same by the replacement keep both values
   ("[login] (2)"). The worker does this, so it covers the adapters the AI writes too.
4. **Events of the same minute in the wrong order (medium).** Demo Secure, Demo Vault, Demo
   Trans and Demo Freight list the newest first and sorted by time, which kept two events of
   the same minute the wrong way round: "out for delivery" after "delivered" made the latest
   status wrong. They now use `tables.in_time_order`, telling it their pages are newest
   first (versions 0.1.1); told nothing, it still keeps the page order when the first and
   last events share a moment, as Demo Locker's does.
5. **A place longer than 200 characters (low).** The contract allows 200 characters a field;
   the demo site's adapter passed a longer city or country on, and the whole lookup failed
   as an INTERNAL error, retried until the tries ran out and carrying no page. The adapter
   cuts them (0.2.2), and any pydantic validation error an adapter raises is now a
   PARSE_ERROR (not retried; the page goes with it for a repair), named by its fields only,
   since the values are the courier's content.
6. **One stuck resume ended the worker's broker session (medium).** When a resume's lease
   stayed taken for twice its lifetime, the worker ended its broker session, which cancelled
   every other lookup it was running and counted a failed delivery for each. That copy is
   now acknowledged and left to the copy holding the lease. A lease ends by itself after one
   lifetime, so whoever holds it took it since and has its own delivery; if nothing reports,
   the Engine's reaper closes the attempt and retries. Rejecting the copy instead (the first
   version of this fix) would have closed the attempt as dead-lettered under the running
   copy, whose result would then have been thrown away as stale.

Left as they are: a login value under six characters, or one a page writes in yet another
way (in base64, split by markup), stays in the page, and so does the tail of a value cut
after fewer than six characters, or made only of letters or only of digits, or cut by an
adapter at a length other than its limit, or in the middle of the text; and so does an
address's mailbox made only of letters, and a password made only of digits if the courier
shows it back; a value split by a soft hyphen, a zero-width character or `<wbr>`, or encoded
twice (`%2540`); a Cloudflare value over 1,024 hex digits. The other way, a longer number
that ends in a phone login ("AWB 129876543210") has that end replaced, and so has the last
word of a whole page an adapter sends that only begins like the login; so does the user's one-time code if the page shows it back
(it is used up by then), and a password made only of letters if the courier shows it back.
A login name that is also an ordinary word on the page is replaced there too, also in the
events' text. What an adapter writes to its own log (`ctx.log`) is not checked. A pydantic
validation error from the adapter's own code, not from the page, is a PARSE_ERROR too: it
fails the same way on every try, and a repair is what fixes it. A truncated compressed
answer is read as far as it goes, as httpx does. A page that leaves out the end tags of its
cells (not only of its rows) is read as before: as one cell. A session saved by a worker
from before this change records no login, and its resume is not checked against one; an
Engine from before this change does not say which login it handed out, and the worker then
takes it to be the one the job named. When the login is not known, the events are kept as
they are: a "Booked by ..." in them is stored and shown to whoever may see the shipment.
A lookup whose login changed while it waited stays withheld on every later resume, even if
the adapter signed in again with the new one (safe, and rare).

Tested: `courier-adapters/tests/test_bug_fixes_6b.py` (an answer at the limit and one byte
over; gzip, x-gzip, deflate and raw deflate whole and in pieces; a gzip bomb, whole and in
100-byte pieces, refused with memory well under 40 MB; data after the end of a compressed
answer, little and too much, in one piece and many; 4.5 MB of empty blocks; four encodings
refused, and br and zstd not asked for even when httpx would; a proxy from the environment;
an adapter's own encoding header in lower case; broken answers in the first piece and later
ones, and answers that are not the encoding named; hostile table pages under five seconds,
also rows without end tags; tables 12 and 13 deep, the 1000th and 1001st table, a row outside
any table, a table, a comment and a script inside a cell; the four adapters with two events
of one minute; the login in a found page, an unreadable one, a "not found" and an answer
that breaks the contract, in eight written forms, in JSON keys and lists, a value that begins
another, whole values only, short values left alone; events, cut to the contract; prompts
and error messages, also where `[login]` makes them longer than the contract allows; a
resumed lookup, with the login fetched, fetched by the adapter, after the adapter's own
fetch failed, hanging, with the Engine unreachable, and changed, removed or added while it
waited; no fetch for a new lookup that did not use the login; encoding names httpx does not
know; a body-less answer in br; keys made the same; the logged traceback; a second code
asked for after the login was replaced; the Engine handing out another login than the one
named; a password that is an ordinary word; a login cut short at the end, at the limit and
one character under it, through the worker; a last word that only begins like the login;
every spelling of each character, letters outside ASCII and JSON's "\/"; an address's
mailbox; bodies of bytes, tuples, sets, models and number keys; numeric entities and
Cloudflare's protection, also in JSON text and cut short; pages that almost write a login
full of "&", "<" or '"', searched within seconds; phone numbers after a country code; a
password of digits; cut pieces that are ordinary words; entities without ";"; a value
ending in "&"; spaces around a stored value; answers given as documents, and ones that are
no answer, or none at all; a prompt that is no text; phone numbers in groups; a Cloudflare
value cut inside a byte; "pin" only as a word of a field's name; the lease of a lookup with a login; a failed cleanup's
log; no sample from a withheld page; the SDK's own messages; the
session size with the login reference; a newest-first page of one minute; a 300-character
city), `tests/test_credentials.py` (the id of the login handed out),
`courier-engine/tests/credentials.rs` (a replaced login: the new one's id),
`tests/test_resume_lease.py` (the stuck copy is acknowledged and another lookup of the same
worker finishes). A hundred and fifty mutations, all caught (three more, which changed
nothing, led to simpler code); two parts of the size limit that could never carry data were
removed.

## Bug fixes 6c: the Engine

1. **One worker could fill the shared events queue (medium).** `engine.events` and its parked
   copy had no length limit: a compromised worker could delay every courier's results and
   fill the broker's disk until RabbitMQ blocked every publisher, the Engine included. A
   broker policy (`engine-events-length-limit`, in `infrastructure/rabbitmq/
   definitions.template.json`) now limits both to 100,000 messages or 256 MiB, refusing what
   comes beyond (`reject-publish`; a quorum queue takes about one more first). A worker whose
   result is refused hands its job back, and the Engine's dead-letter handling tries it again
   later. A policy, not a queue argument: changing the arguments of a queue that exists makes
   RabbitMQ refuse the Engine's declaration; its priority (10) keeps an operator's catch-all
   policy from replacing it. The broker reads it when it starts, so it applies after the next
   restart of RabbitMQ. What a flood still does: while the queue is full every worker's results
   are refused, and each refusal uses up an attempt of that job, so a flood kept up through a
   job's retries ends it FAILED (its lookup is asked for again by hand); each try also visits
   the courier again. And once the parked copy is full, a message the Engine parks is dropped
   (RabbitMQ dead-letters at most once), although its log says it was parked. The pattern
   names the queues without a prefix; a deployment that uses `topology.physical`'s prefix
   (the test stack) is not limited.
2. **A new login marked refused for the old one's failure (low).** A refusal (AUTH_INVALID)
   marked the login in use that was stored before the attempt was dispatched. A login is
   stored with `now()`, the start of its transaction: a new one whose transaction began
   before the dispatch and ended after it passed that test and was marked refused, and
   lookups stopped until a third login was stored. The attempt now records the first login
   the Engine handed out for it (`job_attempts.credential_id`, migration 0037; the one its
   adapter signed in with), and exactly that one is marked, if it is still in use. A refusal
   from a lookup that was handed no login marks nothing; so does one from an attempt
   dispatched before this change.
3. **A worker could change another job's execution log (low).** The execution log was
   updated by execution id alone: a message naming another job's execution (its id is
   random, but a worker that learned it) changed that job's start, outcome or error, or
   marked it waiting for a person. `job.started`, `job.result` and
   `job.intervention_required` now update an execution only for its own job and attempt;
   any other is rejected, and nothing of it is applied.
4. **A pull request never linked held its courier for good (low).** A repair waiting for
   review holds its courier's lookups until the pull request is merged or closed, as long as
   that takes (owner's choice, bug fixes 2). One GitHub never links to a pull request (its
   branch deleted, the pull request never opened) could be neither, and held them for good.
   The Engine's review list now gives each task's publication time; the repair service
   reports a task for which GitHub finds no pull request at all three days after it was
   published (`repairs::never_linked`, audited `pull_request_not_found`), and it ends like a
   closed one. Before that the service asks a second way: an open pull request from one of the
   task's own branches, into any base and holding any commits (a person may have rebased it,
   pushed over it or pointed it at another branch), keeps holding. So does one from those
   branches that was merged without the AI's commit (a person rebased it first; its branch
   maybe deleted, found in GitHub's latest 200 closed pull requests): the work went in, the
   task is held as before and the service logs `pull_request_merged_without_its_commit` for
   an admin. A branch whose pull request was never opened does not hold. `admin fail-repair`
   stays the way to end one sooner.
5. **`GET /v1/providers?cursor=%00` gave a 500 (low).** Postgres cannot hold a NUL byte in
   text. Such a cursor is now a 422 (`ListParams::text_cursor`). Every other text the API
   takes was tried with a NUL byte too: each was already refused with a 4xx.
6. **Text printed raw on the admin's terminal (low).** A login's label, a courier's name or
   build failure, a repair's summary, a user's e-mail, an organization's name and a
   courier's status went to the admin listing commands as written: an escape sequence in
   them could move the cursor, rewrite lines or retitle the terminal. Listings now leave out
   control characters and text-direction marks (`text::shown`), and a new login's label may
   not hold them (`credentials::validate_label`, 422 `label`).

Left as they are: labels stored before this change keep what they hold (the listings filter
it). A worker whose result is refused by a full queue cannot tell that from a broker fault.
The Engine's review list gives the newest 200 tasks: beyond that many waiting at once, the
oldest are not asked about. A login handed out just as its attempt closes may be recorded on
the closed attempt (nothing reads it then). `job_attempts.credential_id` has no index:
deleting a login row reads the attempts (logins are revoked, never deleted, today). A label's
100 characters are now counted the same way by the API and the command line (the API counted
bytes), and the command line refuses a longer one too. A pull request whose branch a person
renamed to another name, and whose commit they replaced, is taken for never linked.

Tested: `courier-engine/tests/bug_fixes_6c.rs` (a NUL byte in every text the API takes; a
message of another job naming an execution, as started, result and challenge; a second
result of the execution's own; a login saved in a transaction begun before the dispatch; the
first login handed out is the one marked, and a later lookup's is; a refusal without a login
handed out; a pull request never linked, also through the internal API, with another commit
refused; labels with escapes, C1 controls, direction marks and line breaks, and one in
Unicode, directly and through the API), `src/text.rs` (what a listing shows), `courier-ai-repair/tests/test_pull_requests.py`
(three days and just under, an Engine that gives no time, an open pull request however old,
one GitHub no longer links to the commit or that points at another branch, a branch with no
pull request, someone else's copy, one merged after a rebase with its branch deleted; the
time read only with its zone), the refusal tests of `tests/repairs.rs` (the worker is now
handed the login first, as it is), and the limit on a live quorum queue (four messages taken
at a limit of three, the rest refused).

## Bug fixes 6d: the configuration

1. **Redis fell back to a published password (medium).** Without `REDIS_PASSWORD` in `.env`,
   the Compose file, `worker-accounts.sh`, the deploy gate, the test stack and the end-to-end
   harness used `dev_redis_password`, the value in the repository's `.env.example`. Anyone who
   reached Redis's port with it had the default account, and with it every worker's encrypted
   sessions and resume leases. None of them has a default any more: Compose refuses to start
   (`REDIS_PASSWORD` is required for every service, as the file is read whole),
   `worker-accounts.sh` stops, and the deploy gate refuses a deploy. `worker-accounts.sh`
   (run by `make up-deps` before Redis starts) also refuses the published value itself, for
   an `.env` copied from the example. `make env`, which creates `.env` from the example (CI
   does so), puts a random password in place of an empty one or the published one.
2. **A worker could run Lua scripts in Redis (medium).** A worker's account allowed `EVAL`
   and `EVALSHA`, for one compare-and-delete of its resume lease. Redis checks a script's
   keys against the account, but a script that loops holds Redis for every worker until an
   administrator kills it. The lease is now released by a transaction (`WATCH`, `GET`, then
   `MULTI`/`DEL`/`EXEC`, discarded by Redis if the lease changed after the read:
   `RedisSessionStore.release_lease`), and the accounts allow `watch unwatch multi exec`
   instead of `eval evalsha`; `FCALL` was never allowed. A worker with the old SDK under the
   new accounts, or the reverse, cannot release its lease early; the lease then expires by
   itself, as after a crash.
3. **The test couriers were on unless switched off (low).** `ENABLE_DUMMY_PROVIDER` defaulted
   to true in the Engine and the Compose file: a production that forgot the setting offered
   `dummy` and `demosite`, couriers anyone can fake. It now defaults to false. A development
   `.env` sets it to true (the example does; one written earlier needs the line); the test
   stack and the end-to-end tests set it themselves, and `Config::for_tests` keeps them on.
   An Engine started without the line switches both off in its database; started again with
   it, it switches them back on.

To apply on a running stack: add `REDIS_PASSWORD` (a long random value) and
`ENABLE_DUMMY_PROVIDER=true` to `.env`, then `make up-deps` (it writes the accounts with the
new password and recreates Redis; Redis keeps nothing on disk, so a lookup waiting for a
person's answer at that moment loses its saved session and is retried), and restart the
workers so they run the new SDK. Until `REDIS_PASSWORD` is set, every Compose command fails,
the automatic update's deploys included: its check of a commit then fails and the commit is
recorded as refused, so after fixing `.env` approve it (`auto-update.sh --approve <sha>`) or
wait for the next one. Change the password by hand as above, not through the automatic
update: it does not recreate Redis, so its check fails once with the new password.

Left as they are: a script already cached in Redis cannot be run by a worker either (both
`EVALSHA` and `EVAL` are refused). Compose started by hand, bypassing `make up-deps`, accepts
the published value (only `worker-accounts.sh` refuses it). A quoted password in `.env`
(`REDIS_PASSWORD="…"`) is read with its quotes by `worker-accounts.sh` but without them by
Compose, so the two disagree (as before; `make env` writes none). The SDK's own Redis tests
are skipped when they find no Redis they can sign in to; the deploy gate counts a skip as a
failure. The committed `.env.example` gets an empty
`REDIS_PASSWORD=` when this is committed.

Tested: `tests/test_resume_lease.py` (a lease taken over between the read and the delete is
left to its new holder; the release by its holder, by a stranger, twice), the worker
accounts on a separate Redis (lease taken and released; `EVAL`, `EVALSHA`, `FCALL` and
another worker's keys inside `MULTI` refused), `tests/test_worker_integration.py` (scripts
refused to a worker's account, after `make worker-accounts`), `courier-ai-repair/tests/
test_deploy_gate.py` (no password: the deploy is refused), `src/config.rs` (the test
couriers off unless switched on), the Compose file refused without a password, and `make
env` (the published value and an empty one replaced, a chosen one kept, the file private).

## Bug fixes 7a: tests and CI

The second review's remaining items (Review_1.html, checked again against the code).

1. **A test of 6d broke the type check of the adapters (high, introduced in 6d).** The
   test of the lease release patched methods in a way mypy refuses; `mypy` over
   `courier-adapters` (the deploy gate's check, and CI's adapter job) failed, so every
   deploy was refused; CI's AI repair job failed too, since its deploy-gate test runs that
   check on the real adapters. The test now patches through `monkeypatch`.
2. **Sandbox and browser tests skipped quietly in CI (medium).** Where bubblewrap or the
   browser could not start, those tests were skipped and CI stayed green. CI now lets
   bubblewrap create its namespaces (Ubuntu's AppArmor forbids it by default), installs the
   kernel headers the seccomp tests read, and sets `REQUIRE_EVERY_TEST=1`: with it, a test
   of the AI service that skips fails (`courier-ai-repair/tests/conftest.py`). On a
   developer's machine they still skip.
3. **CI never started the AI-written couriers' workers nor built the AI image (low).** The
   container job now runs `make deploy`, as the automatic update does (the stack, the
   workers' tokens, every courier's worker, and `deployed-ok.sh`'s second look), then the
   smoke test, then builds the AI repair service's image.
4. **Scans of one minute reversed on newest-first pages (low).** Five demo parsers
   (democargo, demoexpress, demoparcel, demopost, demosite) sorted by time only, which keeps
   a newest-first page's order for scans of the same moment. They now use
   `tables.in_time_order`, as the others do. The demo site's own scans are hours apart, so
   no result changed.

Tested: `courier-adapters/tests/test_bug_fixes_7a.py` (newest-first and oldest-first pages
with two scans of one minute; the old sort fails it), the hook with a skip in a test and in a
fixture (fail with the setting, skip without; an expected failure stays one), the whole AI
suite with `REQUIRE_EVERY_TEST=1` on this machine (nothing skipped), `mypy` over every
project, and the Compose file with every profile from the committed `.env.example`.

## Bug fixes 7b: how often the public API may be called

**The public API had no rate limit (medium).** One API key could send requests without end,
and anyone could try wrong keys as fast as the Engine answers. Now
(`api/rate_limit.rs`, checked in `api/auth.rs`):

- each API key may make `API_RATE_LIMIT_PER_MINUTE` requests a minute (default 120), at most
  a minute's worth at once, refilled evenly;
- requests whose key is missing or refused may come `API_REFUSED_LIMIT_PER_MINUTE` times a
  minute (default 30) from one address. Requests with a valid key never use that allowance, so
  a client is never held back by someone else's wrong keys from the same address;
- over either: `429 rate_limited` with `Retry-After` (whole seconds). 0 turns a limit off.

A refused key is still looked up first (one indexed query): refusing an address before
the lookup would let someone's wrong keys block a valid key from the same address. The limit
slows the trying of keys; it does not save that query.

The address is the connection's own, never a header a client can write (`X-Forwarded-For`);
an IPv6 address counts by its /64, the block one client is given, and an IPv4 address written
as IPv6 as itself.
Behind Docker's port forwarding or a proxy, every client is one address; only requests
without a valid key share it. The counts are in the Engine's memory: a restart forgets them,
and at most 100,000 keys or addresses are tracked (buckets that are full again are forgotten
first, at most one sweep a second; beyond that a new one is not limited). `/healthz` and
`/readyz` are not limited, nor is the internal API (workers and the repair service, each with
a token). The Engine's tests and the end-to-end harness switch the limits off, since they poll
many times a second; the human interface already shows a 429 as "cannot be reached, try
again", and stays signed in.

Left as they are: wrong keys typed into the human interface all come from its container's
address, so they share one allowance (valid keys never do). A key over its limit is still
marked as used before its 429. The test stack (`infrastructure/test-stack/stack.sh`) keeps
the defaults, as production does.

Tested: `courier-engine/tests/bug_fixes_7b.rs` (a key's allowance and `Retry-After`; another
key from the same address; refused keys limited per address while a valid key from it is
not; another address; 0 is no limit; a real socket served as `serve` does), the limiter's
unit tests (refill, never more than a minute's worth, a full table, a request that read the
clock earlier, IPv6 by /64), the defaults, and
`courier-human-interface/tests/test_app.py` (a 429 shown as unavailable, still signed in).
Three mutations of the checks and the header, all caught.

## Bug fixes 7c: names and addresses in what the AI is given

**Names and street addresses from courier pages reached the model and the repository
(medium).** The scrubber (`ai_repair/scrub.py`) removed tracking numbers, e-mail addresses and
phone numbers only. It now also replaces names (`Person Name`) and street addresses (`1 Example
Street`) where the answer labels them:

- in JSON, a field named for a person (`consignee_name`, `receiver`, `received_by`,
  `delivered_to`, …) or a person's address (`delivery_address`, `shipper_address`, …); any
  `name` or address field under a person (`"receiver": {"name": …}`); a bare `address`,
  `street` or `landmark` at the top of the answer. In an event, a `name` is a status and a bare
  `address` is the hub's, so both stay;
- in a page, the value after such a label, after a colon or a spaced dash ("Received by: …",
  "Receiver Name - …", also behind a closing tag) or in the next cell (`<td>Consignee</td>
  <td>…</td>`, `<dt>Shipper</dt><dd>…</dd>`, a value inside a link). The label must begin its
  cell or line, so "Delivered to consignee" stays; a label followed by another label or a
  column header ("Date", "Pincode", "Origin": a header row), or by "NA", "-", stays.
  Indentation is kept;
- in a JSON answer, each text is scrubbed on its own, so a pattern never reaches across the
  document's quotes and commas (an HTML fragment inside a field could otherwise have broken
  the document or swallowed the next field).

Every pattern is bounded (a tag's attributes at most 200 characters, a value at most 200 and
ending in a visible character), so a page made to be slow takes linear time: 1 MB of unclosed
tags is scrubbed in about 0.3 s (it took 86 s before the review). The e-mail pattern, older than
this fix, was quadratic too (a 1 MB run of letters without "@" took many minutes); an address
now starts only where a run of its characters starts, and its parts are bounded. A tracking
number in the cell after a label keeps its placeholder.

Accepted trade-offs: a location after "Delivered to:" or "Address" becomes a placeholder too;
a company in a `shipper` or `customer` field becomes `Person Name`; a value inside a script's
code (`receiver: 'Ravi'`) is replaced up to the end of its line.

A cell after a label cell that holds something else (`<div>Receiver</div><div>Delivered</div>`)
is replaced too. Field names are scrubbed like values, so two names that differ only by an
e-mail address, phone or tracking number become one, and the last value is kept (as before).

Not recognized: a list of names under a person field (`"receiver": ["…"]`), an answer that is
JSON written as text, a name in an attribute (`<input value="…">`), a label and its value on separate
lines without a colon, a name the page does not label, a table whose header row holds the labels
with the people in the rows below, and a person's address under a wrapper field (`"data":
{"address": …}`). The pages the agent reads live while it works go to the model unchanged.

Tested: `courier-ai-repair/tests/test_scrub.py` (labelled values in cells, definition lists,
spans after a colon and plain lines; header rows, statuses, words containing a label and empty
values left alone; JSON person and address fields, nested ones, event names and hub addresses
kept, e-mail and IP address fields kept; HTML inside JSON text; dash and closing-tag
separators, links, indentation; header rows of cells; three pages made to be slow, each within
two seconds; a megabyte without "@"; a tracking number after a label). Ten mutations,
all caught.

## Bug fixes 7d: an AppArmor profile for the AI container

**The AI container ran without AppArmor (medium).** Docker's default profile forbids every
mount, which bubblewrap needs, so the container ran `apparmor=unconfined` (S2b). There is now a
profile of its own, `infrastructure/apparmor/courier-ai-repair`: Docker's default profile
(`docker-default`) rule for rule, without its "deny mount", plus `userns`, `mount` and
`pivot_root` for bubblewrap. Like Docker's current template, it accepts signals from the
container runtime (`runc`, `crun`), which on Ubuntu 24.04 and later run under profiles of their
own: without that, `docker stop` would be refused. Everything else docker-default forbids stays forbidden: writes to
`/proc` and `/proc/sys` (but `kernel/shm*`), `sysrq-trigger`, `kcore`, writes to `/sys` (but
cgroups), `/sys/firmware`, `/sys/kernel/security`, and signals and ptrace from other profiles.
The container has no capability and runs as an unprivileged user, so the kernel lets it mount
only inside a namespace of its own. A process could mount `/proc` or `/sys` again at another
path inside its namespace, where the path rules no longer apply; the kernel itself still
refuses those writes to a user without capabilities, so this loses a second line of defence,
not the first. POSIX message queues are refused (AppArmor 4 mediates them; nothing here uses
them).

Loading a profile into the kernel needs root, which this project never uses on its own. To
switch it on:

1. `make apparmor` (asks for sudo; copies the profile to `/etc/apparmor.d/`, so it stays
   loaded after a reboot, and loads it);
2. set `AI_REPAIR_APPARMOR=courier-ai-repair` in `.env`;
3. `make up-ai`, then `make check-ai`, which checks the sandbox and the browser inside the
   running container.

Until step 2 the container stays `unconfined`, as before. With the setting but without the
profile loaded, Docker refuses to start the container, so it never runs unprotected by
mistake. The profile uses AppArmor 4's rules (`abi <abi/4.0>`, `userns`), which need Ubuntu
24.04 or later; it was compiled here with `apparmor_parser` 5.0.2 without loading it.

Tested: the profile compiles (`apparmor_parser -Q -K`); Compose renders `apparmor=unconfined`
without the setting and `apparmor=courier-ai-repair` with it. On 2026-12-04 the owner loaded it
and set it: the container ran as `courier-ai-repair (enforce)`, `make check-ai` passed every
check (the sandbox's ruff, mypy, tests, no network, no secrets, read-only files; the browser
opening a page and refusing an address not approved; GitHub; the model), and `docker restart`
stopped it in under a second.

## Bug fixes 8a: an adapter that crashes is repaired too

Section 3 of the review of 1 December (Review_1.html, "Self-repair gaps"): many breakages
never opened a repair.

**A crash of the adapter's own code was never counted (medium).** Only an answer the adapter
could not read (PARSE_ERROR, SCHEMA_DRIFT) or a shipment suddenly "not found" opened a repair.
An adapter that raised an unexpected exception (a `KeyError` on a changed page) failed every
lookup as INTERNAL, was retried, and nothing else happened. Now the SDK
(`courier_adapter_sdk/worker.py`, `crashed_on_answer`) sends the answer the adapter was
reading with such a failure, and the Engine (`repairs::record_failure`) counts an INTERNAL
failure that carries an answer like an unreadable one; the repair prompt names it. An
INTERNAL failure carries an answer only when

- the adapter had read an answer in that execution (a crash before it fetched anything
  carries none);
- the exception is not one of the SDK's own (an address the fence refused, a login that could
  not be fetched);
- it is not the session store's or the broker's (`redis`, `aio_pika`, `aiormq`, `pamqp`,
  `asyncio`), not the courier's (any `httpx` error, so a second request answered with 503
  through `raise_for_status` too), and not the machine's (`OSError`, such as a socket reset or
  a TLS failure, `MemoryError`, `RecursionError`).

The answer goes through the same login hiding as an unreadable one, and the exception's text
stays in the worker's log.

Considered and left out:

- **Timeouts and courier errors** (ADAPTER_TIMEOUT, NETWORK_*, HTTP_5XX) are still not
  counted: they come mostly from a courier that is down or slow, and counting them would
  start AI runs for adapters that are not broken.
- **A lower threshold for couriers with few shipments.** Opening a repair once every
  shipment a courier follows has failed broke fifteen existing tests: in each, only the
  failing shipments were in view, as they often are, and one or two odd pages then started an
  AI run. A courier that keeps failing below the threshold is to be reported by the alerts
  (a later step); `admin request-repair` opens a repair by hand.
- **Pushing twice when "published" is not reported**: already handled; the next claim of the
  task finds its pull request (bug fixes 2, item 9).

Tested: `courier-adapters/tests/test_bug_fixes_8a.py` (a crash while reading sends the answer,
with the login hidden; a session store, fence, network or time-budget failure and a crash
before any answer send none; the courier's and the machine's errors are not counted as
crashes), `tests/test_evidence.py` (an adapter's `RuntimeError` now sends the answer; a
courier's server error does not) and `courier-engine/tests/bug_fixes_8a.rs` (three crashes with the answer open a repair,
two do not); `tests/repairs.rs` also checks that INTERNAL without the answer and
ADAPTER_TIMEOUT with one keep no sample. Six mutations, all caught.

## Bug fixes 8b: the failed lookups run again once the fix is in

**The lookups that opened a repair were never run again (medium).** Lookups held while the
adapter was under repair start again by themselves, but the ones whose failures opened the
repair had already ended as FAILURE. They waited for their next poll (hours away after the
back-off) or, on a courier that is not polled, for someone to press refresh.

Now `repairs::merged` (the AI service reports that the repair's pull request was merged)
moves the next poll of those shipments to the end of the deploy grace (`DEPLOY_GRACE_MINUTES`,
15 minutes), in the same transaction (`repairs::look_up_again`). The shipments are those of the
repair's failure samples (that adapter, the version repaired) that are not archived or
finished and whose last lookup failed or said "not found" (a repair also opens when shipments
shown before are suddenly "not found", Phase 12; the review found those were left out at
first). Polling then decides as it always does: a shipment
nobody follows any more, finished or given up gets no lookup; one whose courier is still held
waits five minutes more; each runs with its own organization's login. Nothing else changes:

- only a repair moves polls (a new courier's build has no failed lookups);
- an earlier poll stays where it is;
- a shipment busy at that moment (its row locked) is left alone, never waited for: the
  result being handled schedules its next lookup;
- a second report of the same merge is refused as before, and moves nothing.

Not looked up again: a shipment whose sample was dropped (ten are kept per adapter) or that
failed on an older version, and a lookup still running at the merge that then fails on the
old adapter; these wait for their next poll or a refresh, as before.

Tested: `courier-engine/tests/bug_fixes_8b.rs` (after the merge, a failed shipment of a courier
that is never polled is due in 15 minutes and polling then starts its lookup; shipments
suddenly "not found" are due too; a finished one and one whose last lookup worked are not
moved; an earlier poll stays; a repeated report moves nothing). Five mutations, all caught.

## Bug fixes 8c: a daily cap on the AI's runs

**Nothing limited how often the AI ran (medium).** Each repair is capped at three a day per
adapter, but new couriers were not counted, and nothing capped the total: many broken adapters,
or couriers added by many organizations (5 a day each), each became a run of the AI model, paid
for or rate limited.

- **`AI_TASKS_PER_DAY`** (default 20; 0: no limit): the Engine hands the AI repair service at
  most that many repairs in 24 hours (`repairs::claim_limited`, called by
  `POST /internal/v1/repairs/claim`). Since the review of Phase 4, new couriers are not counted
  and never wait for it: the owner wants no daily limit on starting unknown couriers, and the
  optional token caps (`AI_TOKENS_PER_DAY`, `AI_TOKENS_PER_ORGANIZATION_PER_DAY`) bound their
  cost instead. The other repairs wait,
  pending, and are handed out as the day's count falls. Claims are counted one at a time (an
  advisory lock), so several at once cannot together pass the cap. A task handed out again
  after its service went silent counts once against the cap, though it is another run of the
  model (at most three per task, `MAX_CLAIMS`). Silent tasks are still given up as before, cap
  or not.
- **A person is needed** and this is recorded, once a day, in the audit log (with a warning in
  the Engine's log):
  - `repair.cap_reached`: the day's repairs are used up and repairs are waiting;
  - `repair.needs_person`: an adapter keeps failing (the threshold reached again) after its
    three repairs of the day; no fourth opens. Not recorded: one waiting out the six-hour
    pause after a failed repair, with repairs left; one whose third repair is still under way
    (waiting, worked on, or in review); failures from before a merged fix had time to be
    deployed (the review found the last two recorded at first).

  The alerts (a later step) are to send these to someone; until then they are found with
  `SELECT * FROM audit_log WHERE action IN ('repair.cap_reached', 'repair.needs_person')`.
- The limit on couriers an organization adds (5 a day) existed then; it was removed in Phase 3
  of the intake (the owner wants no daily limit on new couriers): the optional token caps bound
  the cost.

Left as they are: repairs and new couriers wait in one queue, oldest first, so many new
couriers can delay a repair (putting repairs first could instead starve new couriers); while
the cap is reached, each claim (once a minute) looks through a day of the audit log for the
day's record, which is cheap at today's volumes (an index on the audit log's action would
make it a point lookup).

Tested: `courier-engine/tests/bug_fixes_8c.rs` (two a day: the third waits, a day later it is
handed out, 0 is no limit; told once, and not when nothing waits; twelve claims at once with a
cap of four hand out four; the endpoint keeps to the configured cap; an adapter failing after
three repairs today is recorded once and gets no fourth; one with repairs left opens a repair
instead; one waiting out a pause, or whose third repair is waiting, is not recorded). Nine
mutations, all caught; removing the
lock is caught by the twelve claims at once in two runs out of three (a race), never missed
with it in place.

## Bug fixes 9a: the status mappings over the API

Section 3 of the review ("One common result"): a courier's wording that no mapping covers is
stored as UNKNOWN until someone maps it, and only the command line could list such wordings and
map them. Now platform admins can over the API (`courier-engine/src/api/status_mappings.rs`):

| Route | What it does |
|---|---|
| `GET /v1/status-mappings[?provider_code=&limit=&cursor=]` | the mappings, page by page |
| `GET /v1/status-mappings/unmapped[?provider_code=&limit=&cursor=]` | wordings no mapping covers, most frequent first, with an example description, page by page |
| `PUT /v1/status-mappings` `{provider_code, raw_status, normalized_status}` | maps a wording (creating or replacing the mapping) and applies it to the stored events and shipments |
| `DELETE /v1/status-mappings?provider_code=&raw_status=` | removes a mapping; the events become UNKNOWN again |

The field names are the ones the rest of the API and the database use (`provider_code`,
`normalized_status`). A list answers `{items, next_cursor}`; `next_cursor` is given only when
another page exists, and is passed back as `cursor`.

- **Only platform admins.** A mapping belongs to a courier every organization shares, so an
  organization's users and admins get 403 (`admins_only`).
- **The same code as the command line** (`services::mappings`): the stored events and the
  shipments' statuses follow in the same transaction, and each change is audited, now with the
  admin who made it (`actor_id` is the admin's user id, as other actions record a user; the
  command line records none).
- **Input.** `status` must be one of the eight statuses, written in capitals; `raw_status` 1 to
  200 characters; unknown fields, a limit outside 1-200 and NUL characters (also as `%00` in a
  query) are refused with 422. Lists hold at most 200 rows.
- **Courier text.** `raw_status` is returned exactly as stored, since a mapping must name it
  exactly (JSON escapes any control character); the example description is courier text and
  is shown without control characters, at most 200 characters.
- **Large remaps.** A change is applied to every stored event and shipment with that wording
  in one transaction, within the API's request time (`REQUEST_TIMEOUT_MS`, 10 s). A wording
  carried by tens of thousands of shipments may take longer: the API then answers 504
  `timeout` and the whole change is rolled back (nothing applied; results of that courier
  waited meanwhile). Such a remap is done with the command line (`admin set-status-mapping`),
  which has no time limit. (Found by the review; left so, as a longer limit for one route
  would let it hold a courier's results longer.)
- **AI-proposed mappings: not built**, by the owner's choice. The adapters turn a courier's
  wording into seven fixed codes that every courier's migration maps, so an unmapped wording
  means an adapter put out something unexpected: an admin maps it here or asks for a repair.

Tested: `courier-engine/tests/bug_fixes_9a.rs` (members and organization admins get 403 on
every route and change nothing, no key 401; an admin lists an unmapped wording with control
characters exactly, its example without them, maps it, the stored event follows, the audit
names the admin, the list shows it and the unmapped list is empty, removing it makes the event
UNKNOWN again, removing it twice is 404; an unknown courier 404; an empty, too long or NUL
wording, an unknown or lower-case status, an unknown field, a bad limit and NUL in a query
are refused and change nothing). Seven mutations, all caught.

## Bug fixes 9b: alerts

Section 3 of the review ("Alerts"): nothing told anyone when something needed a person. The
Engine now raises an alert, stores it, and lists it to platform admins
(`GET /v1/alerts[?kind=&cursor=&limit=]`, `admin list-alerts [--kind]`).

Four kinds, kept simple by the owner's choice (2026-12-04). A first version had nine kinds and
a periodic scan for adapters failing below the repair threshold; every review round found a
new edge case in when that scan should alert, so it was dropped.

| Kind | Raised when |
|---|---|
| `adapter_failing` | an adapter keeps failing: the Engine opened a repair for it |
| `adapter_repaired` | that repair's pull request was merged |
| `build_failed` | a new courier's adapter could not be built (every time it becomes failed) |
| `challenge_waiting` | a CAPTCHA or one-time code waits for a person's answer |

- **Triggers, so none is forgotten** (migration 0038). A build is marked failed in four
  places; a trigger sees every one, in the same transaction as the change.
- **An alert never stops the change.** `raise_alert` catches its own errors (PostgreSQL logs a
  warning).
- **Raised once.** Each alert has a unique key (the kind and the id of what it is about).
- **No courier text or personal data.** An alert holds codes and ids only: no tracking number,
  wording, prompt, failure message or login.
- **Platform admins only**; organization users and admins get 403. `kind`, `limit` (1-200)
  and `cursor` are checked (422), unknown parameters refused. A cursor whose alert was deleted
  gives an empty page, as the other lists do. `next_cursor` is given only when another page
  exists.
- **Kept 90 days**, then deleted by the maintenance pass.

Tested: `courier-engine/tests/bug_fixes_9b.rs` (three failures raise one `adapter_failing`,
two do not; a merge raises one `adapter_repaired`, twice reported still one; a new courier's
build task is no failing adapter; two build failures with a rebuild between give two alerts,
staying failed none, no failure text copied; a challenge raises one without its prompt; an
alert that cannot be stored leaves the change in place; 90-day deletion; the API: 403 for
others, 401 without a key, paging returns every alert once, newest first, with no empty last
page, bad parameters 422).


## Audit 2026-12-04: the whole system read through

A read-only audit of every part found 18 medium and 71 low problems and no high one. All were
fixed in one round, except where noted. Owner's decisions: only organization admins store
courier logins; new setups get random passwords and a non-superuser database account for the
Engine, and the owner rotates the live ones (`make rotate-passwords`); alerts cut to four kinds
(bug fixes 9b above).

**Engine**
- M4: storing or taking back a courier login needs an organization's admin (or a platform
  admin); a plain user gets 403 `not_allowed_to_manage_logins`.
- M16: a repair the AI service checked in dry run is stored with `dry_run` (migration 0039)
  and listed as "dry run", not as a failed repair. It still counts as a try without a fix.
- M18: lookups of a rate-limited courier that waited in the queue reached the worker together
  and were called back to back. `job.track`/`job.resume` now carry `min_interval_ms` (at most
  an hour), and the worker waits that long between the calls it starts, before it reports
  the job started (so the wait is queue time, not execution time); a first delivery whose
  wait ran past its queue deadline is dropped, as one that arrived late.
- M15: the two events parked in `engine.events.dlq` were the forged results of the S3 attack
  test, refused as they should be. `make cleanup-test-leftovers ARGS=--purge-events-dlq` purges
  them; without that flag the queue is kept, as it is also where real refused events wait.
- Bad query strings answer 422 in the API's own shape, bad paths 404 (were plain-text 400);
  unknown fields in a tracking request or an answer are refused; internal errors are logged
  with their messages, not their Debug form (which holds a database row's detail); `/readyz`
  says only whether something is parked; text limits count characters; unreadable dead letters
  are stored once and dead letters are deleted with the shipments' retention; a lookup somebody
  asked for, held back for a never-polled courier that is switched off or has no usable login,
  is held instead of dropped; the broker tests delete their queues when they fail.
- Not changed (L1): a wrong key is checked against the database before the per-address limit.
  Checking the address first would let one client's wrong keys lock out every valid key from a
  shared address (bug fixes 7b); the cost left is one indexed lookup.

**Adapters and SDK**
- A page or answer about another tracking number than the one asked for is refused
  (`WrongShipment`, a parse error sent without the page: it is somebody else's shipment).
- The evidence depth fits the Engine's JSON limit, and a success answer too deep or holding a
  lone surrogate is sent as valid text (the Engine refused the whole result).
- A worker shutting down starts no delivery that was waiting for a slot.
- "Not found" is looked for in the shipment's own section; a place without a comma is a city;
  more Indian date forms; the status column is never the date column; a lost session is
  `AUTH_EXPIRED`; a network failure is a network error; a session too large to store fails
  without a retry (each retry sent a new SMS); a WORKER_ID over 100 characters stops the worker
  at start; `body: null` is sent; demo couriers default to `http://demo-site:8090`.
- Undone after review (L21): 400/404/410 were made retried server errors so as not to open
  repairs; that hid a courier that moved its page (which answers 404), so they go to the parser
  again and a repair, as before.

**AI repair**
- The deploy gate accepts a new courier whose login is optional (it refused every one).
- Numbers in JSON answers are scrubbed (a numeric AWB or phone reached the model); fixtures are
  scrubbed of every number the task knows, all before the phone rule (a 10-digit AWB became the
  phone placeholder); more phone and landline forms; a turn tag in a page cannot forge a turn;
  an error class outside the known names is shown as UNKNOWN; the browser proxy connects only
  to hosts the page gate allows; symlinks in the workspace are refused; a branch whose pull
  request could not be opened is deleted when GitHub confirms none exists; the Claude Code
  version in the image is pinned (the install script itself is still fetched unpinned).
- Left for the owner: a courier that redirects to another host name needs it approved; a CDN
  host that served a static file is reachable by the browser afterwards; the gate cannot tell a
  required login from an optional one when both give the same compose file (the reviewer of
  the pull request sees the migration).

**Human interface**
- Sign-in has a form token and a throttle of failed sign-ins (20 a minute; behind Docker's
  port mapping every browser shares it, as all reach the Engine from one address anyway; an
  attempt takes its place before the Engine is asked); the Engine's 429 says "try again in a
  minute"; signing in ends the earlier session; one small request checks a key; an odd Engine
  answer is "unavailable", not a crash; a warning at start when cookies are not Secure on a
  public address.

**Setup, CI and tests**
- `make env` makes random PostgreSQL and RabbitMQ passwords too; scripts warn when a password
  is still the published example; `make rotate-passwords` rotates the live ones and creates
  the Engine's own database account (`courier_engine`, no superuser), which the Engine and its
  migrations now use.
- Networks: the data stores are on an internal network; workers and the AI container cannot
  reach PostgreSQL, and the AI container not Redis or RabbitMQ either. Workers still reach the
  Engine's internal port (they need it for logins and answers).
- `.env` is read by one parser that never runs it as shell; secrets are kept off command lines;
  containers drop capabilities and have memory and process limits; images and CI actions are
  pinned; the Engine's RabbitMQ account may touch only the topology's own names; the AI
  container's AppArmor profile is the default; CI has a dependency and shell audit; e2e fails
  instead of skipping without Redis, and its timing checks are less tight.
- `make cleanup-test-leftovers` removes test queues, the queues of removed couriers and, only
  with `--purge-events-dlq`, the two forged events (the owner runs it, after looking at them).
- Left: per-worker RabbitMQ accounts in e2e (needs an Engine change); worker health checks (the
  SDK has no health signal).

Tested: each fix has a test of the broken case and a neighbouring one; security-relevant fixes
were mutation-checked (the fix removed, a test failed, restored). An independent review of all
changes found 2 medium problems per part; they are fixed above (scrubbing order, throttle
race, 404s hidden, spacing after job.started, switched-off couriers' held lookups, the manual
test stack's user).

## Intake Phase 4: a courier's domain, secrets pinned to hosts, automatic approval

- **What opens.** An approved site opens its registrable domain (public suffix list snapshot in
  `courier-contracts/`), never a public suffix or shared hosting (denylist). Requests without
  secrets may reach any host under it written out in full; a login or an answer goes only to the
  approved host and to hosts the courier's own page sent it to (critique H1). The agent's HTTP
  client, its browser's page gate, the trial run, the guard and the deploy gate all apply this.
- **Look-alikes.** Hosts are compared by whole labels after the public suffix list: a punycode
  label, an IP address, a trailing dot, a user part or `skyking.co.evil.com` is never under
  `skyking.co`. Names resolving inside are refused when connecting, as before (DNS rebinding,
  NAT64, 6to4, Teredo).
- **Automatic approval** needs Wikidata's official website on the same registrable domain, no
  requester secrets ever, no near-miss of a live courier's domain, and a passing negative control
  (a made-up number answered "not found"); otherwise a platform admin decides.
- **Left for the owner.** The workers' SDK fence still trusts every literal host in the adapter's
  files, so in production an adapter could send a login to any host under the domain written in
  its code; the trial's secret pinning, the pull-request review and the deploy gate bound this.
  The deploy gate cannot see which domain the Engine approved: it checks the hosts against the
  `domain:` line of the commit itself (written by the templates; a changed line is refused).
  The domain's age (RDAP, critique H2) is not checked; the negative control and the review stand
  in for it. The public suffix list snapshot must be refreshed now and then (a contracts test
  warns after 180 days).

## Intake Phase 6: any method, any organization

- **A request is never lost for a missing login.** A courier that needs a login nobody in the
  caller's scope gave answers `409 needs_login` with the request's id and the kinds asked for
  (names only); the request is kept and starts once the login is given (`PUT
  /v1/tracking-requests/{id}/extras`, `courier login-for`). Only the request's own user may give
  it (anyone else: 404, so its existence is not told); at most 10 per request and day; a value is
  never echoed, logged or put in an error.
- **Each organization's login is its own.** What a user of organization B gives is stored in B's
  scope and used only for B's own shipments (`org:B`), never for a shared one or another
  organization's, never for a repair or a build of a courier B did not add. It is marked verified
  by B's first lookup the courier answered. A platform admin (no organization) cannot give a
  typed secret this way: it would become every organization's login.
- **A build pauses instead of failing.** `needs_login` (the agent says the courier answers only
  with a login, of canonical kinds; refused while a login is stored) pauses the build; only the
  platform's or the adding organization's login resumes it. After 7 days it fails and the held
  secrets of the courier are deleted, not only revoked (the ciphertext is gone). `needs_host`
  names a host outside the domain: a public name under a company's own registrable domain, never
  an address, internal or punycode name, public suffix, shared hosting, paste site or file
  sharing (`courier-contracts/paste_denylist.txt`, read by the Engine and the AI service alike).
- **Hosts outside the domain** wait for one platform admin, who approves exactly the waiting host:
  `doc` is read by the AI once, as plain text (`read_doc`: one GET, no cookie, no login, no
  custom header, never in `allowed()`); `api` (only a host the AI asked for) becomes one of the
  courier's hosts and closes its domain, as the deploy gate requires. A user's link to a paste
  or file-sharing site is refused at intake.
- **The trial proves the claims.** A new courier is proposed only if a number a user waits for
  gave tracking events ("not found", or a person being asked, is not data). With a login, a
  second run without it decides whether the login is required; the agent's
  `credential` must be what the runs show. The run without a login fills no placeholder at all.
  A challenge in the trial is put to a person through the agent's own question flow (at most 3
  per task); the answer exists only in memory and is hidden from everything shown or committed.
- **An admin's tracking address** keeps only scheme, host, port and path readable; its query and
  fragment are stored encrypted (bound to the courier's row) and reach the AI only as
  `{{link.full}}`, filled as a whole address and only where a login may go. Migration 0054 cut
  the queries already stored (the courier's link must be given again if it needed one). A link is
  never a login: the worker and the build get logins without `link_full`.
- **More repair signals, without false alarms.** Timeouts and sign-ins that keep ending count
  toward a repair only when the version answered nobody since the first of them and they span at
  least two hours; a moved address (a block or server error after a redirect elsewhere, 404 or
  410) counts like an unreadable answer. Attempts the reaper closed (worker lost, no worker in
  time) count toward `adapter_degraded`, against the newest version.

## Phase 7: no online tracking, updates recorded by hand, courier notices

- **"No online tracking" is never the AI's word about a live courier.** The Engine takes the
  verdict only from a site search for a courier being built (no own site; its own site carries
  no tracking word) or from the agent building a new courier. A repair's verdict is ignored, a
  courier with an adapter is never marked, an unknown verdict kind is refused (422). The agent's
  tool refuses before a page of the approved site answered, and while a stored login was not
  used. A missing search key, a failed search, an unreachable site, a name under three letters,
  or a courier that tracking portals list is never a verdict. Tests: phase7_offline.rs,
  test_discover.py, test_agent.py.
- **Updates recorded by hand stay inside the recording organization.** Only the request's owner
  or an admin of the owner's organization may record one (anyone else: 404, the same as an
  unknown id). They are never shown through another organization's request on a shared
  shipment, never change the shared shipment's status or its polling, are never courier
  wordings to map or to propose mappings for, and never count as "found" for a repair's trial.
  The text is one line without control or direction characters, at most 2,000 characters; the
  audit records ids only. Tests: phase7_manual.rs.
- **Courier notices tell only who waits.** An organization is told only when its own users wait
  on the courier, with its own request ids; the platform's webhook gets no request ids. A notice
  carries a fixed reason word, never the courier's name, a number or the failure's text (a
  courier page's words, markup included). Sending keeps the fence of challenge webhooks: an
  address changed behind the API's back to a private one is dropped. Tests: phase7_notices.rs.
- **Automatic rounds and re-checks spend AI only for somebody.** A failed build starts again
  after 1, 3 and 7 days and a re-check after 60 days only while an active request waits on the
  courier; a courier whose merged adapter waits to be deployed is never built a second time.

## Phase 8: hands-free, kept sign-ins and browser state, the terminal's pictures

- **Hands-free defaults change no rule about what runs.** The AI repair service now opens real
  pull requests by default (`AI_REPAIR_DRY_RUN=false`) and uses Claude (`claude-code`); the
  automatic update still pulls merged pull requests only, so nothing the AI writes runs before
  a person merges it. The ai-repair container also runs with `no-new-privileges` (bubblewrap
  needs no setuid). Tests: test_claude.py.
- **The automatic update runs as a user service, never as root.** install.sh writes
  `~/.config/systemd/user/courier-auto-update.service` under umask 077, refuses to set it up as
  root or for a checkout whose path holds a newline, `%`, `$`, a quote or a backslash (it would
  write lines of its own into the unit), never overwrites a unit someone changed (the new one
  goes beside it as `.service.new`), and only prints the one root command lingering needs.
  Tests: test_install.py (stand-in systemctl and loginctl, a throwaway HOME).
- **A kept sign-in stays the login owner's.** AI-written adapters may use
  `ctx.saved_login.load/save/forget` and `relogin_fields`; the saved-login store's private names
  stay refused by the guard, so another organization's signed-in state is out of an adapter's
  reach. The trial keeps sign-ins in memory for its own run only. Tests: test_guard.py,
  test_trial.py.
- **A paused browser resumes with its own cookies only.** When a lookup that used the browser
  pauses for a person, the worker keeps the context's cookies and local storage of the
  adapter's own hosts (another site's are dropped), at most 128 KiB, sealed with the session
  (AES-256-GCM, bound to its reference, with its lifetime). The adapter never sees the key; one
  it puts in its session itself is dropped and the guard refuses the name, so it cannot plant
  cookies for the resume. A malformed state is ignored. Tests: test_browser.py, test_sessions.py,
  test_guard.py.
- **The CLI's pictures are only drawn, never interpreted.** The inline protocols get the
  picture's bytes in base64; the PNG decoder checks every chunk's CRC, the size before it
  allocates, and inflates no more than the header announces (a zip bomb is refused); picture
  programs run on a private temporary copy with a list of arguments and a timeout. A question
  the AI wrote from a courier's page is marked as such. Tests: test_courier_cli.py.
- **A repair is tried on what it failed on.** The trial looks up, live, a number a sample of the
  task failed on (same scope rule as the samples); failing the same way again fails the trial.
  The samples are those of the version being repaired, older ones only when it left none, and
  labelled so. Tests: phase3_repair.rs, test_trial.py.
- **Small fixes.** A host under a rejected site's domain is refused too (phase1_discovery.rs); a
  courier inserted by hand with an empty address is searched for; a task nobody picks up raises
  `needs_person` after 6 hours, when its courier's pause lifts (phase3_repair.rs); the adapters'
  CI job runs every test (bubblewrap, the browser and Redis there; a skip fails).

## Phase 9 (items 0 and 0b): a site approved by proof, the first result, plain stages

- **No person approves a site; nothing the service writes approves one either.** The repair
  service reports up to five candidates. The Engine checks each again from its address alone
  (no IP address or `xn--` name; no public suffix, shared hosting, paste or file host; the
  courier's name in the domain; not within two edits of another live courier's domain) and
  takes the first that passes. Evidence (a page claiming to be the courier, a forged "official
  website") can only withhold a login, never let a site in. Tests: phase9_site_proof.rs,
  discovery.rs unit tests, test_discover.py.
- **The build is the proof.** A made-up number of the same shape is asked first and last and
  must be "not found"; the requester's own number must give events. An echo site (data for any
  number) is never built: the next candidate is tried, and no pull request is made. A failed
  proof is never the agent's to fix. Tests: test_service.py, test_trial.py.
- **A login goes only to a confirmed site.** A requester's held login is released to a site the
  system chose only once a public lookup of a requester's own number proved it. The strong
  checks (exactly the name or Wikidata's own website, the name on its page, a form, no bot wall)
  are only a hint: Wikidata is editable by anyone, a domain that is exactly the name can be
  registered by anyone, and the page is the site's own word (review of Phase 9). A requester's
  link is only a hint for the search, never the site by itself, and only an https one. A login
  released for a candidate that then failed goes back to being held. A
  courier reachable only with a login on an unconfirmed site fails plainly; nobody is asked and
  the login is never sent. Tests: phase9_site_proof.rs.
- **The first result is the courier's own answer, checked like a worker's.** Only for the
  running build's claim, only for a waiting shipment of its courier that the build may read
  (shared, or the login owner's; never another organization's private one), only the
  requester's own number (never the made-up one or one the agent found), with the contract's
  checks and no control or direction characters. It is never shown to the model. No lookup is
  scheduled before the reviewed adapter runs. Tests: phase9_first_result.rs, test_service.py,
  test_trial.py.
- **A review steers the one rebuild only as data.** Only the repository owner's and writers'
  comments are taken (a stranger's are dropped), without control characters, cut to 4000
  characters, and quoted after a warning in the prompt. Tests: test_github.py.
- **Users see plain stages.** Backend steps (building, reviews, approvals, repairs) are in
  `detail_stage` for platform admins only. Tests: dto.rs unit tests.

## Phase 9 (the edge cases): personal data, private numbers, unreachable sites, people who leave

- **A stranger's details are masked before a courier's text is stored (A15).** Phone numbers
  (Indian shapes, and any number written with a "+" country code), e-mail addresses, one-time
  codes ("OTP 482913") and the name after "delivered to", "received by" and the like become
  `[phone]`, `[email]`, `OTP [code]` and `[name]`; a role ("Delivered to SELF", "Received by
  security") stays. The wording is masked for every shipment (it keys the courier's shared
  status mappings); the description and the place are masked on a shipment other
  organizations may share, and kept for one organization's own (`org:`, `priv:`). The shipment's
  own number is never taken for a phone number. Events stored before are masked once by the
  maintenance loop. The scanner is hand-written and linear (a 20 000-character text in well
  under a second). A wording still holding a long number or an "@" never goes to the AI's
  status-mapping list, and the AI's scrubber also blanks a table column headed "Receiver" or
  "POD Name" and international numbers. Tests: text.rs unit tests, phase9_data.rs,
  test_scrub.py.
- **A phone number or an e-mail address given as the number is private (A16).** Its shipment is
  the organization's own (`priv:org:<id>`, or `priv:user:<id>` without one): never shared with
  another organization, never a trial number of an AI build, never in a webhook. An explicit
  label wins ("LR 9876543210" is a lorry receipt and shared as before). Tests: phase9_data.rs,
  phase9_couriers.rs.
- **Number keys (A12).** Two spellings of a number are one shipment also across look-alike
  Cyrillic and Greek letters, other scripts' digits and symbols ("AB/12" and "AB12"); the
  number sent to the courier is never changed by this. Old rows are re-keyed by maintenance. A
  digits-only number shorter than the courier's same-length all-digit examples is tried once
  with left zeros after a "not found"; a number with a letter never is.
- **A courier whose site stops answering is left alone (A17).** Five courier-side failures
  (timeouts, refused connections, 5xx, rate limits, blocks) of at least two shipments within 30
  minutes open its breaker for 1 hour, then 4, then 24; one shipment is probed when it ends and
  an answer closes it. One bad number cannot open it. Nothing is polled or retried while it is
  open; new requests are kept and say when. Before a timeout repair the AI service probes the
  site (at most two fenced GETs); a site that does not answer ends the task without the AI and
  without counting a try. Tests: phase9_couriers.rs, test_service.py.
- **A bot wall is not the system's to defeat (A19).** The SDK recognises the big vendors' walls by
  their own markers only (a page that merely names a vendor is not one) and raises
  `Blocked("bot_wall: <vendor>")`; the Engine pauses the courier for a day, opens no repair, and
  a build that meets one for every waiting number fails for good. The prompt tells the agent to
  stop at one. Tests: test_botwall.py, phase9_couriers.rs.
- **Public CAPTCHAs (A20).** The user whose own lookup raised a CAPTCHA on the platform's login
  may answer it (no secret of the platform is in a picture check); OTPs and logins of the
  platform's login stay with platform admins; another user of the same organization sees
  nothing. Tests: phase9_people.rs.
- **Logins (A22).** A refused login raises one alert and tells only its own organization's
  webhook (the platform's for the platform's login); a login may carry an expiry, warned about
  once 7 days before. Values never appear. Tests: phase9_people.rs.
- **People and organizations who leave (A23).** Disabling a user revokes their keys at once,
  moves their requests to a colleague of the same organization (or ends them) and deletes the
  secrets they typed that are still held. An organization's admin may disable only the other
  users of their organization, never a platform admin. Disabling an organization revokes its
  keys and logins, ends its requests, expires its challenges and deletes its webhook. Keys are
  listed by prefix only. Tests: phase9_people.rs.
- **Status webhooks (A10).** A status change is sent to each organization with an active
  request on the shipment, with only its own request ids and the new and previous status: no
  number, courier wording or name.

## Phase 10: the whole-system test (2026-12-09) and its fixes

- **A site only the guess named is not proven by its own requester's number (R1).** Anyone may
  register a domain that is exactly a courier's name and prove it with a number of their own.
  A site no independent source names (Wikidata, the keyless search, Tavily) still gives its
  requester the first result and its adapter is built, but it is not proven: nobody's login is
  released there, and the `site_chosen` alert says `proven: false` with why, until a platform
  admin confirms it (`courier approve`). Tests: phase9_site_proof.rs
  (a_site_only_the_guess_named_is_not_proven_by_its_own_requesters_number).
- **The proof is recorded with the first result (R2).** The service sends a first result only
  from a trial that proved the site, so the Engine marks the site proven then. A task claimed
  again after its pull request was opened reports that pull request without a trial; the proof
  is no longer lost. Tests: phase9_first_result.rs (a_first_result_proves_a_site_a_search_named).
- **A courier with no online tracking gets that answer (B2, R3).** When the AI found no tracking
  on the last candidate and on every candidate of the round, the courier is marked as having no
  online tracking (by the agent; looked at again after `ENGINE_NO_TRACKING_RECHECK_DAYS`, on a
  fresh round), and its users are told to ask the courier and record what it says. Any other
  failure among the candidates (a site that was down, a wrong proof) still searches again in
  the next round. Tests: phase9_site_proof.rs.
- **The page's own fixed values are not a login (B1).** A tracking page may send a fixed key or
  a shared e-mail for every visitor. The prompt says such values belong in the adapter, and the
  agent's `needs_login` is refused once a trial proved the site, or once an answer of the
  courier (its own request, the page after typing, or a request of the page) held a requester's
  number with at least two dates without anyone's login. Data read with a stored login never
  counts. Tests: test_agent.py (needs_login tests).
- **People are asked only for what they can answer (B3, B4).** A request whose lookup waits for
  a person names what is asked (a one-time code, a picture check, a login, a signed-in session)
  and sends the requester to `courier challenges` only when they may answer it; one on the
  platform's own login says the service's staff answer it. Who may answer is unchanged (OTPs
  and logins of the platform's login stay with platform admins). Tests: interventions.rs,
  dto.rs unit tests.
- **Messages.** The CLI asks "Did you mean one of these couriers?" without the API's field
  names; times are given to the minute in UTC; short ids are unique among those listed and a
  challenge's picture file carries its whole id; `courier track` waits in a terminal and prints
  the result and each event's place. `stack.sh ai` runs in dry run with
  `TEST_STACK_AI_DRY_RUN=true`. Tests: test_courier_cli.py.
- **A first result from a site the operator or a platform admin set (2026-12-09).** Such a
  site needs no proof, so a passing trial's result for a waiting user's number is shown at
  once, before the merge, as a proven site's is. Both the task's numbers (`requester`) and the
  build's spec (`site_trusted`) must say so; a site a search found is still proved first, and
  an address an organization typed in itself (`adder`) gets no result before the merge: the
  Engine refuses one for it too. Only the Engine's numbers are sent, never the agent's own.
  Tests: phase9_first_result.rs, test_service.py.
- **A dry run is no failed try (2026-12-09).** A build in dry run is not counted as a failure,
  not built again by itself (it spent tokens again every 10 minutes or so and told the user a try did not
  work) and never gives the courier up; `admin retry-provider` starts a new round. Tests:
  phase9_first_result.rs (a_dry_run_build_is_no_failed_try_and_the_courier_is_not_built_again).
