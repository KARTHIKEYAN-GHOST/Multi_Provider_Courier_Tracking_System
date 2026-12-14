# Recorded onboarding (DAF Phase 6: M13, spec 12)

## The recorded agentic run (agent: `ai_repair/recording.py`)

The agent never holds the browser. Every browser action (`open_page`, `click`, `type`,
`select`, `look`, `http`) goes through the toolbox, which records it **before** it is done (an
intent line) and **after** (an effect line). The log is written by the tool that acts, so the
agent cannot skip it.

| guardrail (12 §3.2) | how |
|---|---|
| every action has a `why` | An action without one is refused before anything is done ("Refused: every action needs a why"). `expect` (a few short names) is optional. |
| no literal values | `type` records only a reference: `{{login.x}}`, `{{answer.x}}`, `{{captured.x}}`, or a tracking number the task gave or the agent found or sent (recorded as `param:tracking_number`). Typing "" (clearing a field) is allowed. Any other literal is refused. The why, the expect names and the selector may not hold an identifier (an e-mail, 6+ digits). |
| irreversible at most once | A click after typing a person's answer is that answer's submit. So is a request or an address that carries `{{answer.x}}`. Each answer a person gives is its own submit, so a fresh CAPTCHA after a wrong one can be sent once. The agent can also declare `"irreversible": true`; its counter ignores case, spacing and quote style in the selector. A second irreversible action on the same counter is refused. An irreversible step that was refused or failed was not done, so it can be taken again. |
| fail closed | A page skeleton, a network line, a note or a procedure that still holds a login, an answer, a captured value, a hidden personal value or one of the task's numbers is not kept. This is checked raw and JSON-escaped. The whole bundle is refused if one survives anywhere; the final check also uses values learned after the last browser action. Values shorter than 4 characters are not matched, because they would match ordinary words on every page. |

The bundle is written to `<AI_REPAIR_WORK_DIR>-recordings/<recId>/` on the agent's machine. That
folder sits beside the work dir, never inside it, because a task leaves its work dir empty. It is
never committed. A failure to write or report a recording never fails the task. The newest 50 are kept. It contains:

- `bundle.json`: purpose, outcome, counts, the sanitiser result, file digests and the G1 result
- `actions.jsonl`: the intent and effect lines
- `observations/<n>.json`: each page skeleton. This holds forms, controls, links, short labels,
  the URL template and a structure digest; values are blanked and text is reduced to counts.
- `network.jsonl`: v2 lines, masked, each tagged with its action
- `human-inputs.jsonl`: what kind of input a person gave, and when; never the answer
- `timings.json`
- `procedure.md`: the agent writes this with `procedure {section, text}` under the 11 fixed
  headings of 12 §3.5. Names and steps only: an e-mail or a run of 6+ digits is refused.
- `agent-session.json`: steps and tokens, as counted by the service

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

A script-writer's session (`Toolbox(..., synthesis=True)`) has no live access. Every browser,
network, person and check action is refused (12 §5.1).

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
| G0 | owner | `courier lifecycle <c> charter --ref <charter>` |
| G1 | program | The agent's recording summary (a first run, or after `rerecord`/`unblock` a run of the existing adapter). The Engine decides it again: all eight criteria must pass and the run must have succeeded. A failed recording counts, and three in a row block the task; `unblock` resets the count. |
| G2 | owner | The agent asks with `POST /internal/v1/repairs/{id}/explorations` (1–10 paths, 1–50 actions, a TTL of 1–168 h, 72 by default). The owner answers with `courier explore <id> approve P-1,…` or `refuse`. No answer within the TTL is a refusal: the sweeper runs every 60 s, and a late decision is refused as `expired`. Refused paths stay in the inventory as `refused`. Before it acts, the agent spends the budget with `…/explorations/{x}/actions`. A request is refused when it is not approved, is expired, or goes over budget. `skip_exploration` answers "no more paths". |
| G3 | program (CI) | `offline_passed --ref ci/<build>`. Passes only when, since the task last entered `recording`, at least one recording exists, every successful recording passed G1, and no exploration is still open. |
| G4 | owner | `promote`. Per request type, the latest N supervised runs must be clean: no agent action, no human override, logout verified, accepted. N is 3 for risk classes A and B and 5 for C. The first run must also have been accepted. Only runs since the task last entered `supervised` count. Evidence: `courier supervised-run <c> <job-id> …` records a completed lookup of that courier; `logoutVerified` is refused unless the lookup's accepted result reported `logout_verified`, and `agentActions: 0` is refused for a lookup that was handed to the agent. |
| G5 | owner | `degrade --ref <why>` (the drift trigger). After that, `rerecord`. |
| G6 | owner | `accept_fix --repair <id>`. Passes only if that repair's recovery recording added an `observed` path, which then becomes `scripted`. |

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
- the agent asking for explorations by itself (the internal endpoint exists; no agent action
  calls it yet)
