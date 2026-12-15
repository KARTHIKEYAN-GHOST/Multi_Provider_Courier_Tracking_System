# Any task, not only courier tracking (DAF Phases 13 to 15)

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

`state` is `waiting`, `running`, `needs_answer`, `delivering`, `done`, `undelivered`, `nothing_found`,
`not_possible` or `failed`, and `message` says the same in a sentence. `ended` says that nothing more will happen.

## When it cannot be done

Nobody is left without an answer:

| Situation | Answer |
|---|---|
| No such task | `unknown_task` (404), with the tasks there are |
| The task does not do that | `unknown_request`, with what it does |
| Wrong or missing inputs | `validation_failed`, with every problem and what the task needs; a value is never repeated |
| It needs a login nobody stored, or the site refused the stored one | `task_needs_login`, `login_refused` |
| The stored login cannot be decrypted any more | `login_unreadable` |
| Paused by an administrator, the site is down, 20 runs under way | `task_paused`, `site_unreachable`, `too_many_runs` |
| The adapter finds that it cannot be done | state `not_possible`, with the adapter's reason |
| The result cannot go where it was asked to go | `cannot_deliver`, with what is missing; nothing is started |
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

## Files (DAF Phase 15)

```bash
courier run demo-desk report orders=orders.csv week_ending=2026-12-13
courier result 0193a1b2 --save results/
```

- An input that is a file is `{"type": "string", "format": "file", "fileTypes": ["csv"]}`. Through the API
  the file is sent first (`POST /v1/files?name=orders.csv`, the file as the body) and its id is the input.
- A file is its person's alone. It is always handed out as a download; no browser shows it.
- A file a task gives back is named in its manifest (an artifact with the validators `fileContainer` and
  `fileContent`) and described in `service.json` under `requests.<request>.files`: `title`, `optional`,
  `columns` and `minRows` (csv), `schema` (json), `mentions` (inputs whose value must stand in the file).
  The Engine checks it before the result is accepted: that it is the kind it says, and that its content is
  what the task promises. A result without its promised file is never shown.
- `generated: true` on a file means that the task made it itself because the site had none. Only a task with
  `allowGeneratedSubstitute` may do that, and it is said wherever the file is.
- Limits: 10 MB a file, 20 MB the files of one run, 100 MB uploaded files for one person, 1 GB that the runs of one
  person gave, 1 MB a JSON file that a task gives back. An upload that is
  not used goes after a day; the files of runs after `FILE_RETENTION_DAYS` (30; 0 keeps them with the run).

In an adapter: `file = await ctx.read_file(request.inputs["orders"])` (`file.name`, `.data`, `.text()`,
`.rows()`), and `ctx.give_file("report_csv", "report.csv", csv_file(columns, rows))`, after the last
question to the person. An adapter can make csv, json and text files; other kinds it can pass on.

## Where the result goes (DAF Phase 15)

The result is always kept with the run. `--deliver` (API: `"deliver": [...]`) sends it somewhere too:

| Target | What arrives | Set up by | The proof kept |
|---|---|---|---|
| `folder` | `<organization>/<task>/<date>_<run>/` with `result.json` and the files, whole or not at all | the operator: `ENGINE_DELIVERY_VOLUME` (`ENGINE_DELIVERY_DIR` without Docker) | path and SHA-256 of each file |
| `email`, `email:<address>` | the result as text, the files attached | the operator: `ENGINE_SMTP_*` | message id and the server's answer |
| `webhook` | a signed `run.finished` call; the files in it up to 5 MB together | an organization's admin: `PUT /v1/webhook` | delivery id and HTTP status |

- E-mail goes to the person's own address, or to one an admin of their organization listed
  (`courier recipients add books@partner.example.com`).
- A run whose result is still on its way is `delivering`. It is `done` only when everything arrived, with
  the proof; otherwise it is `undelivered`, with the reason. The result can be read in every case.
- What certainly did not arrive is tried again, six times in all. What may have arrived is never sent again by
  itself: the person looks, then says `courier delivery <run> arrived`, or `send` to send it again.

## At set times (DAF Phase 15)

```bash
courier schedule demo-desk summary text="one two" --every monday --at 08:00 --deliver email
courier schedules
courier schedules 0193a1b2 --pause        # or --resume, --remove
```

- The times are in the person's own time zone and follow its summer time: each
  time on the clock comes once on the day the clock goes back. `--cron "0 8 * * 1"` says any
  other times; at least 15 minutes lie between two.
- A run started so is an ordinary run of that person. When a time was missed (the system was off for more
  than an hour) or the run could not be started, the schedule says so, with how many times passed; nothing is made up for later.
- After ten refusals in a row it is paused, with the reason. Somebody who may no longer use the system
  gets no more runs.
- Something that cannot be undone is repeated only after the person confirmed exactly that.
- At most 20 schedules a person.

## A login for a task the AI built

Its site's sign-in is asked of the person at the first run. From then on an organization's admin can store
it once (`courier login <task>`): the worker then answers the sign-in itself, and runs at set times do not
wait for anybody. Everybody of the organization who runs the task uses that login, and its one-time codes are asked of whoever
runs it. The platform cannot store one login for every organization here. Once a person signed in to a run
themselves, the stored login is not used in it. If the site asks for the
same values again, the login counts as refused: it is not tried again, the person is asked as before, and the
admins are told. A login that lacks a value the site wants is not used. See [secrets.md](secrets.md).

## Not yet

- A one-time code or a picture check is always asked of the person: a run at a set time waits for the answer.
- A schedule in a task's own manifest is refused when it is loaded: a person sets the times.
- One run may take 10 minutes of work at most.

A step that only reads can later be done in a cheaper way than by the browser, once the owner approves:
[transport-ladder.md](transport-ladder.md).

After an update a task's worker first checks itself. While it does not pass, starting the task is refused at
once with the reason (`task_not_checked`): [preflight.md](preflight.md).
