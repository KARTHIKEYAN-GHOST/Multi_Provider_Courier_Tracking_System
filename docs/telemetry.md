# Telemetry (DAF v3 milestone M0c)

Every lookup is a **run** of the `courier-tracking` task. This page covers what is recorded about each run, how to read it, and what never gets recorded. Each record is a registered **event**, and the registry is `contracts/telemetry/v1/registry.json`. Process logs (`tracing`) are a separate thing.

## How events are written

- **Same transaction as the change.** Database triggers (migration 0073) append each event in the same transaction as the state change it describes, for jobs, attempts and challenges. If the change committed, its event exists. A trigger that fails is counted in `telemetry_write_failures` and never blocks the change.
- **Writers and sequence numbers.** Each writer numbers its own events 1, 2, 3 and so on, per run. The writers are:
  - `controller`: run, stage and exception events;
  - `input-hook`: challenge events;
  - `monitor`, `broker`, `preflight`, `retention`: events outside a run.

  A hole in a writer's numbers is a lost write, and `telemetry verify` reports it.
- **Stages.** A run moves through these stages:
  - `queue`: waiting for a worker;
  - `lookup`: at the courier;
  - `await_input`: waiting for a person's code;
  - `retry_wait`: backoff before the next attempt.
- **Missing values are stated.** A value that is not known is written as `{"missing": <reason>}`, never guessed. In tests the environment digest is missing (`not_supported_by_host`), because only the Engine's own connections carry it.
- **Append-only.** Events, summaries and index lines cannot be changed. Only retention may delete them, and only inside its own transaction.

## What is never written

No tracking number, prompt, answer, page text or error message ever reaches an event. Only labels, counts, ids and timestamps do.

Before anything is written, a deny-list scan runs over it. The scan looks for:
- this system's keys;
- bearer tokens, JWTs and private keys;
- model and GitHub keys;
- email addresses;
- runs of nine or more digits.

A hit drops the whole line, and a `privacy.redaction_blocked` event records which rule fired and which field held it (never the value).

## Summaries and indexes

The monitor runs inside `serve`, every 5 s. It reduces each run that ended at least 30 s ago (so a late challenge event from a bulk close is in before it) to `run-summary.json`. That summary is canonical bytes and can be re-derived exactly from the run's events. The monitor also appends one line per run, environment, privacy notice and agent session to the indexes. Index lines are kept for good.

Since reducer 1.1.0 a run that ended for the agent (its code's route is the agent's, or an `auto_retry` that ran out, 09 §8) has `agentTouched: true` and its `handoffKeys` (`<run>:<attempt>:lookup`). The agent's sessions are repairs of the courier: their tokens are in the agent-sessions index, not in the run's `tokens`. `telemetry verify` re-derives each summary with the reducer version that wrote it.

Every event's `lifecyclePhase` is its courier's lifecycle state (`daf_task_lifecycle`, Phase 6); a courier that was never onboarded through the lifecycle is `production`.

## Commands

```
courier-engine admin telemetry verify            # every event, summary and index line re-checked; non-zero exit if corrupt
courier-engine admin telemetry summarize         # what the monitor does, now (runs ended over 30 s ago)
courier-engine admin telemetry export --dir D    # runs/<id>/events.<writer>.jsonl, run-summary.json, system/, index/ (0700/0600)
courier-engine admin telemetry query run --run <id>
courier-engine admin telemetry query similar --code PARSE_ERROR --stage lookup [--days 60]
courier-engine admin telemetry query similar --fingerprint sha256:<12 hex>
courier-engine admin telemetry query last-good --stage lookup
courier-engine admin telemetry query baseline --stage lookup [--last 30]
courier-engine admin telemetry query diff --run <a> --against <b>
courier-engine admin telemetry query env-diff --run <a> --against <b>
courier-engine admin telemetry query brief --handoff <run id>:<attempt>:lookup
courier-engine admin telemetry query net --run <id> --step <step>
courier-engine admin telemetry query endpoint --id ep_<8 hex> [--history 30]
courier-engine admin telemetry query path --id P-<name>
courier-engine admin telemetry query repairs --stage lookup
```

Every answer is limited to 50 rows and 64 KiB, and says whether it was cut (`truncated`). Each question asked is logged as an `agent.query` event.

The agent asks the same presets during a repair through `POST /internal/v1/repairs/{id}/query`
(claim token required; DAF Phase 10). Only presets the task manifest lists (`telemetry.queryPresets`)
and only about the claim's own courier: a run, handoff, endpoint or path of another courier is
answered 404, and `repairs` keeps the courier's own rows.

## Records added in DAF Phase 11

- **Cleanup evidence** (09 §4.3: `complete` only with cleanup evidence). Every stored result
  carries `metrics.cleanup`; a result that gave none is stored as `unknown`, the honest evidence
  of a cleanup nobody saw. `run.ended` names it (`cleanup`), and from reducer 1.2.0 the run
  summary and its index line do too (`pre_schema` for a run that ended before).
- **Exception fields** (record 5): `sessionUsable` (always false: the worker closes every
  session when its attempt ends), `checkpoint` (`after_irreversible` once a challenge answer of
  the attempt was submitted to the site) and `lastGoodRunId` (the courier's newest successful
  run of the last 60 days). `structureDigestChanged` and the new endpoints are on the fix brief.
  A field added later is `absentOk` in the registry: older events without it stay valid.
- **Ledgers** (`index/<kind>.jsonl`, written by the monitor once per record, kept for good):
  `handoffs` (when a handoff closes: delivered, left unresolved, or superseded; times, counts,
  disposition, repair id), `repairs` (each repair record's labels, never its statement, and a
  second `<id>:proof` line for its first live proof), `transport`, `lifecycle`, `operator`
  (record 18: a person's hold, kill-switch, approval, refusal or manual update, read from the
  audit log, with an `operator.action` event), `deliveries` (record 10: the result stored for a
  completed run, `delivery.receipt`) and `acceptance` (record 19: a completed run is accepted
  after 7 days, `implicit_7d`, unless a person asked again for the same shipment within that
  week, `rejected`). Each source is read over the last 30 days. `telemetry export` writes every
  kind.
- **Journal timing and sizes** (§5): request lines carry `req_bytes`, answer lines `dur_ms` and
  `resp_bytes` when known; browser answers carry `download` from `Content-Disposition`. Each
  endpoint's run aggregate (record 14) keeps the median and longest time and the median answer
  size.
- **Nightly verify** (§2): once a day (UTC), whichever Engine claims the day runs `telemetry
  verify` and keeps only its counts (`telemetry_verify_runs`); corruption raises a
  `needs_attention` alert, reason `telemetry_corrupt`.
- **Budgets the user sees** (09 §2): while a lookup runs, its job view has a `notice` once it
  retries after `notifyUserAfterAttempt` attempts, or once it has run longer than `slowNoticeMs`.
  `runMaxMs` and `commandToStartMs` stay conformance checks (the generated table proves every
  path ends within them); they are not a separate timer.

`checkpoint` is a heuristic: a challenge answer the site accepted or refused was submitted,
so the attempt passed its irreversible step. Ledger lines are written over the last 2 days of
each source; a line the deny-list refuses or one longer than 4 KB is stored as a marker
(`dropped`). Request sizes are rounded up to whole KiB (an exact size could tell a login's
length). **Deploy order:** the Engine accepts the journal's new fields from this version on;
update the Engines before the workers, or an older Engine refuses the newer workers' results.

Not built: `step.intent`/`step.done` (the worker reports transport steps, not every click),
`observation.saved` (no page snapshot is kept:
it cannot be cleared of the login and number), webhook deliveries in the `deliveries` ledger,
and an explicit acceptance by the user.

## A worker's checks (DAF Phase 17)

`preflight.done` is one round of a worker's checks of itself (mode, number of checks, passed, why they ran, the
age of the last full pass); `canary.done` is its look at the site's public start page (result and a digest of
the page's fields, never a selector or an address). See [preflight.md](preflight.md).

## The fix brief and the repair record (DAF Phase 10)

- **Fix brief.** When the monitor hands a lookup over it stores a brief on the `enqueued` event
  (zero tokens): the run id and code, the exception's fingerprint and how often it was seen in
  60 days, the courier's last five repairs (category, confidence, prevention), the last run of
  the courier whose stage ended well, where the run diverged (stage, step), whether the
  structure digest changed (unknown until structure digests are recorded), endpoints new or
  missing against the last good run, script/task/environment digests that changed, and which
  evidence exists (events, failure sample, network journal, endpoint runs, summary). The
  repair task hands it to the agent with each handoff, and `query brief` returns it.
- **Repair record** (`daf_repair_records`, 13 record 9). Written once when a repair is
  published: the handoffs it answers (open, or delivered while it ran), the fingerprint, the
  root cause `{category, statement, confidence, unprovenBecause?, evidenceRefs?}`, the commit,
  the adapter's script digests before and after, regression tests, `failBeforePassAfter`, the
  suite result and the prevention status (`V` when the failure was fixed, else `N`).
  `activatedAt` is the merge (`repair_tasks.merged_at`). The only later change allowed is
  `first_live_proof_run_id`: the monitor sets it to the courier's first lookup that completed
  with no agent after the merge. Never deleted on its own.
- **Fail before, pass after** is proven on real data: the candidate fix's live trial read a
  number the old adapter failed on. A regression test stays optional (the owner's rule that
  adapters are judged on real data). `confidence: proven` needs it; a claim of "proven"
  without it is recorded as `probable`.
- **Root cause.** The agent gives it when it finishes (`root_cause`). The statement is linted:
  runs of five or more digits, addresses and links become `[id]`; at most 200 characters. A
  repair published without one is recorded as `unknown`, `unproven`, `no_time`.

## Agent sessions

Each claim of an AI task is one agent session. The session adds up the tokens that the model's host reported: input, output, and cache read and write when the host gives them. It also records the model. The session ends with its claim, and its outcome is one of `script_written`, `failed` or `parked`. A batch of status-mapping proposals counts as one session of its own.

Money is never stored: costs come from `contracts/telemetry/price-table.json` at report time. Prices that are unknown are `null` there, never guessed.

## Retention

`TELEMETRY_RETENTION_DAYS` (default 400; 0 keeps everything) is how long a run's events and summary are kept after the run ended. Retention runs in the maintenance pass and has three rules:
- **The index line stays:** cross-run counts still include the deleted run.
- **Runs under repair are kept:** a run whose courier has a repair pending or running is kept, because a fix may need it.
- **Only summarized runs go:** a run that has not been summarized yet is never deleted.
- **Open exceptions are kept:** a run with a handoff that was neither delivered nor superseded is kept, up to twice the retention age.
- **Index-tier events without an index line stay:** `transport.attempt` and `lifecycle.changed` are never deleted (the other index-tier events live on in their index lines).

Each batch that retention deletes leaves a `retention.deleted` event.

## Known limits

- **A rare deadlock between two challenges of one lookup.** A challenge event is numbered under a per-run counter row, held until its transaction commits. Two transactions that each change a different challenge of the same lookup, in opposite order, can therefore deadlock. PostgreSQL then cancels one of them, and the step that issued it tries again on its next pass. This needs a lookup with two open challenges, and the system opens one at a time.
- **Bulk updates make subtransactions.** Each trigger call is a subtransaction, so a single statement that changes more than about 64 jobs or challenges at once pushes PostgreSQL past its subtransaction cache. Other sessions slow down slightly until it commits.
- **The append-only guard stops mistakes, not people with database access.** Any session that sets `daf.retention` can delete. Access to the database itself is the protection.
- **Retention also removes:**
  - runs whose end was never recorded, at twice the retention age;
  - events outside a run, after the retention age (privacy notices only once indexed).
