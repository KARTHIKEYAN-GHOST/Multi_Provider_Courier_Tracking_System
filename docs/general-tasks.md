# Any task, not only courier tracking (DAF Phases 13 and 14)

The system runs any task that is described in `tasks/` and has an adapter. Courier tracking is one
of them and keeps its own command; everything else uses one general way.

## Using a task

| What | Command | HTTP |
|---|---|---|
| See what the system does | `courier tasks` | `GET /v1/tasks` |
| See what one task needs | `courier tasks demo-desk` | `GET /v1/tasks/{task}` |
| Run it | `courier run demo-desk summary text="one two"` | `POST /v1/tasks/{task}/runs` with `{request, inputs}` |
| Your runs | `courier runs` | `GET /v1/runs` |
| The result, or why there is none | `courier result <id>` | `GET /v1/runs/{id}` |
| What the site asks | asked in the terminal | `GET /v1/runs/{id}/questions`, answered at `POST /v1/interventions/{id}/response` |

The flow is the couriers' flow: the Engine checks what was given, queues the run, a worker does it,
a question of the site goes to the person who asked, and the result comes back by itself.

`state` is `waiting`, `running`, `needs_answer`, `done`, `nothing_found`, `not_possible` or
`failed`, and `message` says the same in a sentence. `ended` says that nothing more will happen.

## When it cannot be done

Nobody is left without an answer:

| Situation | Answer |
|---|---|
| No such task | `unknown_task` (404), with the tasks there are |
| The task does not do that | `unknown_request`, with what it does |
| Wrong or missing inputs | `validation_failed`, with every problem and what the task needs; a value is never repeated |
| It needs a login nobody stored, or the site refused the stored one | `task_needs_login`, `login_refused` |
| Paused by an administrator, the site is down, 20 runs under way | `task_paused`, `site_unreachable`, `too_many_runs` |
| The adapter finds that it cannot be done | state `not_possible`, with the adapter's reason |
| Anything else went wrong | state `failed`, with the reason in plain words |

## Promises

- A run belongs to the person who asked. No colleague, organization admin or platform admin can read
  it or answer its questions through the API. One exception: when the site wants the platform's own
  account signed in again, the platform's admins see and answer that question.
- A task that does something that cannot be taken back (an irreversible step in its `task.json`) is
  begun once, even if every server restarts in the middle. The Engine gives it one attempt, and the
  worker asks the Engine (`POST /internal/v1/runs/begin`) before it begins: the database lets one
  execution begin, ever. Without that answer it does not begin. So the worker of such a task needs
  its token (`make worker-tokens`). If it fails in any way but `not_possible` the user is told to check before running it again.
- Nothing runs a task again by itself after it ended.
- The same inputs given twice while a run is under way are one run.
- A result is shown only if it has the shape the task promises.
- Inputs and results are deleted with the retention settings, like a parcel's history. Secrets are
  refused as inputs: they are stored once as a login, encrypted (`courier login <task>`).

## Asking for a task that does not exist yet (DAF Phase 14)

Say what you want done; the AI builds it.

```
courier ask "the price of a book at www.examplebooks.com"
courier asked                                        # what you asked for
courier asked 0193a1b2 --approve title="Emma"        # approve the draft with an example
courier asked 0193a1b2 --change "also the delivery time"
```

| Step | State | What happens |
|---|---|---|
| 1 | `drafting` | The AI writes a draft: what the task is called, what it needs and gives back, which sites it uses, what cannot be undone. It opens nothing. |
| 2 | `waiting_for_approval` | You read it and approve it with one example per request, or say what to change. Nothing is built before that. |
| 3 | `building` | The AI looks at the site, writes the adapter and tries it with your example. What only you have (a code, a sign-in) is asked of you. |
| 4 | `in_review` | It passed. `first_results` holds what your example gave. A person reviews the pull request. |
| 5 | `installing`, `ready` | Merged and deployed; everybody can run it. |
| | `not_possible`, `failed` | It ends with the reason in `message`. |

HTTP: `POST /v1/task-requests` `{need, site?}`, `GET /v1/task-requests[/{id}]`, `POST …/{id}/approve`
`{examples: {request: inputs}}`, `POST …/{id}/revise` `{comment}`, `DELETE …/{id}`.

What holds while a task is built:

- **The approved shape decides.** The Engine compares the trial's result with the schema that was
  approved. The AI cannot change it, then or in a later repair.
- **Nothing is done for real.** A request that cannot be undone is tried up to its last step
  (`ctx.point_of_no_return()`); after it nothing runs. While a task with such a request is built or
  repaired, only requests that read (GET) leave the machine, for its other requests too and whatever the
  adapter does; the AI's browser has no background workers then. So the last step is new to everyone:
  check the first real run. A site where signing in or looking something up needs another kind of request
  cannot be tried, and the build ends saying so: ask for the reading part as a task of its own. A site
  that changes something on a plain GET cannot be recognised.
- **What you wrote stays yours.** The draft may not repeat your numbers or e-mail addresses, and your
  examples and the site's answers are kept out of the repository by the leak check. Very short values (two
  letters, three digits) cannot be told from ordinary code. The task itself is seen by everybody.
- **Withdrawing stops the work** (`courier asked <id> --remove`): the AI stops within a few steps, and a
  pull request waiting for its review is closed. The tokens used until then still count.
- **A task that was merged but not installed within 6 hours** is reported as failed and an administrator is
  alerted (`task_not_installed`); it becomes ready by itself once it is installed.
- **Only the approved sites** are reached, by the AI and by the adapter.
- The task's files are written from the draft by a template (`agent/ai_repair/taskspec.py`), never by
  the model, and the deploy gate takes nothing else.

When the site changes later and runs fail, the AI repairs the adapter with the same example and proposes
the fix. It may change the adapter only.

## Adding a task by hand

1. `tasks/<id>/task.json`: the manifest ([task-manifest.md](task-manifest.md)). Stages: `queue`, then
   one stage with the handler `work` for each request type. `parameters` describes the inputs.
2. `tasks/<id>/service.json`: the title, the method, the login kinds if it signs in, and for each
   request type a title and the JSON Schema of its result.
3. `workers/adapters/<id with _>/`: a `TaskAdapter` (`courier_adapter_sdk/tasks.py`) with `run`, and
   `run_resumed` if it asks questions. `raise NotPossible("...")` is what the user reads. Call
   `ctx.point_of_no_return()` right before anything that cannot be taken back.
4. Its queue and dead-letter queue in `contracts/topology.yaml`, and its worker in Compose.

The schemas are a small part of JSON Schema in which every rule is enforced; a schema with any other
rule is refused when the Engine starts. A broken task is logged and left out, the others are offered.
`tasks/demo-desk` is the example; it contacts nobody and is offered only with the test couriers.

## Not yet

- A task the AI builds has no stored login: whatever the site needs of the person is asked on each run.
- Files as inputs or results, delivery to a folder, e-mail or webhook, and schedules: Phase 15. A task
  that declares them is refused when it is loaded.
- One run may take 10 minutes of work at most.
