# The transport ladder and the passive miner (DAF Phase 7)

A step of a lookup can be done four ways, each cheaper than the one before:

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

The courier's own domain is the registered domain of the run's first request. A request to any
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
| `const` | empty | yes |
| `unknown` | none of the above | not explained |
| `secret` | `h:REDACTED` | never |
| `fingerprint` | device or behaviour telemetry (`sensor_data`, `_px` ...) | never, browser only |

A non-empty value that never changes cannot be told apart from a session value, because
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
lookup stage takes human input. So today every courier step stays on the browser. The ladder
only takes effect for a task whose manifest declares `transport` on a step.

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

- probing on (it starts off, and only a person turns it on);
- a step state that allows it;
- an endpoint that is still a candidate (drift demotes before use);
- not a retry, not during a hold or a repair, and the task not in recording or supervised.

A probe also needs the owner's live budget, at most one probe per run, and the per-day limit.
Plans for one job are taken one at a time, under the job's row lock. A probe handed out stays
counted against the budget, whatever the worker reports.
The budget's level caps the probe (spec 14 §5): `L1` is the zero-traffic `hybrid:tap`
comparison, `L2` the `hybrid:inpage` shadow (one request per probed run) and `L4` `direct`.
`L2` and `L4` are given only with the courier's terms confirmed. A shadow probe whose precheck
fails sends nothing and demotes the step (14 §6.1); the real path failing first does not. A
mined journal is emptied, except while its run's exception is open (the network trace stays
with the agent's evidence, 13 §9); then once the handoff closes, or after 30 days. (`L3`, in-page as the primary,
is gate T2's promotion, not a probe budget.) `neverDirect` caps a step at `hybrid:inpage`.

**The step contract (worker).** `transport.py` `run_step`, used as `JobContext.step(stage, step, Step(...))`:

- A failed precheck sends nothing and uses the browser.
- A failed or invalid primary falls back to the browser in the same run, but only when the step
  is read-only and sequence-neutral.
- Any other failure, and any stop condition, is `Ambiguous`. It is not retried. Its attempt is
  still reported, so the Engine trips the switch or demotes the step.

Equivalence checks:

- `byte`: sha256 equal;
- `events`: the same tracking events and status;
- `text`: equal after masking timestamps;
- `tap`: the same value, to the last digit.

Each attempt comes back with the result as `metrics.transport`. It counts only when it matches
a plan the Engine handed out (`daf_transport_plans`), so a worker cannot report a probe it was
not given. Every attempt is kept in `daf_transport_attempts` (append-only) and as a
`transport.attempt` telemetry event. Owner decisions and automatic demotions or trips go to the
audit log.

## The owner's commands

```text
courier transport [<courier>]                       # switch, steps, endpoint catalogue
courier transport switch all|<courier> on|off        # probing (on also clears a trip)
courier transport budget <courier> <stage> <step> --level L1 --total 20 --per-day 5 --days 7
courier transport promote|ban|reject|reset <courier> <stage> <step>
```

The API behind them is `GET /v1/transport`, `POST /v1/transport/switch`, and
`POST /v1/tasks/{key}/transport/{stage}/{step}/budget|decide`. All of it is for platform admins
only.

## Tables (migration 0080)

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
