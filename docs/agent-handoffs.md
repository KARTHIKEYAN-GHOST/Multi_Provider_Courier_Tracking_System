# Agent handoffs (DAF Phase 4: M8 + M9)

A lookup the program could not finish (its route says `"wake": "always"`, e.g. `PARSE_ERROR`,
`SCHEMA_DRIFT`, `AMBIGUOUS_*`) ends in run state `agent_review_required`. From there:

## The journal (`daf_handoffs`, migration 0077)

One row per event, append-only (no UPDATE, DELETE or TRUNCATE; rows go only with their job).
Key: `<job>:<attempt>:lookup`. The state is the fold of the rows (view `daf_handoff_state`).

| event | written by | when |
|---|---|---|
| `enqueued` | monitor | the job stopped for the agent; holds the code, wake-text version, allowed actions (ids only) |
| `wake_requested` | monitor | a separate event, written once |
| `followup` (1, 2) | monitor | 5 minutes after the last wake with nothing settled; never while a repair of the courier runs or the handoff waits for a person; never in the pass that woke it |
| `escalated` | monitor | after the 2nd follow-up, or at once on `unresolved`; audited `handoff.escalated` |
| `superseded` | monitor | a later lookup of the same shipment finished, the run was cancelled, or the shipment archived |
| `disposition` | agent only | `delivered` (lookup finished), `unresolved` (repair failed) or `waiting_user` |

The monitor runs every 5 s inside the Engine (`services::handoffs::run_monitor`).

## The agent finishes the lookup first (M9)

1. The repair task the Engine opens for the courier gets the stopped numbers among its trial
   numbers (`expect: failed`).
2. When the candidate fix passes its trial, the agent posts what it read for them to
   `POST /internal/v1/repairs/{id}/finished-lookups` (claim token required).
3. The Engine checks each checkpoint: the job is still `agent_review_required`, the handoff is
   open, and its actions include `finish`. Only then are the events stored (origin
   `agent_finish`), the shipment status recomputed and `delivered` written.
4. `AMBIGUOUS_*` allows only `inspect`: an answer may have been used, so the lookup is never
   finished by the agent; it stays paused and is followed up and escalated.
5. A repair that fails for good writes `unresolved` with a required action for the handoffs it
   could have tried (handed over before it was claimed, of a shipment its login may fill); the
   owner is told.
6. Only a shipment someone still waits for (an active request) is filled; each disposition is
   written once (a unique index), so two finishes at once never both deliver.

`courier handoffs` (platform admins; `GET /v1/handoffs`) lists them.

## Limits

- `waiting_user` is written by the monitor (DAF Phase 8, migration 0081) for a handoff the agent
  may only inspect: its route's only action is `inspect` (today: an answer whose result is
  unknown, `AMBIGUOUS_LOOKUP`). Such a handoff is no longer escalated to the owner; the person
  is told by the route's message to look again. It is written right after the wake. The handoff then waits
  for the person to look the shipment up again: no follow-up, no escalation, superseded when a
  later lookup finishes. Every other disposition is still written only by the agent's channel;
  the database refuses anything else from the monitor.
- A code routed `auto_retry` that may not be retried any more (09 §8) is handed over too, to
  inspect only (then `waiting_user`): many such closures are the Engine's own and nothing the
  agent can fix.
- One stopped number per repair trial (half of the 3 trial numbers); the rest are finished by
  later repairs or superseded by the next lookup.
- A result of an older run never reaches the user through the job itself: the job stays
  `FAILED`; the shipment shows the events.

## Waking the agent and telling the operator (DAF Phase 9)

- **The agent starts at once.** A woken handoff whose actions include `finish` or
  `propose_change` opens a repair of its courier (audit `repair.requested`, actor `engine`) when
  the job left a failure sample, no repair of the courier is alive or failed lately, the day's
  repair limit is not reached and the courier is not paused. Without a sample of its own the
  courier's newest sample of the last 14 days is used. Otherwise the follow-ups and the
  escalation tell the owner as before. Such a repair holds none of the courier's other lookups
  while it is pending or running (one stopped lookup does not pause a courier); once it
  proposes a fix it holds them like any repair until the fix is merged and verified.
- **The wake text reaches the agent.** A claimed repair carries `handoffs`: each open handoff's
  key, code, allowed actions and wake text, oldest first (at most 20). The repair prompt lists
  them in order. No number and no courier wording.
- **The operator is told.** Alert kind `needs_attention` with `details.reason`, and the platform
  webhook event `operator.attention` (sent only when a platform webhook is set; identifiers and
  the reason word only):
  `handoff_escalated` (after two follow-ups), `handoff_recurring` (the same code of a courier
  `repeatThreshold` times within `windowDays`, task.json `exceptions.escalation`: told once per
  courier, code and window; the handoffs are still woken for the agent), `person_needed` (a `person` route, once per job), `hold_timeout`, `transport_stopped`
  (a probe stop condition tripped the switch) and `input_repeating`.
- **Repeated rejected input.** A route that wakes `if_bound_and_repeating` (input rejected,
  stale, a challenge limit) wakes the agent when one courier ends three lookups with the same
  code within a day; at most once a day per courier and code, to inspect and propose a change.
- **The kill switch mid-run.** A run that wants a person's answer while its courier is paused ends
  `disabled` (class `DISABLED`, route `message_only`); clearing the switch does not revive it.
- **A new lookup names open handoffs.** The reply to `POST /v1/tracking-requests` carries
  `earlier_runs: {open, message}` when an earlier run of the shipment, started while the
  caller was already waiting on it, was handed over and still waits in `agent_review_required`
  (03 §2.2 rule 6). Never another user's run.
