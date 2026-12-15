# Recorded onboarding (DAF Phases 6 and 12: M13, spec 12)

## The recorded agentic run (agent: `ai_repair/recording.py`)

The agent never holds the browser. Every browser action (`open_page`, `click`, `type`,
`select`, `look`, `http`, `wait_for`, `download`) goes through the toolbox, which records it **before** it is done (an
intent line) and **after** (an effect line). The log is written by the tool that acts, so the
agent cannot skip it.

| guardrail (12 §3.2) | how |
|---|---|
| every action has a `why` | An action without one is refused before anything is done ("Refused: every action needs a why"). `expect` (a few short names) is optional. |
| no literal values | `type` records only a reference: `{{login.x}}`, `{{answer.x}}`, `{{captured.x}}`, or a tracking number the task gave or the agent found or sent (recorded as `param:tracking_number`). Typing "" (clearing a field) is allowed. Any other literal is refused. The why, the expect names and the selector may not hold an identifier (an e-mail, 6+ digits). |
| irreversible at most once | A click after typing a person's answer is that answer's submit. So is a request or an address that carries `{{answer.x}}`. Each answer a person gives is its own submit, so a fresh CAPTCHA after a wrong one can be sent once. The agent can also declare `"irreversible": true`; its counter ignores case, spacing and quote style in the selector. A second irreversible action on the same counter is refused. An irreversible step that was refused or failed was not done, so it can be taken again. A click the browser reports as failed may still have reached the courier, so it is recorded as an error and its irreversible counter stays used. A selector that matches nothing clickable is checked first and clicks nothing, so it uses nothing up. Each typed login field and each answer is submitted once; a `download` click counts as a submit too. After a refused submit, every click on that page is refused until `open_page`. |
| plan, then burst | `plan_burst` runs 2 to 6 prepared `type`, `click`, `select` or `wait_for` actions with no model call in between, for a code that soon expires. Each is recorded (with one `burstId`) and guarded as on its own, and the burst stops at the first that fails or is refused. Nothing runs when one of them is not allowed in a burst. |
| fail closed | A page skeleton, a network line, a note or a procedure that still holds a login, an answer, a captured value, a hidden personal value or one of the task's numbers is not kept. This is checked raw and JSON-escaped. The whole bundle is refused if one survives anywhere; the final check also uses values learned after the last browser action. Values shorter than 4 characters are not matched, because they would match ordinary words on every page. |

The bundle is written to `<AI_REPAIR_WORK_DIR>-recordings/<recId>/` on the agent's machine. That
folder sits beside the work dir, never inside it, because a task leaves its work dir empty. It is
never committed. A failure to write or report a recording never fails the task. The newest 50 are kept. It contains:

- `bundle.json`: purpose, outcome, counts, the sanitiser result, file digests and the G1 result
- `actions.jsonl`: the intent and effect lines
- `observations/<n>.json`: each page skeleton. This holds forms, controls, links, short labels,
  the URL template and a structure digest; values are blanked and text is reduced to counts.
- `network.jsonl`: v2 lines, masked, each tagged with its action
- `human-inputs.jsonl`: what kind of input a person was asked for, when, and whether they answered; never the answer
- `timings.json`
- `procedure.md`: the agent writes this with `procedure {section, text}` under the 11 fixed
  headings of 12 §3.5. Names and steps only: an e-mail or a run of 6+ digits is refused.
- `agent-session.json`: steps and tokens, as counted by the service

`wait_for {selector, budget_ms}` waits for an element (at most 30 s). `download {selector}` clicks
what starts a download; the browser is never given a place to write a file, so it only names the
address and the file is fetched through the agent's own fence (2 MB at most, no redirects). The
recording keeps the file's extension, size and digest. A file the page makes itself, or one that
needs a POST, cannot be fetched this way.

`note {text}` adds a free-text note, which is checked the same way.

**G1** (`lint_bundle`) checks these criteria:

- the run succeeded
- every action has a why and an expect
- each irreversible intent comes before its effect
- there is an observation at every page change
- the network lines cover the run
- the procedure passes its lint
- the sanitiser found nothing
- usage was counted by the host

The spec's sample bundle passes G1. `replay(actions, driver)` drives the recorded intents in
order (the replay harness).

## The script-writer (agent: `ai_repair/synthesis.py`)

When the Engine answers a recording with `synthesising`, and the adapter passed its trial, a
second agent session ties the recording to the adapter. It reads the bundle and the adapter's own
files. It has no browser, no network client and nobody to ask (12 §5.1), because its class holds
none. It hands in:

- a **coverage map**: each step of the procedure with the adapter's function that does it, the
  evidence, and the recorded action numbers; looking around that the script does not repeat is
  listed as skipped with a reason (never an irreversible action). It is kept as
  `script-notes.json` beside the bundle.
- **suspected paths** it did not see. They are only listed, as `hypothesised`.

The program checks the map, not the model: every step and every recorded action that was done must
be covered, by a function that exists in the adapter being handed in. Only the counts and path
names go to the Engine (`POST /internal/v1/repairs/{id}/synthesis`).

The writer may change the adapter only when no person was asked anything in the task. Its version
then goes through the same checks and trial as any other, and the proven version is put back when
it fails. The session ends after 15 minutes, or
5 minutes before the task's own time is up. One that fails never costs the build; one that was
skipped for lack of time leaves its recording unmapped, so G3 then needs `rerecord`.

After a run, the agent sends only the G1 summary to the Engine:
`POST /internal/v1/repairs/{id}/recording`, with the repair token and the claim's token. The
summary holds the recId, purpose, outcome, the eight criteria and counts.

## The lifecycle (Engine: `services/lifecycle.rs`, migration 0079)

```
proposed ─G0─► recording ─G1─► synthesising ─G2 no─► offline_replay ─G3─► supervised ─G4─► production
                 │  ▲                 └─G2 yes─► exploring ─recorded─┘                    │ G5
        3 failed ▼  │ unblock                                                             ▼
               blocked                          recording ◄─────────── rerecord ─────── degraded
any state ─► retired                       (G6: a repair's fix accepted, per repair)
```

| gate | decided by | how |
|---|---|---|
| G0 | owner | `courier lifecycle <c> charter --file charter.json`. The document must have every field of 12 §2 (`docs/charter.example.json` is a template); a missing, wrong or unknown field is refused and named. Its risk class must be the one the task was proposed with. The Engine writes who signed it and when, and it can never be changed. A `--ref` alone no longer passes. |
| G1 | program | The agent's recording summary (a first run, or after `rerecord`/`unblock` a run of the existing adapter). The Engine decides it again: all eight criteria must pass and the run must have succeeded. A failed recording counts, and three in a row block the task; `unblock` resets the count. |
| G2 | owner | The agent asks with `POST /internal/v1/repairs/{id}/explorations` (1–10 paths, 1–50 actions, a TTL of 1–168 h, 72 by default). The owner answers with `courier explore <id> approve P-1,…` or `refuse`. No answer within the TTL is a refusal: the sweeper runs every 60 s, and a late decision is refused as `expired`. Refused paths stay in the inventory as `refused`. Before it acts, the agent spends the budget with `…/explorations/{x}/actions`. A request is refused when it is not approved, is expired, or goes over budget. `skip_exploration` answers "no more paths". |
| G3 | program (CI) | `offline_passed --ref ci/<build>`. Passes only when, since the task last entered `recording`, at least one recording exists, every successful recording passed G1, and no exploration is still open. With a charter it also needs: a complete coverage map for each of those recordings, the build of the latest recording, explorations aside, merged (its CI passed), and the recording's own action times. When it cannot pass, `rerecord` starts another recording. |
| G4 | owner | `promote`. Per request type, the latest N supervised runs must be clean: no agent action, no human override, logout verified, accepted. N is 3 for risk classes A and B and 5 for C. The first run must also have been accepted. Only runs since the task last entered `supervised` count. Evidence: `courier supervised-run <c> <job-id> …` records a completed lookup of that courier; `logoutVerified` is refused unless the lookup's accepted result reported `logout_verified`, and `agentActions: 0` is refused for a lookup that was handed to the agent. With a charter, the latest N runs of each request type are also measured: every request type the charter names needs its own N clean runs; no answer was submitted twice (the database refuses a second submit of the same answer, so this can fail only if that rule is ever removed); and no lookup took more than twice the recording's action time (differences below 2 s are ignored). |
| G5 | owner | `exit_probation`: since promotion, 20 finished lookups, at least 90% with no agent, and a merged fix proven on real data after every failure that was the program's. `courier lifecycle <c>` shows how far it is. `degrade --ref <why>` (the drift trigger) starts again with `rerecord`. |
| G6 | owner | `accept_fix --repair <id>`. Passes only if that repair's recovery recording added an `observed` path, which then becomes `scripted`. |

A task that passed G0 before migration 0089 has no charter and keeps the older G3 and G4 criteria.

### The path inventory (12 §4)

| state | how a path gets there |
|---|---|
| `hypothesised` | The script-writer suspects it, or the agent asks to explore it. Also an approved one whose budget ended unused. |
| `approved_to_explore` | The owner approves it (this also lifts an earlier refusal). |
| `observed` | A recording walked it. The first run's own path is `P-happy`. |
| `scripted` | G3, or G6 for a repair's path. |
| `live_proven` | `P-happy` at G4; a repair's path once its fix worked with no agent. |
| `stale` | A live-proven path after `degrade`, or not seen for 180 days. |
| `refused` | The owner refused it, or nobody decided in time. |
| `banned` | `ban_path --path P-x`: never explored or scripted; open explorations that name it end. |

A charter with `"explorationStance": "none"` refuses every exploration request.

Every state change appends a line to `daf_lifecycle_events` (append-only: a trigger refuses
UPDATE and DELETE), writes the audit line `lifecycle.changed`, and sends the telemetry event
`lifecycle.changed` (registry record 17). `GET /v1/tasks/{key}/lifecycle` (`courier lifecycle
<c>`) shows the state, the last events, recordings, paths and explorations. Everything here is
for platform admins only.

A courier **without** a lifecycle row works exactly as before. Nothing here is on the lookup
path yet.

Not built yet:

- the command entry choosing a recorded run or the script by lifecycle state (12 §1 table)
- passive shadow recognition
- post-run audit sessions
- the drift trigger's automatic detection
- an agent session that walks an approved exploration by itself: the writer's suspected paths are
  listed, but the request and the run are still started by hand through the internal endpoints
- a replay of the adapter against recorded answers: the bundle never holds an answer's body, so
  the offline replay checks the coverage map and the trial proves the adapter on real data
- G4's recognition rate and audit results (they need the shadow and audit sessions above)
