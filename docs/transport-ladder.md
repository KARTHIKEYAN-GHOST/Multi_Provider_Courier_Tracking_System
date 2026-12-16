# The transport ladder and the passive miner (DAF Phases 7 and 16)

A step of a lookup, or of any other task, can be done four ways, each cheaper than the one before:

| Rung | What runs |
|---|---|
| `browser` | the page, as a person would use it (always kept working) |
| `hybrid:tap` | the browser, reading a value from the page's own network answer |
| `hybrid:inpage` | a request made from inside the page (its cookies and session) |
| `direct` | a plain HTTP request, no browser |

Nothing goes past the browser by itself. A step goes up a rung only when all of these hold: the
task manifest allows it, the miner finds the step's request fully explained, a person turns
probing on, the owner gives a probe budget, the cheaper way gives the same result as the browser
10 times, and the owner signs off. Any doubt sends the step back to the browser.

## M14: the passive miner

**The journal (worker).** Every lookup records a network journal v2 (`workers/courier_adapter_sdk/journal_v2.py`).
It is sent with the result as `metrics.journal`, at most 100 lines. Each request line holds:

- its host;
- its path template, with value-like parts replaced (`{n}` for numbers, `{x}` for anything else);
- the step it belongs to;
- whether it went to a third party;
- each field's name, place (query, form, JSON) and shape (`s:digits:10`).

Each answer line holds its status, its content type, whether it was a download, and the JSON keys
and hidden form inputs it carried.

Values are never written. Each field value appears only as a fingerprint keyed to the run
(`h:` followed by 8 hex digits). The key is made in memory when the run starts and is wiped when
it ends. Inside one run, equal values have equal fingerprints. Across runs they cannot be linked.

Some values are written as `h:REDACTED` and are never fingerprinted: logins, codes, names,
values shaped like account numbers, and so on. The run's own tracking number is the one
exception. It is declared as a run parameter (`metrics.run_params`), so it is fingerprinted
whatever its shape.

A name or path part that may itself be a value is not written. That covers:

- a name holding 6 digits in a row, or holding the run's own number;
- a path part with digits, more than 24 characters, 6 capitals, the run's number, or a dot
  outside a known file name.

A task's inputs (the first nine) are declared the same way. So are the **fixed values** a step
declares in the adapter (`Step(constants={"lang": "en"})`, DAF Phase 16), as `config.<name>`.

The site's own domain is the registered domain of the run's first request. A request to any
other domain is third party: only its host and path template are kept.

Each line and attempt is checked against the contract before sending. One that does not fit is
dropped. Telemetry never fails a lookup.

The Engine accepts only names, templates and digests in these fields:

- a path template may hold no digit;
- a field name may not hold 6 digits in a row;
- a fingerprint must be `h:` followed by 8 hex digits, or `h:REDACTED`;
- any unknown key rejects the result.

**The catalogue (Engine).** `services/transport.rs` `mine` runs every 30 s. It makes no network
traffic and uses no tokens. Each journal is read once and then emptied. Requests are grouped
into endpoints by step, method, host, path template and field names. Each parameter is classed
by where its value came from:

| Class | Meaning | Eligible |
|---|---|---|
| `param` | equals the run's tracking number | yes |
| `token:response` | equals a value an earlier answer of the same run carried | yes |
| `config` | equals a fixed value the adapter declares for the step | yes |
| `const` | empty | yes |
| `unknown` | none of the above | not explained |
| `secret` | `h:REDACTED` | never |
| `fingerprint` | device or behaviour telemetry (`sensor_data`, `_px` ...) | never, browser only |

Scripts, styles and beacons of the site itself are not counted as requests of the step: only
documents, XHR and fetch are (and what an adapter sends with `ctx.http()`). What a page's answers
carried (JSON keys, hidden inputs) is read too, so a value the page got and sends on is
explained.

A non-empty value that never changes and is not declared cannot be told apart from a session value, because
fingerprints cannot be linked across runs. Such a value is `unknown`, which keeps the step on
the browser. This is on purpose.

An endpoint becomes a **candidate** when all of these hold:

- the manifest allows its step a rung above the browser;
- the stage has no human input and is not listed in `neverProbe`;
- the step is not irreversible;
- no request of the step goes to a third party;
- its template (parameters and their classes) stayed the same and fully explained for 5 runs in
  a row.

Two changes count as **drift**, and both demote the step at once:

- the endpoint's template changes;
- the step's requests are no longer its one endpoint (a field added or removed makes another
  endpoint).

A journal the miner cannot read is dropped, so it never holds up the rest.

The courier task (`tasks/courier-tracking/task.json`) declares no transport block, and its
lookup stage takes human input. So today every courier step stays on the browser.

## Any task (DAF Phase 16)

**Whose rules.** A general task's steps are judged by its own `task.json`. Its rules are kept with
its definition when it is registered (`task/ladder.rs`), and read again for every plan and every
journal: a release that no longer allows a step holds from its first run.

**What a task says**, on a step of a stage without `humanInput`:

```json
"transport": {
  "current": "browser", "allowed": ["browser", "hybrid:tap", "hybrid:inpage"], "neverDirect": true,
  "properties": {"readOnly": true, "sequenceNeutral": true}, "budgetMs": 10000,
  "promotion": {"shadowRequired": 10, "minParameterSets": 2, "primaryRunsRequired": 10, "browserKeepAliveEvery": 10}
}
```

`promotion` may ask for more care than these numbers, never for less (a task of risk class A may ask
for 5 shadows).

**What an adapter writes.** Open the page first, then do the part that brings the data as a step:

```python
await page.goto(f"{self.base_url}/prices")
return await ctx.step("do_price", "read", Step(
    browser=by_hand,                 # fill, click, wait, read: runs today, and as the fallback
    candidate=in_page,               # (await page.fetch("/api/prices", params={...})).json()
    rung="hybrid:inpage",            # or "hybrid:tap" with page.tapped("/api/prices")
    equal=json_equal("generated_at"), equivalence="json", constants={"lang": "en"}))
```

- `page.fetch` asks the page's own site from inside the page (GET, or a POST of a form or JSON). It
  goes through the adapter's fence like everything the page asks. Another site is refused.
- `page.tapped(path)` gives the newest answer the page already got. Nothing is sent.
  What makes the page ask (open, fill, click) comes before the step, and `browser` then only reads the
  screen: once promoted, the tap runs instead of `browser`.
- An answer of 400 or more, or a protection page, is a stop condition.
- A candidate can do only what its rung says: `page.fetch` works in an in-page candidate and nowhere
  else, `ctx.http()` is refused in a tap or in-page one, and no candidate can click, fill or open a page.
- `constants` are texts written out in the code; the deploy gate refuses anything computed there.
- Every value a request sends is looked at, also inside JSON objects and lists. What cannot be read (a
  file upload, plain text) shows as `body.unread`, and the step stays on the browser. A value in the path
  (`/orders/{x}`) is not looked at: the comparisons and your approval are what guards there.

**AI-built tasks.** The draft says `asks_person: false` only for a request that reads and needs no
sign-in, code or CAPTCHA. Only such a request's step gets the block above, up to
`hybrid:inpage`. The trial runs the browser's way; the other way is first tried by an approved
shadow.

**What cannot be had.** A task that asks the person for something stays on the browser for that
request, and so does what cannot be taken back. Nothing here proposes a step with the help of the
AI: the proposal is what `courier transport <task>` shows. A run slower than usual is not left out
of probing (14 §5 would).

## M15: the ladder

```text
browser_only → candidate ─T1 owner budget─► approved_shadow → shadowing (k/10) → promotable
  ─T2 owner─► primary_with_fallback ─10 runs, 0 fallbacks─► promoted
```

- These demote a step: a mismatch, a failed probe, drift, or a fallback. Demoted steps need a
  new owner budget. A second demotion within 30 days sends the step back to `candidate`.
- A stop condition makes the step `rejected` and turns probing off for that courier. Stop
  conditions are: a login, error or expired page, an unexpected status, a security notice, or a
  dead session after a probe.
- `rejected` and `banned` change only by the owner's hand.

**The plan.** Before a step that has a cheaper implementation, the worker asks
`POST /internal/v1/transport/plan` (worker token; its own running job only). It gets one of
these back:

- `browser`;
- `shadow`: the browser result is used; the cheaper one runs once, is compared, and is thrown
  away;
- `primary`;
- `keepalive_browser`: every 10th run of a promoted step.

Anything but the browser needs all of these:

- the rung that was approved, still allowed by the task;
- probing on (it starts off, and only a person turns it on);
- a step state that allows it;
- an endpoint that is still a candidate (drift demotes before use);
- the adapter that was compared: its version and a digest of its files, so a change that forgot to
  raise the version counts too. With another one the step is compared again from
  nothing (`adapter_changed`); it needs a live budget for that;
- not a run that asked a person something;
- not a retry, not during a hold or a repair, and the task not in recording or supervised.

A probe also needs the owner's live budget, at most one probe per run, and the per-day limit.
Plans for one job are taken one at a time, under the job's row lock. A probe handed out stays
counted against the budget, whatever the worker reports.
The budget's level is the one rung approved (spec 14 §5): `L1` is the zero-traffic `hybrid:tap`
comparison, `L2` the `hybrid:inpage` shadow (one request per probed run) and `L4` `direct`.
`L2` and `L4` are given only with the courier's terms confirmed. A shadow probe whose precheck
fails sends nothing and demotes the step (14 §6.1); the real path failing first does not. A
mined journal is emptied, except while its run's exception is open (the network trace stays
with the agent's evidence, 13 §9); then once the handoff closes, or after 30 days. (`L3`, in-page as the primary,
is gate T2's promotion, not a probe budget.) `neverDirect` caps a step at `hybrid:inpage`.

**The step contract (worker).** `transport.py` `run_step`, used as `JobContext.step(stage, step, Step(...))`:

- The cheaper way runs only when it is written for the approved rung (`Step.rung`), only for
  `budgetMs`, and never after `ctx.point_of_no_return()`.
- A probe is not begun when the run's own time could run out over it.
- A failed precheck sends nothing and uses the browser.
- A failed or invalid primary falls back to the browser in the same run, but only when the step
  is read-only and sequence-neutral.
- Any other failure, and any stop condition, is `Ambiguous`. It is not retried. Its attempt is
  still reported, so the Engine trips the switch or demotes the step.

Equivalence checks:

- `byte`: sha256 equal;
- `events`: the same tracking events and status;
- `text`: equal after masking timestamps;
- `tap`: the same value, to the last digit;
- `json`: the same JSON, without the keys named (`json_equal("generated_at")`);
- `csv`: the same cells in the same rows (`csv_equal`).

A step that does not say `readOnly: true` gets no rung but the tap: comparing means doing it twice.

A step is promotable after 10 equal shadows in a row with at least 2 different inputs (1 when the
request has none), once every
kind of result it ever gave (`Step.variant`) was among them.

Each attempt comes back with the result as `metrics.transport`. It counts only when it matches
a plan the Engine handed out (`daf_transport_plans`), so a worker cannot report a probe it was
not given. Every attempt is kept in `daf_transport_attempts` (append-only) and as a
`transport.attempt` telemetry event. Owner decisions and automatic demotions or trips go to the
audit log.

## The owner's commands

```text
courier transport [<courier or task>]                # switch, steps, what was measured, what to do next
courier transport switch all|<courier or task> on|off # probing (on also clears a trip)
courier transport budget <courier or task> <stage> <step> --level L1 --total 20 --per-day 5 --days 7
courier transport promote|ban|reject|reset <courier or task> <stage> <step>
```

The API behind them is `GET /v1/transport`, `POST /v1/transport/switch`, and
`POST /v1/tasks/{key}/transport/{stage}/{step}/budget|decide`. All of it is for platform admins
only.

`rung_not_written`: the adapter has no candidate for the approved rung; approve the other one.
When the site asks in another way, the step is a candidate again after five runs, for a new approval.

Deploy the Engine before the workers: an older Engine refuses results with the new measurements.
While two versions of one adapter run side by side, each change of version starts the comparison anew.

A step that proved itself on one rung may get a budget for the next one; it is then compared from
nothing, on the browser meanwhile.

## Tables (migrations 0080, 0095)

| Table | What it holds |
|---|---|
| `daf_run_journals` | each result's journal; emptied when mined |
| `daf_endpoints` | the values-free catalogue |
| `daf_endpoint_runs` | per-run aggregates; append-only |
| `daf_transport_steps` | each step's state |
| `daf_transport_switch` | the switch; no row means off |
| `daf_probe_budgets` | the owner's probe budgets |
| `daf_transport_plans` | every plan handed out |
| `daf_transport_attempts` | every attempt; append-only |
