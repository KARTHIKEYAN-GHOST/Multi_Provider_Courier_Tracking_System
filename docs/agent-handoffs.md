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
