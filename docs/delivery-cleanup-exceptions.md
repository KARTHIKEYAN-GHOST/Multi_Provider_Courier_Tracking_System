# Delivery, cleanup and exceptions (DAF v3 Phase 3: M6, M7)

## 1. The kill switch (M6; 02 §13.1)

A platform admin stops every lookup (`all`) or the lookups of one courier (its code):

```
courier pause dummy --reason "the courier changes its site tonight"
courier paused
courier unpause dummy
```

The API behind these commands is `PUT /v1/kill-switch/{all|code}` with `{"reason": ...}`,
`GET /v1/kill-switch` and `DELETE /v1/kill-switch/{scope}`. Each change is in the audit log.

The switch is checked at three points:

| Where | What happens while it is set |
|---|---|
| Entry | A new request or a refresh answers 503 `paused`. A courier picked by name only is checked at launch. |
| Launch | Polling makes no job. The relay keeps the job's `job.track` / `job.resume` message in the outbox until the switch is cleared. |
| The irreversible stage | A worker asking for a person's answer is refused (`kill_switch` in the audit log). Nothing is journalled: the courier never saw the answer. |

A resume launched just before the switch was set asks for the answer and is refused. The
worker reports INTERNAL, and the lookup ends without a retry (an answer is never handed out
twice). The person refreshes once the switch is cleared. INTERNAL without the courier's page
starts no repair.

A lookup held at launch longer than its queue deadline (`queue_wait_max_ms`) is closed
`QUEUE_WAIT_EXCEEDED` and retried as usual, and the retry is held too. A long stop can therefore
use up a lookup's attempts. The relay's alert on old outbox messages can fire while the switch
is on.

## 2. Webhooks: intent, send, receipt (M6)

Each webhook delivery goes through three steps:

1. **Intent:** the claim (`attempts + 1`, `sending_since`) is committed before the send.
2. **Send.**
3. **Receipt:** the outcome is written and `sending_since` is cleared.

A delivery still claimed after its claim ran out was sent by an Engine that stopped before it
wrote the outcome. The receiver may have it, so it becomes `uncertain` (DELIVERY_UNCERTAIN) and
is never sent again.

A send that failed visibly (a non-2xx status, a refused connection, a timeout) is still tried
again, with the same delivery id, so a receiver can drop a repeat. A timeout can hide a delivery
that arrived, and a webhook has no provider log to reconcile from; that case stays as before.

A run's result goes to a folder, an e-mail address or the organization's webhook by the same steps (DAF
Phase 15, `services/deliveries.rs`): the intent is committed as `sending`, then it is sent, then the receipt is
written. An Engine that stops in between leaves a `sending` row. After 15 minutes the folder is looked into; an
e-mail or webhook becomes `uncertain` and waits for its person. See docs/general-tasks.md.

## 3. Cleanup: the sign-out (M6; 09 §7)

`Adapter.logout(ctx)` is optional. A worker calls it at most once per lookup:

- before the result is reported, while the job's clients and pages are still open;
- when the worker is stopped (SIGTERM cancels the job): one bounded sign-out, then the resources;
- never while the session waits for a person's answer.

The result's `metrics.cleanup` says how the cleanup ended:

| Value | Meaning |
|---|---|
| `logout_verified` | The adapter saw the courier's page confirm the sign-out. |
| `external_expiry` | The courier had already ended the session. This is not a sign-out. |
| `resource_closed` | No sign-out (the default); the job's clients and pages closed. |
| `unknown` | The sign-out failed, ran out of `WORKER_CLEANUP_TIMEOUT_S`, or answered something else; or the closing failed. |

An adapter that keeps a saved sign-in for later lookups returns None: signing out would end it.

Known limit: `complete` needs the receipt (an accepted result of the attempt), not the cleanup
evidence the spec also names (09 §3.2). The cleanup is recorded when the worker reports it, and
gate G4 reads it; it is not required, so that results of workers built before Phase 3 are
still accepted.

## 4. The exception taxonomy (M7; 02 §6)

Where the courier task's routes differ from the spec's defaults (02 §6), on purpose:
`ENV_FAULT`, `CONFIG_FAULT`, `CONTROLLER_START_FAILED` and `CONTROLLER_EXITED` go to a person
(the operator: a broken machine or set-up is not something the agent can repair), and the
codes of a lost or crashed worker are retried first (`auto_retry`). A code routed `auto_retry`
whose retry is not allowed any more (no attempts left, or a person's answer was used) is
downgraded to the agent (09 §8): the run stops for review, to inspect only (many such
closures are the Engine's own: a courier switched off, the kill switch, a missing login), so
the agent is woken once and the handoff waits for a person, with no escalation.

A person's answer older than the human input's `maxAgeMs` when the lookup goes on with it is
not handed to the worker: the lookup ends as `INTERVENTION_EXPIRED` (the person looks again),
and nothing was submitted.

Every route in `task.json` names its class of the closed taxonomy. A code of the taxonomy is its
own class; any other code names one in `class` (rule 7 checks this). The route's `reason` tells
codes of one class apart. In a reason, `{kind}` becomes the kind of the challenge answered:
`otp`, `captcha`, `credentials` for a login, `session`, or `answer` if the kind is not known.

| Code | Class | Reason |
|---|---|---|
| NETWORK_TIMEOUT | EXTERNAL_ERROR | timeout |
| NETWORK_CONNECT | EXTERNAL_ERROR | unreachable |
| HTTP_5XX | EXTERNAL_ERROR | error_page |
| RATE_LIMITED | EXTERNAL_ERROR | rate_limited |
| BLOCKED | EXTERNAL_REJECTION | blocked |
| AUTH_INVALID | EXTERNAL_REJECTION | credentials_rejected |
| NOT_POSSIBLE | EXTERNAL_REJECTION | not_possible |
| CHALLENGE_LIMIT_EXCEEDED | EXTERNAL_REJECTION | otp_rejected, captcha_rejected, credentials_rejected, ... |
| AUTH_EXPIRED | SESSION_EXPIRED | login_expired |
| SESSION_LOST | SESSION_EXPIRED | session_lost |
| ADAPTER_TIMEOUT | PROGRAM_DEFECT | readiness_timeout |
| PARSE_ERROR | PROGRAM_DEFECT | parsing |
| SCHEMA_DRIFT | PROGRAM_DEFECT | changed_ui |
| INTERNAL | PROGRAM_DEFECT | internal |
| WORKER_LOST | CONTROLLER_EXITED | worker_lost |
| DELIVERY_LIMIT_EXCEEDED | CONTROLLER_EXITED | redelivered |
| QUEUE_WAIT_EXCEEDED | CONTROLLER_START_FAILED | no_worker |
| INTERVENTION_EXPIRED | INPUT_TIMEOUT | no_answer |
| INPUT_CHALLENGE_UNAVAILABLE | INPUT_REJECTED | challenge_unavailable |
| AMBIGUOUS_LOOKUP | AMBIGUOUS_LOOKUP | intent_without_completion |
| anything without a route | UNKNOWN | unclassified |

A job in the API carries `exception: {class, reason}` for its last error. It also carries one
`progress` text, made from its run state only by `task.json`'s `progress` block: the label of
the state, else the stage's `progressLabel`, else the route's user message.

## 5. Evidence: the network journal (M7)

A failed lookup's result carries `metrics.network`: at most 50 lines, the newest ones, of
`{method, url, status}`. These come from the job's HTTP clients and its browser pages,
including requests that failed.

The URL is scheme, host and path only. A path part with a digit, `@`, `%`, `;`, `=`, `~`, `+`,
`,` or `:`, or one longer than 24 characters, becomes `:x`. Nothing else is kept: no headers,
bodies, query strings, fragments, cookies or user info. The worker, the contract schema and the
Engine each check this. The journal is stored with the execution log (`adapter_execution_logs.metrics`).

**Not built: the screenshot on an exception.** A picture cannot be cleared of the login or the
tracking number the way the text evidence is (bug fixes 6b), so none is taken. The page's text
evidence (the raw response, without the login) remains what a repair works from.
