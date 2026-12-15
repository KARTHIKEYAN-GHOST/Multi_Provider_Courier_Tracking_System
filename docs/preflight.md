# What a worker checks before it takes work (DAF Phase 17)

A worker that cannot do its job should say so once, not fail every person's run. Since this phase each
worker checks itself when it starts and takes nothing from its queue until it passed.

## The checks

| Check | What it shows | When |
|---|---|---|
| `program` | the adapter's key and version, the HTML reader, the certificate authorities | always |
| `messages` | a job as the Engine sends it can be read and written | always |
| `fence` | the adapter cannot reach an address inside the machine's network | always |
| `browser` | the browser starts in its box, runs a page's script and cannot reach inside either | full checks, adapters with a browser |

No check asks a site or uses a login. Each has its own time limit (5 seconds, the browser 60). One that
fails, hangs or is missing is a failure. The Engine decides which must be there, not the worker.

**Full or quick.** The Engine keeps a proof for each *environment*: digests of the adapter with the SDK and
of the installed packages, the Python, the browser. The quick checks are enough when a full pass for exactly
this environment is under 7 days old. Another set of stored logins asks for the quick checks again: no check
uses a login. A worker that runs for longer
does the full checks again beside its work.

## When a worker does not pass

- It takes no work and tries again after 2, 10, 30 and 60 seconds, then every 5 minutes.
- Once the failure has lasted 90 seconds, a person who starts a general task is told at once
  (`task_not_checked`), and a run at a set time is recorded as not started with that reason; the schedule
  itself goes on. Courier lookups wait in the queue, as they do while a worker is down.
- If it fails for 5 minutes, a platform admin gets the existing alert `needs_person`, with the reason
  `preflight_failed`, at most once a day.
- With several copies of a worker, one that works keeps the task open. After a broken update the old worker
  counts as working for up to 11 minutes; until then a run waits in the queue, as before.
- An older worker, from before this phase, never says that it works: if a newer copy beside it fails, general
  tasks are refused for up to 15 minutes after the last failure.
- A check that fails later, while the worker runs, does not stop that worker; the Engine starts no new run.

If the Engine cannot be reached, the worker does the full checks, decides by itself and reports later. An
older Engine or an older worker without these checks goes on as before (`nothing reported`).

## The look at the site

An adapter may name the public page its task begins on, and what must be on it:

```python
start_page: ClassVar[str] = "https://shop.example/search"
start_page_has: ClassVar[tuple[str, ...]] = ("form#search", "input[name=q]")
```

After each change, and at most every 7 days, the worker opens that page: no login, nothing filled in, nothing
clicked. Several copies that start together may each open it. In a browser the page's own scripts run, as for
any visitor, within the adapter's fence. A paused site, or one that just stopped answering, is left alone. The result is `as_expected`, `changed` (with the selectors that found nothing), `unreachable` or
`blocked`.

**It blocks nothing.** The framework's text (09 §18) stops a task until this look is good. Here a
stopped task would never fail, and so never be repaired by the AI; a failing one is. An administrator sees a
`changed` page before the first person does. Adapters that name no page are not looked at; none of the couriers
names one today.

The checks and the look use a browser of their own, closed afterwards. While a look or a weekly check runs
beside browser jobs, the container needs room for it: raise `BROWSER_WORKER_MEM_LIMIT` if such a worker is
stopped for lack of memory.

## Seeing it

`courier preflight` lists every courier and task with what is wrong; `courier preflight <task>` shows everything
of one. Platform admins only (`GET /v1/preflight[?task=]`). Telemetry: `preflight.done` and `canary.done`
([telemetry.md](telemetry.md)); a failure that repeats is written once.

**Deploy order:** Engines before workers, as always.
