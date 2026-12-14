# Holds and agent isolation (DAF Phase 5: M10 + M10b)

## The operator's hold (M10, 09 §9)

`task.json` declares one hold point, `before_delivery`, after the lookup stage: the result has
been read (and the worker has signed out) but is not shown yet. Limits: 10 minutes by default,
30 at most (`sessionActive: false`: no live courier session waits).

| step | how |
|---|---|
| arm | `courier hold <job-id> [--minutes N]` / `POST /v1/jobs/{id}/hold` (platform admins). Bound to that job (its launch); never claimed by another run. A refused plan (not an admin, too long, unknown job, job already reported, already armed) writes nothing. |
| hold | When the job's worker reports a found or not-found result, the Engine keeps the message (`daf_holds.result`) instead of applying it. The job's state becomes `held:before_delivery`; its status stays `PROCESSING`; the reaper leaves it alone; a redelivered result is ignored. Progress: "Held for the operator's check; nothing is shown yet". A failure is never held. |
| decide | `courier release <job-id> continue|abort` / `POST /v1/jobs/{id}/handback {nonce, action}`. The nonce (shown by `courier holds` while held) binds the decision to this hold. The reply is the real outcome `{action, ended, final_state}`. |
| continue | The kept message is applied exactly as if it had just arrived; the job ends `complete`, the result is shown once. If the Engine stops in between, the sweeper applies it. |
| abort | Nothing is shown. The job ends `CANCELLED` / `held_aborted`, its attempt closed; no wake, no handoff. |
| timeout | The sweeper (every 5 s) ends it as abort does, `held_timeout`, and logs "do not deliver without a fresh operator decision". |
| ended first | A run that fails (or ends otherwise) before its result: the plan is `disarmed`. |
| re-entry | A decision made again returns the outcome recorded the first time; nothing is applied twice. |

The run state `held:*` can only be entered with the job's hold row in `held` (the trigger
refuses a hand-written state); `held → held_aborted | held_timeout` needs the guard
`nothing_delivered` (the result was never applied). Every step is audited (`hold.armed`,
`hold.started`, `hold.decided`, `hold.timeout`).

A decision that comes after the deadline (before the sweeper's next pass) is not applied: the
hold ends as `held_timeout`, exactly as the sweeper would end it, and the reply says `timeout`.

Not built: inject points (the courier task has no one-run override to inject; the manifest
parser and rules support them), and a probe for holds with a live session (no such hold point).

## Agent isolation (M10b, 09 §11)

What the deployment already gives, now checked by tests:

- The agent runs as its own unprivileged user (`agent`, uid 10003; the Engine and workers have
  their own), with no capability, no new privileges, seccomp and AppArmor.
- Its only network is `ai`, shared with the Engine and the demo site: never PostgreSQL,
  RabbitMQ, Redis or a worker (so no browser debugging port and no credential store).
- Its environment holds none of the controller's secrets (master key, database, broker, cache,
  worker tokens, session keys); no env file, no mounted folder.
- The Engine is the broker: the agent's only credential, the repair token, is refused by every
  public endpoint (holds, handback, kill switch, handoffs, requests) and by the workers'
  internal endpoints (credential and answer resolution). Per handoff, the route's
  `allowedAgentActions` are the capability the Engine checks (`finish` in Phase 4).
- Every broker action is in the audit log.

Tests: `engine/tests/daf_phase5.rs`, `agent/tests/test_isolation.py`.

Not applicable here: a chat start grant bound to a provider message id (there is no chat
start), and `activate` (a deploy happens through the owner's merged pull request and the
automatic update, whose workers finish their running lookups before they stop).
