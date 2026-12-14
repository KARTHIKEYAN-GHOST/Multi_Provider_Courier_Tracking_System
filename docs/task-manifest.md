# The task manifest, the stage machine and the submission journal (DAF v3 Phase 2)

Phase 2 builds three milestones of the Deterministic Automation Framework spec:

| Milestone | What | Where |
|---|---|---|
| M0b | The task manifest: its schema, a loader that checks rules 0–16, the transition-table generator, the conformance suite | `contracts/task-manifest/v1/`, `engine/src/task/`, `tasks/courier-tracking/` |
| M2 | The stage machine and its controller | migration `0075_stage_machine.sql`, the Engine's services |
| M3 | The single-submit guard, the intent/completion journal and the no-replay lint | `engine/src/services/journal.rs`, `workers/no_replay_lint.py`, `agent/ai_repair/guard.py` |

## 1. The manifest

`tasks/courier-tracking/task.json` describes the courier lookup the way spec chapter 09
describes a task. It has one request type, `track`, which takes the path `queue → lookup`.

- **`queue`**: the job waits for a worker. It may be retried, for the retryable classes. The
  manifest decides (since DAF Phase 8, `close_attempt::manifest_retry`): a failure is retried
  only when its class is one `retryOn` lists, the failure itself says it is retryable, and the
  attempt is below both the courier's `max_attempts` and the manifest's `maxAttempts` (5). A
  worker's `AUTH_INVALID` is therefore never retried. One exception: lookups the Engine closes
  because the courier refused the login they would use (bug fixes 4c1) keep their own rule (they
  go on without an optional login, with the try given back), since they never ran. The
  backoff is still the courier's own (`retry_base_ms`, doubling, capped at `retry_max_ms`), not
  `backoffMs`.
- **`lookup`**: the worker looks the shipment up. A one-time code, CAPTCHA or login may stop
  it; the person's answer is the one irreversible step (`submit_answer`). Its idempotency key is
  `{runId}:challenge:{challengeId}`.

The schema is `contracts/task-manifest/v1/schema.json`: the spec's §2 schema with the §23
definitions. **One spec bug is fixed in our copy:** the stage's `allOf.if` lacked
`"required": ["irreversible"]`, so every stage needed an `idempotencyKey`.

The Engine refuses to start (`CONFIG_FAULT`) when the manifest breaks a rule. Check it by hand
(without `--dir`: the manifest built into the binary; with it, rule 6 is skipped):

    courier-engine task check
    courier-engine task table                  # the generated transition table
    courier-engine task conformance            # the conformance suite
    courier-engine task check --dir contracts/task-manifest/v1/examples/portal-statement --agent-separated

### The loader's rules

`engine/src/task/rules.rs` checks rules 1–16 of spec 09 §4, plus a rule 0 for checks the
spec leaves to the schema. The loader also refuses duplicate keys (`strict.rs`): a JSON parser
would silently keep the last one.

| Rule | Checks |
|---|---|
| 0 | Patterns and constants; unique names. Every `idempotencyKey` contains `{runId}` (also a step's). Human-input bindings are complete. An agent route names at least one allowed action |
| 1 | Every name resolves. Artifacts lie on a path. Route codes are known |
| 2 | Every path is a walk of `next` edges that ends in `$complete` and repeats no stage |
| 3 | No retry on an irreversible stage, nor after the first irreversible or human-input stage |
| 4–5 | Deliveries have receipts. Holds are within their limits (3 min live, 30 min checkpointed) |
| 6 | Every handler, validator, adapter and parser is one the plugin provides (`courier.rs`) |
| 7 | Every taxonomy code is routed, and every irreversible stage has its `AMBIGUOUS_*` route |
| 8–13 | Transport rules (charter, path inventory, ledger, agent separation) |
| 14–16 | Path inventory, telemetry records, lifecycle |

### The generated table

`graph::generate` turns the manifest into the table of legal run-state transitions (spec 09
§3.1). It is published as `tasks/courier-tracking/transitions.json`, one edge per line. A test
fails when that file differs from what `task.json` generates. To regenerate it:

    make update-contract-fixtures

Guards: `receipts_and_cleanup` (into `complete`), `retry_allowed` (a retry), `nothing_delivered`
(a hold that ends) and `checkpoint_resumable` (resuming).

### Conformance

`conformance::run` checks every pair of states, legal and illegal, against the table, and checks:

- every non-terminal state can reach review;
- terminal states have no exits;
- the guard into `complete`;
- the outcomes of holds;
- the stage budgets (a person's thinking time is excluded).

The cases a pure function cannot run are listed as pending, each with where it runs:

| Pending case | Runs in |
|---|---|
| `single_submit`, `retry_scope` | `engine/tests/stage_machine.rs` |
| `outbox`, `kill_switch` | Milestone M6 |

## 2. M2: the stage machine, in the Engine's terms

The spec describes a controller service with launch records and PID locks. In the Engine each
spec concept maps onto something that already exists:

| Spec | Engine |
|---|---|
| Controller service | The Engine itself: the event handlers, the retry scheduler, the reaper |
| Launch record | A `job_attempts` row |
| PID lock | The job row's lock (`SELECT … FOR UPDATE`). The reaper closes attempts whose worker went quiet |
| Run state | `tracking_jobs.run_state`, set by a trigger from the status |

**How the trigger sets the run state.** The trigger `daf_job_transition` maps the status to a
run state:

| Status | Run state |
|---|---|
| `QUEUED` | `running:queue`, or `running:lookup` right after a person's answer |
| `PROCESSING` | `running:lookup` |
| `WAITING_*` | `waiting_input:lookup` |
| `RETRYING` | `running:queue` |
| `COMPLETED` | `complete` |
| `CANCELLED` | `cleared` |
| `FAILED`, `EXPIRED` | `agent_review_required` when the code's route is `agent`, else `ended_external:<code>` |

**What the trigger refuses.** A change that `daf_run_transitions` does not allow is refused.
`run_state` cannot be written by hand.

**Where `daf_run_transitions` comes from.** Its rows are the generated table as a job row can
see it (`graph::project`): states the row never holds, or passes through within one
transaction, are skipped. A test checks that the migration's rows equal the projection. A
manifest change that alters the table therefore comes with a migration.

**Receipts.** A deferred constraint trigger refuses, at commit, a `COMPLETED` job whose attempt
was not closed by the worker's result with an accepted execution.

## 3. M3: the submission journal

A person's answer is the lookup's irreversible action: once a worker has it, the courier may
have seen it. The journal is `daf_submission_journal`. It is append-only, and a completion
needs its intent. Lines are never changed or deleted, except together with their job (the
database refuses DELETE and TRUNCATE otherwise).

- **Intent.** `resolve_response` locks the job and writes the intent before handing the answer
  out, with the execution that asked. A second request is refused (`answer_already_handed_out`).
  This fixes a bug: a redelivered `job.resume` used to get the answer again and submit it twice.
- **A refused copy does not decide.** If a second copy of the resume is refused the answer and
  reports a failure, the attempt stays open: the execution that holds the answer may still be
  submitting it, and its own result decides. If that execution is lost, the reaper closes the
  attempt, and the lookup ends ambiguous.
- **Completion.** Written when the courier's reply is observed. That is one of:
  - a result (`result_reported`);
  - a new challenge (`challenge_shown`);
  - a failure the adapter recognised, one of the lookup stage's `negativeSignatures`
    (`negative_signature:<code>`).
- **Ambiguous.** An attempt that closes with an intent but no completion ends `FAILED` with
  `AMBIGUOUS_LOOKUP`. It is never retried, and its route takes it to review.
- **No retry after an answer** (09 §3.5):
  - `close_attempt` does not retry a job with any intent, and the database refuses `RETRYING` too.
  - An answer given while the adapter is being repaired normally holds the lookup for the
    repair. If the lookup already used an earlier answer, it ends instead and the person is
    told to look the shipment up again.

## 4. The no-replay lint

An adapter must never repeat a request the courier may already have acted on. These are refused:

- `.reload(...)`, `.go_back(...)`, `.go_forward(...)`, the same through `getattr`, and a script
  calling `location.reload` or `history.back/forward/go`. Each sends a page's request again, a
  form's POST included.
- `.goto(...)` to an address read from `.url`, directly or through a name given it in the same
  function. This loads the answer to a submission again.

It is a best-effort check of the code as written: it does not follow values across functions
or modules. `importlib.reload` is allowed. A test keeps the two copies in agreement.

The check runs in two places:

- `workers/no_replay_lint.py`, over every adapter, run by `make test-adapters`;
- the deploy gate's `_check_no_replay`, for AI-written adapters.

No adapter in the repository breaks the rule.
