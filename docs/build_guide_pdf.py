import sys
from reportlab.lib import colors
from reportlab.lib.enums import TA_CENTER
from reportlab.lib.pagesizes import A4
from reportlab.lib.styles import ParagraphStyle, getSampleStyleSheet
from reportlab.lib.units import mm
from reportlab.platypus import (PageBreak, Paragraph, Preformatted, SimpleDocTemplate, Spacer, Table,
                                TableStyle, KeepTogether)

OUT = sys.argv[1]
INK = colors.HexColor("#1f2933"); ACCENT = colors.HexColor("#0b5c8a"); SOFT = colors.HexColor("#eef3f7")
LINE = colors.HexColor("#c5d0da")
ss = getSampleStyleSheet()
body = ParagraphStyle("body", parent=ss["Normal"], fontName="Helvetica", fontSize=9.6, leading=13.6, textColor=INK, spaceAfter=5)
h1 = ParagraphStyle("h1", parent=body, fontName="Helvetica-Bold", fontSize=17, leading=21, textColor=ACCENT, spaceBefore=4, spaceAfter=8)
h2 = ParagraphStyle("h2", parent=body, fontName="Helvetica-Bold", fontSize=12, leading=15, textColor=INK, spaceBefore=9, spaceAfter=4)
h3 = ParagraphStyle("h3", parent=body, fontName="Helvetica-Bold", fontSize=10, leading=13, textColor=ACCENT, spaceBefore=6, spaceAfter=2)
bul = ParagraphStyle("bul", parent=body, leftIndent=12, bulletIndent=2, spaceAfter=2)
cell = ParagraphStyle("cell", parent=body, fontSize=8.6, leading=11.4, spaceAfter=0)
cellb = ParagraphStyle("cellb", parent=cell, fontName="Helvetica-Bold", textColor=colors.white)
code = ParagraphStyle("code", parent=body, fontName="Courier", fontSize=8.2, leading=10.6, backColor=SOFT, borderPadding=5, leftIndent=4, spaceBefore=3, spaceAfter=8)
title = ParagraphStyle("title", parent=h1, fontSize=26, leading=31, alignment=TA_CENTER)
sub = ParagraphStyle("sub", parent=body, fontSize=12, leading=16, alignment=TA_CENTER, textColor=colors.HexColor("#52606d"))

S = []
def H1(t): S.append(PageBreak()); S.append(Paragraph(t, h1))
def H2(t): S.append(Paragraph(t, h2))
def H3(t): S.append(Paragraph(t, h3))
def P(t): S.append(Paragraph(t, body))
def B(*items):
    for i in items: S.append(Paragraph(i, bul, bulletText="•"))
    S.append(Spacer(1, 3))
def C(t): S.append(Preformatted(t.strip("\n"), code))
def T(head, rows, widths):
    data = [[Paragraph(h, cellb) for h in head]] + [[Paragraph(str(c), cell) for c in r] for r in rows]
    t = Table(data, colWidths=[w * mm for w in widths], repeatRows=1)
    t.setStyle(TableStyle([("BACKGROUND", (0, 0), (-1, 0), ACCENT), ("VALIGN", (0, 0), (-1, -1), "TOP"),
        ("GRID", (0, 0), (-1, -1), 0.4, LINE), ("ROWBACKGROUNDS", (0, 1), (-1, -1), [colors.white, SOFT]),
        ("LEFTPADDING", (0, 0), (-1, -1), 4), ("RIGHTPADDING", (0, 0), (-1, -1), 4),
        ("TOPPADDING", (0, 0), (-1, -1), 3), ("BOTTOMPADDING", (0, 0), (-1, -1), 3)]))
    S.append(t); S.append(Spacer(1, 8))
def M(name, need, how):  # one method
    S.append(KeepTogether([Paragraph(f"<font face='Courier-Bold' size='9'>{name}</font>", h3),
        Paragraph(f"<b>Why it is needed:</b> {need}", bul), Paragraph(f"<b>How it works:</b> {how}", bul), Spacer(1, 3)]))

# ---------------------------------------------------------------- cover
S += [Spacer(1, 60 * mm), Paragraph("Deterministic Automation", title), Spacer(1, 6),
      Paragraph("Project guide: what has been built, how it works, and why", sub), Spacer(1, 14),
      Paragraph("Covers Phases 1 to 12 and DAF Phases 0 to 18: Rust Engine, PostgreSQL, RabbitMQ, Redis, Python Adapter SDK,<br/>the dummy and demo-site adapters, credentials, polling, retention, the OTP / CAPTCHA<br/>workflow, the AI repair service and its agent, tests and containers", sub),
      Spacer(1, 30 * mm), Paragraph("State of the repository on 15 December 2026", sub)]

# ---------------------------------------------------------------- 1
H1("1. What this project is")
P("This system does tasks for people on web sites and services, the same way every time. A user runs a task by name with its inputs; the system does it, asks the user if the site needs a code or a sign-in, and returns the result or a clear reason why it cannot be done. Tracking parcels was the first task and is one of them, not the whole system (chapter 20, DAF Phase 13). Most chapters below were written while it was the only one and explain the parts with it.")
P("<b>Courier tracking</b> follows parcels across many courier companies through one API. A user asks "
  "\"where is tracking number X of courier Y?\"; the system asks the courier, stores the answer, translates the "
  "courier's own wording into one common set of statuses, and keeps the history.")
P("Couriers differ a lot: some have an official API, some only a website, some need a login or an OTP. The system "
  "is therefore split into two halves that never share code or a database:")
B("<b>The Engine (Rust)</b> owns the database and every business decision: who may see what, when a lookup runs, "
  "when it is retried, what a status means.",
  "<b>Adapters (Python)</b> know how to talk to exactly one courier. They fetch and extract, nothing else.",
  "<b>RabbitMQ</b> is the only channel between them. They exchange small JSON messages with a fixed, versioned format.")
H2("What exists today")
P("Milestone 1 is finished. It builds the whole pipeline with a <b>dummy courier</b> instead of a real one, so every "
  "path (success, failure, retry, timeout, crash, duplicate) could be built and tested before real couriers add their "
  "own problems.")
T(["Phase", "Delivered", "Commit"], [
  ["1", "Repository layout, Docker Compose (PostgreSQL + RabbitMQ), message schemas, fixtures, topology file, CI skeleton", "4c155b4"],
  ["2", "Engine: migrations, API keys, HTTP API, transactional dispatch (job + outbox in one transaction)", "4c155b4"],
  ["2.1", "Hardening: database integrity constraints, cross-language contract test, refresh rules", "4c155b4"],
  ["3", "Engine messaging: outbox relay, event consumer, dead-letter consumer, retry scheduler, reaper", "a1640e6"],
  ["4", "Python Adapter SDK (worker runtime) and the dummy adapter", "689606b"],
  ["5", "End-to-end test suite, Dockerfiles, full Compose stack, contracts documentation", "cd28ea1"]], [14, 128, 24])
H2("What is deliberately not built yet")
B("Notifications to users, pinned (browser) sessions",
  "AI diagnosis and sandboxed AI repair (Phases 9 and 10)",
  "Metrics, circuit breaker, production deployment (Phases 11 and 12)")

# ---------------------------------------------------------------- 2
H1("2. Architecture")
C("""
   User / client
        |  HTTPS + API key
        v
 +----------------------+        job.track         +---------------------------+
 |   Engine  (Rust)     | -----------------------> |  Adapter worker (Python)  |
 |  Axum API            |      RabbitMQ            |  SDK + one adapter        |
 |  business logic      | <----------------------- |  (today: dummy adapter)   |
 |  outbox / consumers  |  job.started, job.result +---------------------------+
 +----------+-----------+                                        |
            |  SQL (only the Engine)                             v
            v                                            courier API / website
      PostgreSQL                                          (none for the dummy)
""")
H2("Rules the whole design follows")
T(["Rule", "Why"], [
  ["Only the Engine touches the database", "One owner of the data means one place for every rule. Adapters cannot corrupt state."],
  ["Adapters and Engine talk only through messages", "They can be deployed, scaled and restarted independently, and an adapter crash cannot take the Engine down."],
  ["Delivery is at-least-once, consumers are idempotent", "No broker can promise exactly-once. Instead every message may arrive twice, late or out of order, and processing it again changes nothing."],
  ["No secrets in messages", "Messages are stored in queues and logs. Passwords and API keys never travel in them."],
  ["PostgreSQL's clock is the time authority", "Deadlines are computed and compared in the database, so clock differences between machines cannot break them."],
  ["Every external response is untrusted", "Text from a courier website may be written to manipulate software (or later an AI model). It is stored as data and never executed or logged into messages."]], [58, 108])
H2("Technology")
T(["Part", "Technology"], [
  ["Engine", "Rust 2024 edition, Tokio, Axum 0.8 (HTTP), SQLx 0.9 (PostgreSQL), Lapin 4 (RabbitMQ), tracing (JSON logs)"],
  ["Adapters", "Python 3.13 managed by uv (the system Python is never touched), aio-pika, Pydantic, structlog"],
  ["Database", "PostgreSQL 17"], ["Broker", "RabbitMQ 4 with quorum queues"],
  ["Session store", "Redis 7, used only by adapter workers (Phase 8)"],
  ["Local infrastructure", "Docker Compose only (no Kubernetes)"],
  ["Tests", "cargo test with a database per test, pytest, a process-level end-to-end suite"]], [40, 126])
H2("Repository layout")
T(["Path", "Contents"], [
  ["contracts/", "JSON Schemas, example messages (fixtures), RabbitMQ topology. Shared by Rust and Python; the source of truth for the message format."],
  ["engine/", "The Rust Engine: src/api (HTTP), src/db (queries), src/services (business logic), src/messaging (RabbitMQ), migrations/, tests/"],
  ["workers/", "courier_adapter_sdk/ (worker runtime and contracts), adapters/dummy/, tests/"],
  ["agent/", "The AI repair service: asks a model to repair or write an adapter, checks and tests the result, opens a pull request on GitHub (Phase 9, S4)"],
  ["tests-e2e/", "End-to-end tests that run the real Engine and worker"],
  ["infrastructure/", "docker-compose.yml, PostgreSQL and RabbitMQ setup scripts, smoke.sh"],
  ["docs/", "architecture.md (whole system), milestone-1.md (detailed plan + notes), contracts.md (messages)"],
  ["Makefile", "Every developer command (see chapter 10)"]], [40, 126])

# ---------------------------------------------------------------- 3
H1("3. The life of one tracking request")
P("This is the most important chapter: once this flow is clear, every table and function has an obvious place.")
T(["#", "Where", "What happens"], [
  ["1", "API", "The user sends POST /v1/tracking-requests with provider_code and tracking_number. The API key is checked."],
  ["2", "Engine, one transaction", "Four things are written together or not at all: the shipment (or the existing one is reused), the user's subscription, a tracking job in status QUEUED with its first attempt, and an outbox row containing the job.track message."],
  ["3", "Outbox relay", "A background task reads pending outbox rows and publishes them to RabbitMQ. It marks a row sent only after the broker confirmed it."],
  ["4", "Worker", "The worker receives job.track, checks it, publishes job.started, runs the adapter under a timeout, publishes job.result and only then acknowledges the job message."],
  ["5", "Engine event consumer", "job.started moves the job to PROCESSING and sets a deadline for the result. job.result closes the attempt."],
  ["6", "Engine result handling", "On success the raw response is stored, events are saved (duplicates ignored), each raw status is mapped to a normalized status, and the shipment status is updated. The job becomes COMPLETED."],
  ["7", "API", "The user reads GET /v1/tracking-requests/{id} and /events."]], [8, 34, 124])
H2("Job states")
C("""
 QUEUED --> PROCESSING --> COMPLETED            (answer received: SUCCESS or NOT_FOUND)
    |            |
    |            +--> RETRYING --> QUEUED       (attempt + 1, after a growing delay)
    |            |
    +------------+--> FAILED                    (not retryable, or attempts used up)
""")
P("Shipment status is separate from job status. The job says how the <i>lookup</i> is going; the shipment says where "
  "the <i>parcel</i> is: CREATED, PICKED_UP, IN_TRANSIT, OUT_FOR_DELIVERY, DELIVERED, RETURNED, EXCEPTION, UNKNOWN.")
H2("Why an outbox?")
P("If the Engine saved the job and then published to RabbitMQ directly, a crash between the two steps would leave a job "
  "that nobody ever works on (or a message for a job that was never saved). Writing the message into the database in "
  "the same transaction as the job removes that gap: the message exists exactly when the job exists, and the relay "
  "publishes it later, as often as needed.")
H2("Logical attempt and physical execution")
B("A <b>logical attempt</b> is (job_id, attempt). The Engine creates it, it has one message, and it is closed exactly once. Table: job_attempts.",
  "A <b>physical execution</b> is one actual run of that message by a worker. A redelivery after a crash gives a second execution of the same attempt. Table: adapter_execution_logs, keyed by an execution_id the worker generates.")
P("Each execution ends with one disposition: <b>accepted</b> (its result closed the attempt), <b>duplicate</b> (another "
  "execution's result came first), <b>stale</b> (the attempt had already been closed by the reaper or dead-letter "
  "handler) or <b>incomplete</b> (started, no result: crashed or hung). The first result wins; nothing later can change it.")

# ---------------------------------------------------------------- 4
H1("4. Reliability: what happens when things go wrong")
H2("Three separate timers")
P("Waiting in a queue, running an adapter and recovering from a lost worker are different problems. Each has its own "
  "clock, owner and error class, so a busy queue is never mistaken for a slow courier.")
T(["Timer", "Measures", "Enforced by", "Error on expiry"], [
  ["Queue-wait deadline", "Time from dispatch until some worker starts the attempt (default 15 min)", "Engine reaper, while the job is QUEUED", "QUEUE_WAIT_EXCEEDED"],
  ["Adapter timeout", "Time one execution spends inside the adapter (timeout_ms). Starts when execution starts, not when the message was sent.", "Worker (asyncio.timeout)", "ADAPTER_TIMEOUT"],
  ["Execution recovery deadline", "Time the Engine waits for a result after job.started (timeout_ms + grace)", "Engine reaper, while the job is PROCESSING", "WORKER_LOST"]], [30, 56, 36, 44])
H2("One way to close an attempt")
P("Three actors can end an attempt: the result handler, the dead-letter handler and the reaper. All call one function, "
  "close_attempt, whose heart is a single guarded UPDATE:")
C("UPDATE tracking_jobs SET status = ... \nWHERE id = $job AND attempt = $attempt AND status IN ('QUEUED','PROCESSING')")
P("Whoever commits first wins; the others match zero rows and do nothing. The decision about what comes next is made "
  "in that same place: success becomes COMPLETED; a retryable failure with attempts left becomes RETRYING with a delay "
  "of base x 2^(attempt-1), plus or minus 20 % jitter, capped; everything else becomes FAILED. Only the retry scheduler "
  "ever opens a new attempt, so two competing retries are impossible.")
H2("Failure cases and their outcome")
T(["What goes wrong", "What the system does"], [
  ["Courier is down or times out", "The adapter raises a typed error; the worker reports FAILURE with a retryable class; the Engine retries with growing delays up to max_attempts."],
  ["Courier refuses permanently (blocked, bad credentials, unparseable page)", "Non-retryable class: the job fails after one attempt."],
  ["Tracking number unknown", "Outcome NOT_FOUND. This is an answer, not a failure: job COMPLETED, shipment UNKNOWN, no retry."],
  ["Adapter runs too long", "The worker cancels it at timeout_ms, cleans up, reports ADAPTER_TIMEOUT. Other jobs in the worker are unaffected."],
  ["Worker process crashes", "Its job messages were not acknowledged, so RabbitMQ delivers them again. Same attempt, new execution."],
  ["A job crashes the worker every time", "After 4 failed deliveries RabbitMQ moves the message to a dead-letter queue. The Engine consumes that queue, closes the attempt as DELIVERY_LIMIT_EXCEEDED, retries once, and fails the job the second time."],
  ["Worker hangs without dying", "No result arrives; the reaper closes the attempt as WORKER_LOST after the recovery deadline."],
  ["No worker is running", "The job waits. If the queue-wait deadline passes, the reaper closes it as QUEUE_WAIT_EXCEEDED. Old messages are dropped by the worker when it returns."],
  ["The same result arrives twice", "The Engine records every processed message_id (inbox). The second copy is recognized and ignored."],
  ["A late result for an old attempt arrives", "Logged as a stale execution. Job state, events and stored responses are untouched."],
  ["Engine is down while a worker finishes", "The result waits in the durable queue and is processed after restart."],
  ["Worker cannot publish its result", "It does not acknowledge the job, drops its broker connection and reconnects. RabbitMQ redelivers and counts the failure."],
  ["A malformed message arrives", "Rejected to a dead-letter queue. It never blocks the messages behind it."]], [56, 110])
H2("Two lessons learned from RabbitMQ 4")
B("An explicit \"requeue this message\" (nack with requeue) is <b>not</b> counted toward the queue's delivery limit; it would loop forever. Only a delivery that ends without acknowledgement (connection or process gone) is counted. The worker therefore never requeues explicitly.",
  "The message count RabbitMQ reports for a quorum queue lags behind reality, so tests look into a queue instead of trusting its count.")
H2("Known limitation")
P("When a worker crashes, every job that process was running is lost with it. A healthy job that is delivered in step "
  "with a job that always crashes the worker, through both dead-letter cycles, also ends FAILED with "
  "DELIVERY_LIMIT_EXCEEDED, because RabbitMQ cannot tell which job caused the crash. A healthy job that arrives after "
  "the first crash, or finishes between crashes, completes. A possible later fix is to retry dead-lettered jobs one at "
  "a time so the harmful one identifies itself.")

# ---------------------------------------------------------------- 5
H1("5. Data model")
P("PostgreSQL, owned by the Engine. All IDs are UUID version 7 (time-ordered). Nine migrations in "
  "engine/migrations create everything.")
T(["Table", "Purpose"], [
  ["users, api_keys", "Callers. Only the SHA-256 hash and a 12-character prefix of each API key are stored."],
  ["providers", "Courier definitions: timeout_ms, queue_wait_max_ms, result_grace_ms, max_attempts, retry delays."],
  ["adapters, adapter_versions", "Which adapter (and queue) serves a provider."],
  ["provider_status_mappings", "Courier wording -> normalized status, e.g. PKG_DELIVERED -> DELIVERED."],
  ["shipments", "One \"generation\" of a tracking number with its current status. Couriers reuse numbers, so uniqueness applies only to non-archived rows."],
  ["tracking_requests", "A user's subscription to a shipment. Users own subscriptions, never shipments, so two users tracking the same parcel share one shipment and one lookup."],
  ["tracking_jobs", "One lookup of a shipment: status, attempt counter, the three deadlines, dead_letter_count, correlation_id. At most one active job per shipment (unique index)."],
  ["job_attempts", "One row per logical attempt: outcome, error class, who closed it, the accepted execution, execution count."],
  ["adapter_execution_logs", "One row per physical execution: worker, delivery count, times, reported outcome, disposition."],
  ["raw_tracking_responses", "The courier's answer exactly as received, for debugging and later AI analysis."],
  ["tracking_events", "Event history with raw and normalized status. Unique per shipment and content, so repeated lookups add no duplicates."],
  ["outbox_messages", "Messages waiting to be published (transactional outbox)."],
  ["processed_messages", "The inbox: (consumer, message_id) of every handled message, for deduplication."],
  ["dead_letters", "A record of every dead-lettered job message and whether it changed a job."]], [44, 122])
H2("Rules enforced by the database itself (migration 0009)")
P("Application code can have bugs, so the most important invariants are also constraints. A violation names the rule.")
B("Each job status requires its timestamp: QUEUED needs a queue deadline, PROCESSING an execution deadline, RETRYING a next-attempt time.",
  "A job is COMPLETED only with an outcome; completed_at is set exactly for terminal jobs; attempt never exceeds max_attempts.",
  "Every job has a job_attempts row for its current attempt (a deferred trigger that checks at commit).",
  "No job can be created for an archived shipment, and a shipment with an active job cannot be archived (triggers that lock the shipment row first).",
  "An outbox row and the message inside it must carry the same message_id and type.",
  "At most one enabled adapter per provider; API key hashes must be 32 bytes.")
H2("Concurrent requests")
P("Twenty identical requests arriving at the same instant must not create twenty shipments or jobs. The create "
  "transaction uses INSERT ... ON CONFLICT on the unique indexes: the first insert wins and locks the row, the others "
  "wait and then reuse it. The result, verified by tests: one shipment, one subscription per user, one job, one message.")

# ---------------------------------------------------------------- 6
H1("6. HTTP API and security")
P("The Engine listens on port 8080. Every /v1 route needs <font face='Courier'>Authorization: Bearer &lt;api-key&gt;</font>. "
  "Every response carries X-Correlation-Id. Errors always have the shape {\"error\": {code, message, details}}.")
T(["Method and path", "Behaviour"], [
  ["GET /healthz", "The process is alive."], ["GET /readyz", "PostgreSQL and RabbitMQ are reachable."],
  ["GET /v1/providers", "Enabled couriers."],
  ["POST /v1/tracking-requests", "Start tracking. 201 for a new subscription, 200 if the caller already has it. 404 unknown provider, 422 invalid input."],
  ["GET /v1/tracking-requests", "The caller's requests, paginated."],
  ["GET /v1/tracking-requests/{id}", "Request, shipment status and latest job."],
  ["GET .../{id}/events", "Event history with raw and normalized status."],
  ["GET .../{id}/jobs", "Lookup jobs with status, attempt, error class."],
  ["POST .../{id}/refresh", "Ask for a fresh lookup: 202 job_created, or 200 job_already_active. 409 if the shipment is archived."],
  ["DELETE .../{id}", "Cancel the caller's own subscription. 204."],
  ["GET /v1/status-mappings", "Platform admins: the status mappings (?provider_code=, ?limit=, ?cursor=)."],
  ["GET /v1/status-mappings/unmapped", "Platform admins: wordings no mapping covers, most frequent first."],
  ["PUT /v1/status-mappings", "Platform admins: {provider_code, raw_status, normalized_status}; applied to stored events, audited."],
  ["DELETE /v1/status-mappings", "Platform admins: ?provider_code=&raw_status=; the events become UNKNOWN again."],
  ["GET /v1/alerts", "Platform admins: alerts, newest first (?kind=, ?cursor=, ?limit=)."]], [52, 114])
H2("API keys")
B("Format: ctk_&lt;12-character prefix&gt;_&lt;256-bit random secret&gt;.",
  "Created with the command line (admin create-user / create-api-key) and printed exactly once.",
  "Only the prefix and the SHA-256 hash are stored. Lookup is by prefix; comparison is constant-time, so timing reveals nothing.",
  "Keys can be revoked. They never appear in logs.")
H2("Access control")
P("Every query is filtered by the caller's user ID. Using another user's request ID returns 404, exactly like an ID "
  "that does not exist, so the API never confirms that someone else's request exists. Subscribers of the same shipment "
  "see the same events but never each other.")
H2("Other security measures in place")
B("RabbitMQ accounts: the Engine account manages the topology; each worker has its own account (adapter-<key>, since S3) that can only read its adapter's queues and publish the worker events. It cannot create anything and has no database access, and the Engine accepts an event only from the account of the job's own adapter.",
  "Configuration objects print [redacted] instead of connection strings.",
  "Unexpected adapter errors are reported by type only; their text (possibly courier content) stays in the worker log.",
  "Containers run as non-root users and have no secrets baked into the images.")

# ---------------------------------------------------------------- 7
H1("7. Messages between Engine and workers")
P("All messages are JSON inside one common envelope. The exact definitions are the JSON Schemas in "
  "contracts/schemas/v1; docs/contracts.md explains them in prose.")
T(["Envelope field", "Meaning"], [
  ["message_id", "Unique per message. Consumers deduplicate on it."],
  ["type, schema_version", "job.track / job.started / job.result, version \"1.0\". Unknown fields are ignored; an unknown major version is rejected."],
  ["correlation_id", "Created for the API request and copied into every message and log line, so one ID traces a request through both programs."],
  ["causation_id", "The message this one answers."], ["producer, occurred_at", "Who sent it and when (UTC)."]], [44, 122])
T(["Message", "Direction", "Content"], [
  ["job.track", "Engine -> worker", "job_id, attempt, adapter_key, provider_code, tracking_number, params, timeout_ms, expires_at"],
  ["job.started", "worker -> Engine", "job_id, attempt, execution_id, delivery_count, worker_id, adapter version, started_at"],
  ["job.result", "worker -> Engine", "The same identity plus finished_at, outcome (SUCCESS / NOT_FOUND / FAILURE), raw_response and events on success, error (class, message, retryable) on failure"]], [26, 30, 110])
H2("RabbitMQ topology (contracts/topology.yaml)")
T(["Queue", "Receives", "Consumer"], [
  ["adapter.dummy.jobs", "job.track for the dummy adapter (delivery limit 3, then dead-lettered)", "Dummy workers"],
  ["engine.events", "job.started and job.result", "Engine event consumer"],
  ["adapter.dummy.jobs.dlq", "Dead-lettered job messages", "Engine dead-letter consumer"],
  ["engine.events.dlq", "Events the Engine rejected as malformed", "None (kept for operators)"]], [44, 86, 36])
H2("How the two languages are kept in agreement")
B("The same fixture files (valid and invalid examples) are run through the Rust parser and the Python models; both must accept and reject the same ones.",
  "A \"golden file\" test: the Engine's real message builder writes a job.track message to a committed file, and the Python side validates that file. If the Rust output changes, the test fails until the file is regenerated on purpose (make update-contract-fixtures; refused in CI).")

# ---------------------------------------------------------------- 8
H1("8. Important functions: the Engine (Rust)")
P("Paths are relative to engine/src.")
H2("Dispatch and API keys")
M("services/dispatch.rs: create request / refresh", "Starting a lookup must be all-or-nothing and safe under simultaneous requests.",
  "One transaction: upsert the shipment (ON CONFLICT locks the row), insert the subscription, insert the job only if no active job exists, then the attempt row and the outbox row. Deadlines use the database clock.")
M("dispatch::job_track_message(...)", "The message format must be testable without a database.",
  "A pure function that builds the job.track envelope from its inputs. The golden-file contract test calls it directly.")
M("services/api_keys.rs: issue / issue_with", "Keys must be unguessable and never stored in readable form.",
  "Generates a random prefix and secret from the operating system, stores only prefix and SHA-256 hash, returns the full key once. Retries if a prefix collides.")
M("api/auth.rs: authentication extractor", "Every /v1 route needs an identified caller.",
  "Parses the Bearer header, finds the key by prefix, compares hashes in constant time, rejects revoked keys with 401, records last_used_at.")
H2("Messaging")
M("messaging/relay.rs: relay_once(pool, publisher, batch)", "Outbox rows must reach RabbitMQ at least once, even across crashes.",
  "Selects pending rows with FOR UPDATE SKIP LOCKED (so several relays never take the same row), publishes each, and marks it sent only after the broker confirmed it. A crash in between just causes a second publish with the same message_id.")
M("messaging/broker.rs: run / declare_topology / BrokerPublisher", "The Engine must survive broker outages and own the queue layout.",
  "run is a reconnect loop. On each connection it declares exchanges and queues from topology.yaml, then starts the relay and the two consumers. Publishing uses confirms, the mandatory flag and persistent messages.")
M("messaging/contracts.rs: parse_incoming_event(body)", "Nothing from outside may be trusted, including messages.",
  "Checks size, JSON shape, version and every field rule (mirroring the JSON Schemas) and returns a typed Started or Result event, or a reason for rejection.")
M("messaging/topology.rs: Topology::load / with_prefix", "Queue names must have one source, and tests need private copies.",
  "Reads topology.yaml (embedded at compile time). with_prefix puts a prefix before every exchange and queue name; ENGINE_TOPOLOGY_PREFIX uses it for end-to-end tests.")
H2("Business logic")
M("services/events.rs: handle_event -> on_started / on_result", "Worker events must be applied exactly once in effect, in any order.",
  "One transaction: record the message_id in the inbox (a duplicate stops here), lock the job, upsert the execution row by execution_id. on_started moves QUEUED to PROCESSING and sets the recovery deadline. on_result calls close_attempt and, if it won, stores the answer. The message is acknowledged only after commit.")
M("services/events.rs: store_answer", "A successful result must become stored history and a shipment status.",
  "Saves the raw response, inserts events (the unique key drops duplicates), maps each raw status through provider_status_mappings (unknown wording becomes UNKNOWN, the raw value is kept) and updates the shipment.")
M("services/close_attempt.rs: close_attempt", "Three actors may try to end the same attempt at the same moment.",
  "The single guarded UPDATE described in chapter 4. Decides COMPLETED, RETRYING (with the back-off delay) or FAILED, and counts dead-letters inside the same statement.")
M("services/dead_letter.rs: handle_dead_letter", "A job whose message was dead-lettered would otherwise stay open until a deadline.",
  "Reads job_id and attempt from the dead-lettered message, calls close_attempt with DELIVERY_LIMIT_EXCEEDED, and always writes a dead_letters row saying whether it applied. A dead-letter for an already closed attempt changes nothing.")
M("services/reaper.rs: reap_expired", "Safety net: no job may stay QUEUED or PROCESSING forever.",
  "Every second, selects jobs past their queue or execution deadline (SKIP LOCKED) and closes them as QUEUE_WAIT_EXCEEDED or WORKER_LOST.")
M("services/retry_scheduler.rs: open_due_attempts", "Exactly one actor may start a new attempt.",
  "Selects RETRYING jobs whose time has come (SKIP LOCKED) and, in one transaction, sets QUEUED, increments attempt, sets a new deadline and inserts the attempt and outbox rows.")
M("cli.rs: serve / migrate / admin", "One binary for running, migrating and administering.",
  "serve starts the API plus the broker session, scheduler and reaper, and shuts them down in order on SIGTERM (requests first, then background tasks).")

# ---------------------------------------------------------------- 9
H1("9. Important functions: Adapter SDK and dummy adapter (Python)")
P("Paths are relative to workers. An adapter author writes one class with one method; the SDK does the rest.")
C("""
class MyCourier(Adapter):
    key = "mycourier"; version = "1.0.0"

    async def track(self, request, ctx) -> TrackingResult:
        client = await ctx.enter(httpx.AsyncClient())      # closed automatically
        ...
        raise ShipmentNotFound(...)   # or RateLimited(...), ParseError(...), ...
        return TrackingResult(raw_response, events)

run(MyCourier())
""")
M("courier_adapter_sdk/worker.py: Worker.submit", "A slow job must not block the others, and the number of parallel jobs must be bounded.",
  "Takes a slot from a semaphore of size WORKER_CONCURRENCY and starts the job as its own asyncio task. It returns when the job has started, not when it finishes.")
M("Worker._run", "The job message may be acknowledged only when its result is safely stored by the broker.",
  "validate -> drop if expired -> publish job.started -> run adapter -> publish job.result (confirmed) -> acknowledge. Cleanup always runs at the end.")
M("Worker._accept", "Bad or outdated messages must never reach an adapter.",
  "Invalid, oversized or foreign messages are rejected to the dead-letter queue. A first delivery that arrives after expires_at (plus 5 s tolerance) is dropped; a redelivery is always executed.")
M("Worker._execute", "Every way an adapter can end needs one consistent classification.",
  "Runs adapter.track inside asyncio.timeout(timeout_ms). Timeout -> ADAPTER_TIMEOUT, ShipmentNotFound -> NOT_FOUND, typed errors -> their class, anything else -> INTERNAL.")
M("Worker._publish_result", "A result the Engine never receives must not be lost silently.",
  "Builds and validates job.result, replaces an oversized result with a failure, publishes with confirmation. If publishing fails, the job is left unacknowledged and the session is dropped so RabbitMQ redelivers.")
M("Worker.drain / WorkerProcess.run", "Deployments and outages must not lose or duplicate work unnecessarily.",
  "On SIGTERM the worker stops consuming, lets running jobs finish within WORKER_SHUTDOWN_GRACE_S, then cancels the rest. run reconnects with a capped back-off and waits for its queue if the Engine has not created it yet.")
M("context.py: JobContext.enter / on_cleanup", "A failed, timed-out or cancelled job must not leak HTTP clients (later: browsers).",
  "Resources are registered on an exit stack. The SDK closes it after every job, protected from cancellation and limited by WORKER_CLEANUP_TIMEOUT_S.")
M("errors.py: AdapterError classes and describe()", "The Engine decides about retries from the error class, so classification must be deterministic.",
  "Each error class fixes its error_class and whether it is retryable (NetworkTimeout, RateLimited: yes; Blocked, ParseError: no). describe() turns any exception into the error section of a result.")
M("contracts/*.py: Pydantic models; envelope.new_id()", "Python must read and write exactly the agreed message format.",
  "Models mirror the JSON Schemas (lowercase UUIDs, UTC timestamps with Z, outcome rules). new_id builds a UUID version 7 by hand because Python 3.13 has none built in.")
M("topology.py: routes_for(adapter_key)", "Queue names must come from the shared topology file, not be typed twice.", "Finds the queue bound to job.track.v1.&lt;adapter_key&gt; and the events exchange.")
H2("The dummy adapter (adapters/dummy/adapter.py)")
P("It calls nothing external. The tracking-number prefix selects a behaviour, which is how every path can be tested on demand.")
T(["Prefix", "Behaviour"], [
  ["DUMMY-OK-", "Three events ending in delivered"], ["DUMMY-TRANSIT-", "Two events, in transit"],
  ["DUMMY-ODD-", "Includes a status the Engine has no mapping for"], ["DUMMY-NOTFOUND-", "Number unknown"],
  ["DUMMY-FAIL- / DUMMY-FATAL-", "Retryable failure every time / permanent failure"],
  ["DUMMY-FLAKY-", "Fails the first attempt, then succeeds"],
  ["DUMMY-SLOW- / DUMMY-DELAY-&lt;ms&gt;-", "Never finishes (timeout) / waits the given time, then succeeds"],
  ["DUMMY-HANG-, -CRASHONCE-, -CRASH-, -DUP-", "Simulated worker hang, crash once, crash always, duplicated result. These act only with WORKER_ALLOW_FAULT_INJECTION=true; otherwise they are an ordinary INTERNAL failure, so a production worker cannot be made to crash by a tracking number."]], [56, 110])

# ---------------------------------------------------------------- 10
H1("10. Running, testing and operating")
H2("Commands (Makefile)")
T(["Command", "What it does"], [
  ["make setup", "Creates the project-local Python environments with uv (Python 3.13). The system Python is untouched."],
  ["make up-deps / verify-deps", "Starts PostgreSQL (host port 55432) and RabbitMQ (5672, management UI 15672) and checks users and permissions."],
  ["make migrate", "Applies database migrations."],
  ["make run-engine / run-worker", "Runs the Engine and the dummy worker on the host."],
  ["make test-contracts", "Schemas, fixtures, topology (76 tests)."],
  ["make test-engine", "cargo fmt, clippy with warnings as errors, 120 unit and integration tests."],
  ["make test-adapters", "ruff, mypy (strict), 136 tests including real RabbitMQ."],
  ["make test-e2e", "26 end-to-end tests, about 80 seconds."],
  ["make test", "All of the above."],
  ["./install.sh", "Sets up a server, or brings it up to date: .env with random secrets (only if missing), the images CI published for this commit pulled (nothing built), data stores, migrations, worker accounts and tokens, the Engine and every courier's worker, and the first platform admin (key printed once). Run twice, it changes nothing (docs/install.md)."],
  ["make deploy", "Pulls the published images of the commit checked out and restarts only the services whose image changed (COURIER_BUILD_LOCALLY=true builds them here instead)."],
  ["make up", "Starts the container stack: data stores and the Engine, no demo or test courier; on a development machine it builds the images there."],
  ["make up-test / make smoke", "Tests only: adds the demo website and the demo and dummy workers (Compose profile test); make smoke sends one tracking request through them."],
  ["make down / destroy", "Stops containers (destroy also deletes the data volumes)."]], [50, 116])
H2("Trying it by hand")
C("""
make up-deps && make migrate
cd engine && cargo run -- admin create-organization --name "Acme Traders"
cargo run -- admin create-user --email you@example.com --organization "Acme Traders"   # key printed once
make run-engine          # terminal 1
make run-worker          # terminal 2
curl -H "Authorization: Bearer <key>" -H 'content-type: application/json' \\
     -d '{"provider_code":"dummy","tracking_number":"DUMMY-OK-1"}' \\
     http://127.0.0.1:8080/v1/tracking-requests
""")
H2("How the tests are organized")
T(["Suite", "Technique"], [
  ["Engine", "Each test gets its own empty database. Handlers are called directly so message order can be controlled exactly (result before started, stale dead-letter, reaper racing the dead-letter handler). Broker tests use a randomly prefixed topology that is deleted afterwards."],
  ["Adapter SDK", "Jobs wait on gates the test opens, so \"exactly 2 jobs run at once\" is proven without sleeps. Integration tests start the real worker process and send it real signals."],
  ["End-to-end", "tests-e2e/harness.py starts the real Engine binary and worker as supervised processes on a private database (courier_e2e) and prefixed queues, restarts the worker when it dies, and can stop or kill either one. Provider timings are shortened so failures play out in seconds."]], [30, 136])
H2("Configuration (.env, created from .env.example)")
T(["Setting", "Meaning"], [
  ["DATABASE_URL, ENGINE_AMQP_URL, WORKER_AMQP_URL", "Connection strings. Secrets: never logged."],
  ["ENGINE_HTTP_ADDR", "API address, default 127.0.0.1:8080."],
  ["OUTBOX_POLL_MS, RETRY_SCHEDULER_INTERVAL_MS, REAPER_INTERVAL_MS", "How often the background tasks look for work (250 / 500 / 1000 ms)."],
  ["MAX_DEAD_LETTER_RETRIES", "Retries after a dead-letter (1)."],
  ["WORKER_CONCURRENCY, WORKER_PREFETCH", "Parallel jobs per worker (4)."],
  ["WORKER_SHUTDOWN_GRACE_S, WORKER_CLEANUP_TIMEOUT_S", "Shutdown and cleanup limits (30 s / 5 s)."],
  ["WORKER_ALLOW_FAULT_INJECTION", "Test environments only."],
  ["Per provider, in the providers table", "timeout_ms, queue_wait_max_ms, result_grace_ms, max_attempts, retry_base_ms, retry_max_ms"]], [70, 96])

# ---------------------------------------------------------------- 11
H1("11. Phase 6: credentials, real adapters, rate limiting")
P("<b>Since removed:</b> the DHL adapter of this chapter was removed on 2026-11-30 with the other hand-written courier adapters (chapter 19). Credentials, the resolve API and rate limiting work as described; the Engine's tests now use a test courier that needs a key.")
P("Phase 6 lets the system talk to real couriers. That needs three things the dummy courier never did: secrets (API keys), "
  "politeness towards the courier (rate limits). Full details are in docs/phase-6.md.")
H2("How a secret travels")
B("An operator stores the secret with the admin command set-credential. The Engine encrypts it; the database holds only ciphertext.",
  "The job message carries only credential_ref, an ID that is useless on its own. No secret ever enters RabbitMQ.",
  "The worker exchanges the reference for the secret over the Engine's internal HTTP API, proving who it is with a worker token.",
  "The Engine answers only for a job of that worker's adapter that is in flight right now, and records every request in an append-only audit log.",
  "The adapter holds the secret in memory for one job. The Secret type prints only its field names, so it cannot be logged by accident.")
H2("Important functions")
M("MasterKey::seal / open (services/crypto.rs)",
  "Secrets must not be stored in plain text.",
  "Envelope encryption with AES-256-GCM: a random data key encrypts the secret, the master key (CREDENTIAL_MASTER_KEY) encrypts the data key. Both are bound to the credential and provider IDs, so ciphertext copied to another row cannot be opened.")
M("credentials::resolve (services/credentials.rs)",
  "Decides whether a worker may have a secret; the one place that hands secrets out.",
  "Checks, in one transaction: the token's adapter serves the job, the attempt is the job's current one and is QUEUED or PROCESSING, the reference belongs to the job's provider, a credential is in use. Writes an audit row for every outcome. All refusals look identical to the caller (403).")
M("worker_tokens::issue / authenticate",
  "Workers need an identity that is separate from user API keys and tied to one adapter.",
  "Token cwt_<prefix>_<secret>; only the prefix and the SHA-256 hash are stored; compared in constant time; revocable.")
M("DispatchTarget::blocked_reason (db/providers.rs)",
  "A job that cannot succeed, or must not run, should never be created.",
  "Refuses providers that need a credential but have none (until Phase 13 also website providers without a recorded permission). The API answers 409 provider_unavailable.")
M("reserve_dispatch_slot (db/providers.rs)",
  "A courier's API must not be called faster than it allows.",
  "Each provider has min_dispatch_interval_ms. Inside the dispatch transaction the next free time slot is taken from the provider row (row lock = no two jobs share a slot). The outbox message becomes publishable at its slot and the queue-wait deadline starts there.")
M("set_test_providers_enabled (ENABLE_DUMMY_PROVIDER)",
  "Test couriers must not be offered in production.",
  "At start-up the Engine enables or disables every provider flagged is_test (dummy, demosite).")
M("JobContext.credentials() and JobContext.http() (SDK)",
  "Adapters need the secret and an HTTP client without handling tokens, cleanup or error mapping themselves.",
  "credentials() calls the Engine with the job's own identity. http() returns a client that is closed when the job ends. check_status() and describe() turn HTTP statuses and network failures into the right error class (429 with Retry-After, 5xx, 401, 403, timeouts).")
M("DhlAdapter.track and parse_shipments (adapters/dhl)",
  "The first official-API courier.",
  "Calls DHL's Shipment Tracking - Unified API with the key in a header, then turns the JSON into events. Written from DHL's published description and tested against a fake DHL server; not yet tried against the real API.")
M("DemoSiteAdapter.track and parse_tracking_page (adapters/demosite)",
  "The first scraping adapter, built without touching any real website.",
  "Fetches a page of the demo courier website shipped in demo_site/ and parses its history table with BeautifulSoup. A redesigned page is reported as SCHEMA_DRIFT, an unreadable value as PARSE_ERROR; page text is treated as data only.")
H2("Operating it")
C("""
make master-key        # put the output in .env as CREDENTIAL_MASTER_KEY
cd engine
cargo run -- admin set-credential --provider dhl < dhl.json     # {"api_key": "..."}
cargo run -- admin create-worker-token --adapter dhl            # printed once
""")
P("Losing the master key makes the stored credentials unreadable: back it up separately from the database.")

# ---------------------------------------------------------------- 12
H1("12. Phase 7: re-polling, status mappings, archiving")
P("Until Phase 7 a shipment was looked up once, an unknown courier wording stayed unknown for ever, and the database only grew. "
  "Phase 7 fixes those three things. No message changed and the adapters were not touched. Full details are in docs/phase-7.md.")
H2("Automatic re-polling")
B("The Engine looks a shipment up again and again until it is DELIVERED or RETURNED. A poll is an ordinary job (trigger poll), so retries, timers, rate limits and credentials all apply.",
  "Each provider has a policy: poll_interval_ms (0 = never polled), poll_max_interval_ms and poll_give_up_days. DHL: every 30 minutes, slowing down to every 6 hours.",
  "While nothing new appears the interval doubles up to the maximum; a new event resets it.",
  "Polling stops when the shipment is finished, when nobody is subscribed any more, or after poll_give_up_days without news. It pauses while the provider is unavailable.",
  "The API shows the next lookup as next_check_at.")
H2("Status-mapping management")
B("admin list-unmapped-statuses shows courier wordings that have no mapping, most frequent first.",
  "admin set-status-mapping maps a wording. The change is also applied to the past: stored events are re-normalized and every affected shipment's status is recomputed, in one transaction.",
  "Every change is written to the audit log with the value it replaced.")
H2("Archiving and retention")
B("Archive: a shipment is closed 90 days (reuse_window_days) after it finished, or after 90 days without subscriber and news. The same tracking number then starts a new shipment.",
  "Purge: RETENTION_DAYS (180) after archiving, its events and raw responses are deleted. The shipment, its jobs and the users' requests stay. This cannot be undone; 0 switches it off.",
  "Messages: sent outbox rows are deleted after 7 days, dedupe (inbox) rows after 30.",
  "Runs every 5 minutes and on demand: make maintenance.")
H2("Important functions")
M("polling::poll_due (services/polling.rs)",
  "Something must start the next lookup of every open shipment, exactly once, even with several Engine instances.",
  "Locks shipments whose next_poll_at has passed (FOR UPDATE SKIP LOCKED) and, in the same transaction, creates their jobs with the same ensure_job the API uses. Shipments that are finished, unwatched or stale are taken off the schedule instead.")
M("polling::schedule_next_poll",
  "One place decides when a shipment is looked up next.",
  "next_poll_at = now + min(maximum, base interval x 2^(lookups without news)); cleared for finished or archived shipments and for providers without a policy. Called whenever a job is created and whenever a result brings news.")
M("events::recompute_shipment_status",
  "The shipment status must always follow from its event history, whether a result arrives or a mapping changes.",
  "Sets the status to that of the newest event with a known status, sets or clears terminal_at, and takes a finished shipment off the polling schedule. Reports whether the status changed.")
M("mappings::set_mapping / remove_mapping / list_unmapped (services/mappings.rs)",
  "Operators must be able to teach the system a courier's wording without losing or falsifying history.",
  "Stores the mapping, locks the affected shipments in a fixed order, rewrites the normalized status of matching events, recomputes each shipment, reschedules polling where needed and writes an audit row - all or nothing.")
M("retention::archive_due / purge_due / clean_messages / run_maintenance (services/retention.rs)",
  "Couriers reuse tracking numbers, and old data must not accumulate for ever.",
  "Each step selects a bounded batch of due rows, skipping rows another instance holds, and repeats until nothing is left. A shipment with a running lookup is never archived.")

# ---------------------------------------------------------------- 13
H1("13. Phase 8: one-time codes, CAPTCHAs and the human interface")
P("<b>Since removed (2026-12-07):</b> the human interface is gone; the system is a server only, and challenges are listed and answered through the API (GET /v1/interventions, POST /v1/interventions/{id}/response).")
P("Some courier websites show the tracking page only after a step that needs a person: a code texted to the consignee, or a CAPTCHA. "
  "Phase 8 lets a lookup stop at that step, ask the right user and continue with the answer. Full details are in docs/phase-8.md.")
H2("The workflow in seven steps")
B("The adapter meets the step and raises otp_required(...) or captcha_required(...), handing over its <b>session</b>: the plain data it needs to continue (a transaction ID, cookies).",
  "The worker encrypts the session, stores it in <b>Redis</b> with an expiry, sends job.intervention_required to the Engine and acknowledges the job. It does not wait; it takes the next job.",
  "The Engine sets the job to WAITING_FOR_OTP or WAITING_FOR_CAPTCHA and creates a human_interventions row assigned to one user: the one who started the lookup.",
  "The user sees the question (prompt, and the picture for a CAPTCHA) through GET /v1/interventions or the human interface, and posts the answer.",
  "The Engine checks the answer's form, stores it encrypted, puts the job back to QUEUED in the <b>same attempt</b> and sends job.resume. That message holds only two IDs, never the answer.",
  "Any worker of the adapter loads the session from Redis, fetches the answer from the Engine's internal API (worker token, audited) and calls adapter.resume(session, answer).",
  "The result closes the attempt as usual. The answer, the picture and the session are deleted.")
H2("How it can end")
T(["Situation", "Result"], [
  ["Right answer", "Job COMPLETED on the same attempt; two executions: suspended, then accepted."],
  ["The provider refuses the answer", "The old challenge becomes rejected; a new one is put to the user."],
  ["More than max_challenges (3) in one job", "Job FAILED with CHALLENGE_LIMIT_EXCEEDED, no retry."],
  ["Nobody answers in time (default 10 minutes)", "Job EXPIRED with INTERVENTION_EXPIRED. A poll or manual refresh starts over."],
  ["The session is gone (Redis restarted, expired)", "The worker reports SESSION_LOST; a new attempt runs and asks again."],
  ["Answer of the wrong length or characters", "Refused at once (422); the challenge stays open. Five such answers close it."]], [62, 104])
H2("Why it is safe")
B("The answer is never in a RabbitMQ message and never in a log. It is stored encrypted with the master key and deleted when the challenge closes.",
  "The session never reaches the Engine. In Redis it is ciphertext (AES-256-GCM, key WORKER_SESSION_KEY), bound to its reference, and it expires.",
  "A challenge is visible to one user only; everybody else gets 404. Only a worker of the job's adapter can fetch the answer, only while that attempt runs, and only by naming the session the challenge was raised with.",
  "Only one worker at a time may continue a session. A lease in Redis (taken atomically, owned by a random token, expiring by itself) stops two deliveries of the same job.resume from both submitting the answer. A copy that arrives after the outcome was reported is simply acknowledged.",
  "The lease does not make provider calls exactly-once: a worker can submit the code and die before reporting. The resume then runs again after the lease expires, and the user may be asked once more.",
  "CAPTCHAs are never solved by software. The picture is passed to the user unchanged; only PNG, JPEG, GIF and WebP are accepted (no SVG, which can contain scripts).",
  "The prompt is written by the adapter. Text from the courier's page is untrusted and is never shown or followed.")
H2("The human interface")
P("A small FastAPI website (courier-human-interface/, http://localhost:8088). The user signs in with their API key, sees what is waiting, "
  "and answers. It is only a client of the Engine's public API: it has no database, RabbitMQ or Redis access and no secrets, so it can "
  "never show more than the signed-in user's key allows. The browser gets a random cookie, not the key; every form carries an "
  "anti-forgery token; the pages allow no scripts at all.")
H2("Trying it with the demo site")
B("Start the test stack: make up-test (a new .env already has CREDENTIAL_MASTER_KEY; each worker's session key and token are made by make worker-accounts and make worker-tokens).",
  "Track DEMO-OTP-1 or DEMO-CAPTCHA-1 with provider demosite.",
  "List the challenge with GET /v1/interventions and answer it with POST /v1/interventions/{id}/response. The code for the OTP is shown by the site's pretend phone: http://localhost:8090/inbox?number=DEMO-OTP-1. The CAPTCHA is read from the picture (GET /v1/interventions/{id}).",
  "After the answer the request completes with status IN_TRANSIT.")
H2("Important functions")
M("interventions::on_intervention_required (Engine, services/interventions.rs)",
  "The Engine must turn a worker's question into a waiting job and a task for exactly one user, even if the message arrives twice or late.",
  "Locks the job's attempt, records the execution as suspended, marks an earlier answered challenge as rejected, enforces max_challenges, sets WAITING_FOR_* with a deadline and inserts the human_interventions row. A message for a closed attempt changes nothing.")
M("interventions::submit",
  "A user's answer must be accepted once, only from the assigned user, only while the challenge is open, and must lead to exactly one resume.",
  "In one transaction: locks shipment then job, checks owner, state, expiry and the answer's form, encrypts the answer, sets the job to QUEUED with a new queue deadline and writes the job.resume outbox row.")
M("interventions::resolve_response",
  "The worker needs the answer, but nobody else may get it.",
  "Authenticates the worker token, checks that the challenge belongs to that adapter's job and current running attempt, decrypts and returns the answer, and writes an audit row. Repeatable, so a redelivered resume still works.")
M("interventions::expire_due",
  "A job must not wait for ever for a person.",
  "Called by the reaper: jobs whose intervention deadline passed become EXPIRED (INTERVENTION_EXPIRED); challenges of attempts that ended another way are closed and wiped.")
M("otp_required / captcha_required and Adapter.resume (SDK, interventions.py, base.py)",
  "Adapter authors need one simple way to say that a person is needed and to continue afterwards.",
  "Both build a NeedsHuman signal with kind, prompt, answer format, optional picture and the session. resume(request, ctx, session, response) continues, possibly in another process, and may raise a new challenge.")
M("Worker._pause / _call_adapter / _publish_intervention (SDK, worker.py)",
  "The worker must park a lookup without holding a slot, and continue it without ever exposing the answer.",
  "_pause stores the session under a new reference before anything is reported. _call_adapter, for job.resume, loads the session (missing means SESSION_LOST), fetches the answer and calls resume. The session is deleted only after the result is confirmed and acknowledged, so a redelivery can run again.")
M("Worker._take_lease / _release_lease and the store's acquire_lease / release_lease (SDK)",
  "RabbitMQ can hand the same job.resume to two workers at once; both must not submit the user's answer.",
  "SET NX PX creates the lease only if absent, with a lifetime of the job's timeout plus a margin. A worker that finds it taken keeps its message and waits: it acknowledges if the other execution reports, takes over if the lease is released or expires, and hands the message back to the broker if the wait runs out. Release is compare-and-delete on the owner token, in a finally block.")
M("SessionCipher and RedisSessionStore (SDK, sessions.py)",
  "Sessions can contain cookies and must survive a worker restart without being readable by anyone who reads Redis.",
  "seal() encrypts with AES-256-GCM using the session reference as authenticated data, so a value copied under another reference does not open. The store saves it with an expiry; an unreadable or missing value is treated as lost.")
M("create_app (human interface, app.py) with image_src and answer_field",
  "Users need a page to answer on, and that page must not become a way to see other users' data or to run injected content.",
  "Every page calls the Engine with the signed-in user's key. image_src embeds a picture only if it is a plain image of an allowed type; answer_field derives input hints from the answer format; the Engine still validates.")
H2("Deliberate differences from the original design")
B("job.resume is delivered to the adapter's normal jobs queue instead of a separate resume queue: one consumer, one delivery limit, one dead-letter path.",
  "Only portable sessions are built. Pinned sessions (a live browser page that only one worker holds) come with the first browser adapter.",
  "Users answer with their API key (through the API or the human interface) instead of a one-time link, because the system cannot send links to users yet.",
  "Challenges have their own limit (max_challenges) instead of using up retry attempts.")

# ---------------------------------------------------------------- 14
H1("14. Indian couriers")
P("<b>Since removed:</b> these adapters were removed on 2026-11-30 (migration 0021). The shared helpers adapters/india.py and adapters/tables.py stay: every adapter the AI writes uses them. This chapter is the record of how the adapters were built.")
P("Between Phase 8 and Phase 9 five adapters were added; SkyKing was removed again in Phase 11, so four remain. Each was written from what the courier publishes or from what its public tracking page does. "
  "No consignment was looked up on any courier's system, so none has been tried against the real service. (Their document, docs/indian-couriers.md, has since been removed.)")
T(["Courier", "How it is tracked", "Needs before use"], [
  ["Delhivery", "Official tracking API with an account token", "API token (stored as a credential)"],
  ["Safexpress", "Customer API: OAuth2 client credentials and an API key. The public website demands an OTP and a CAPTCHA.", "Client id, client secret, API key; endpoint address to be confirmed"],
  ["ABT Parcel Service", "The tracking form on its website. Tracking was switched off for maintenance in November 2026.", "ABT's permission; a saved result page"],
  ["Balaji Roadlines", "The LR tracking page of Sri Balaji Transport Lines", "The company's permission; a saved result page"],
], [32, 76, 56])
H2("Safe by default")
B("All four are in the database, but the Engine refuses a job for any of them until its requirement is met: a stored credential for the two APIs (and, until Phase 13, a recorded permission for the two websites).",
  "The ABT and Balaji result pages could not be examined. Their adapters read a page only if it has a table with a date column and a status column; anything else is reported as SCHEMA_DRIFT, never guessed.",
  "Access data found inside Safexpress's website script belongs to Safexpress and is not used.")
H2("Important functions")
M("status_code (adapters/india.py)",
  "Four of the couriers describe a status in a sentence. The Engine maps raw statuses one by one, which sentences would make impossible.",
  "Recognized wording becomes one of seven codes (booked, picked-up, in-transit, out-for-delivery, delivered, undelivered, returned). Unrecognized wording is passed on unchanged and appears in the list of unmapped statuses.")
M("local_time (adapters/india.py)",
  "These couriers give times as Indian local time without saying so, in several notations.",
  "It tries ISO first, then the day-first notations, takes a time without an offset as IST and returns UTC. An unreadable date is a PARSE_ERROR that does not quote the value.")
M("history_events (adapters/tables.py)",
  "A result page whose layout is unknown must still be read safely.",
  "It finds the table whose header names a date and a status column and turns its rows into events; a 'no record found' page means not found; any other page is SCHEMA_DRIFT.")
M("parse_packages (adapters/delhivery/parser.py)",
  "Delhivery's answer nests scans inside shipments, and 'In Transit' means opposite things on the way out and on the way back.",
  "It picks the shipment with the requested waybill and reports each scan as direction:status, for example UD:In Transit or RT:In Transit.")

# ---------------------------------------------------------------- 15
H1("15. Phase 9: the AI repair service")
P("When an adapter can no longer read its courier's answers, or a courier has no adapter yet, an AI model writes the code. "
  "A separate program, the repair service, checks that code, tests it in a sandbox and opens a pull request for it on GitHub (S4); once a person merges it, other devices get it by themselves when make auto-update is left running there (every two minutes it pulls the commits of merged pull requests, checks them and redeploys), or by hand with git pull. "
  "Nobody reviews the code before it reaches main: that was chosen for this phase, and the automatic checks are the only gate. Full details are in docs/phase-9.md.")
H2("The path of a repair")
B("The adapter calls ctx.keep_evidence(response) on the courier's answer. If the lookup fails with PARSE_ERROR or SCHEMA_DRIFT, the worker sends that answer along with the failure.",
  "The Engine stores it. After three such lookups of one adapter version within 24 hours it opens a repair task.",
  "The repair service claims the task over the Engine's internal API, with its own token. It has no access to the database, RabbitMQ or Redis.",
  "It makes a fresh clone from GitHub, removes the tracking number, e-mail addresses and phone numbers from the answers, and hands the task to the agent, which works in steps (chapter 16).",
  "The guard checks the proposal against fixed rules before a file is written.",
  "The linter, the type checker and the adapter's tests run in a sandbox without network and without secrets. What is refused or fails goes back to the agent, until its steps run out.",
  "Only the files of the task are committed and pushed, to a branch of the task's own (never main, never forced), and a pull request is opened. The Engine records the commit and the pull request, or the reason for the failure.")
H2("What generated code may not do")
T(["Rule", "Detail"], [
  ["Files", "Only the adapter's own folder and its one test file. Not the SDK, another adapter, the Engine, CI or configuration."],
  ["Imports", "An exact list: os, re, typing, datetime, json, dataclasses, httpx, bs4, the SDK's public modules and the shared helpers."],
  ["Escape hatches", "No eval, exec, open, getattr, attributes starting with two underscores, file writing or starting programs."],
  ["Hosts", "Every address in the code must belong to the adapter's existing hosts, or to the hosts the operator named for a new provider. Endpoint addresses stay in the adapters."],
  ["Environment", "Only the adapter's own address, <KEY>_BASE_URL. A worker token or the session key cannot be read."],
  ["Shape", "Same key, higher version, keep_evidence still called, no fewer tests, and the recorded answers used as test fixtures."],
], [30, 136])
H2("New providers")
P("An operator runs admin request-adapter with a code, a name, the method (api or scrape), the hosts the adapter may contact, notes and, if available, an example answer. "
  "The model writes only the adapter and its tests. The queue and dead-letter queue, the database rows with the seven status mappings and the worker service are produced from templates, not by the model. "
  "A new provider that needs a login stays unusable until it is stored, like every other provider.")
H2("Important functions")
M("JobContext.keep_evidence (SDK, context.py) and Worker._execute",
  "A repair needs the exact answer the adapter failed on; logs and error texts do not contain it.",
  "keep_evidence remembers the answer (at most 100,000 characters). The worker attaches it to the result only when the failure is PARSE_ERROR or SCHEMA_DRIFT; every other outcome sends nothing extra.")
M("repairs::record_failure (Engine, services/repairs.rs)",
  "One odd shipment must not start a repair, and workers that still run the old version must not start a second one.",
  "It stores the answer once per execution, keeps the ten newest per adapter, and inserts a task only if three different lookups of that version failed within 24 hours and no task is open, published for that version, or failed in the last six hours.")
M("repairs::claim and repairs::finish (Engine)",
  "Two repair services, or one that crashed, must not both work on a task or leave it stuck.",
  "claim marks the oldest waiting task as running under a row lock that skips locked rows, and hands out a task again if its claim is older than two hours. finish accepts an outcome only for a running task.")
M("require_repair_token (Engine, api/internal.rs)",
  "The repair service must reach its two routes and nothing else, and a worker token must not open them.",
  "It compares the presented token with ENGINE_REPAIR_TOKEN in constant time. With no token configured, or one shorter than 32 characters, everybody is refused.")
M("check_proposal and check_python (repair service, guard.py)",
  "The model's answer is untrusted; a courier's page it was shown may contain text written to mislead it.",
  "The files are parsed, not run. Every import, name, attribute and text constant is compared with the rules above; then the proposal as a whole is checked for key, version, evidence call, test count and fixtures.")
M("Bubblewrap.run (repair service, sandbox.py)",
  "Rules on code can be circumvented; running generated tests must be harmless even then.",
  "It starts the command in new namespaces with no network, an empty environment and a file system that holds only system libraries, the Python environment and the clone (read-only while tests run). Without bubblewrap the service refuses to start.")
M("scaffold (repair service, scaffold.py)",
  "A provider needs queues, database rows and a worker service; none of that may be left to a model.",
  "It validates the request again and inserts template blocks into the topology and Compose files and writes the next numbered migration. An existing adapter is never overwritten.")
M("Workspace.commit and Workspace.push(branch) (repair service, workspace.py)",
  "Only the task's files may be published, and the GitHub token must not leak.",
  "commit fails if any other file changed. The token reaches Git only through its environment for clone and push; hooks are switched off; push goes only to a new branch of the task's own: never the base branch, never forced, so an existing branch is never replaced.")
H2("What can still go wrong")
B("The tests are written by the same model as the code. An adapter can pass them and still read a courier's page wrongly.",
  "The guard is not a proof: code could assemble an address from pieces at run time. Once on main, an adapter has what a worker has. Setting AI_REPAIR_PUSH_BRANCH to another branch restores a human review.",
  "The unreadable answers are sent to OpenRouter and committed as test fixtures. Names and street addresses are not recognized by the scrubber.",
  "Other devices must pull and rebuild: a repaired adapter needs its worker restarted, a new provider also needs the Engine rebuilt (migrations and queues are compiled into it).")

# ---------------------------------------------------------------- 16
H1("16. Phase 10: the agent")
P("In Phase 9 the model was asked once and answered with whole files; it never saw the courier's website. That way has been removed. "
  "From Phase 10 the model is used only inside an agent: in steps, with a browser, an HTTP client and the adapter's files, and it runs the checks itself until they pass. "
  "What it produces is the same as before: a fixed adapter that speaks plain HTTP. The browser and the model are used while an adapter is written or repaired, never while consignments are tracked. Full details are in docs/phase-10.md.")
H2("Independent of the model")
B("In every step the model answers with one JSON object naming one action, for example open_page with an address. The service does it and sends the result back.",
  "No supplier's tool-calling feature is used, so any chat model from any supplier can drive the agent. Model and supplier are settings.",
  "Replies wrapped in sentences are understood, a file may follow in a fenced block, an unusable reply costs one step, and old results are shortened so a small context is enough.")
H2("The actions")
T(["Action", "What it does"], [
  ["open_page, click, type, select", "Drive the browser on an approved address"],
  ["look, page_html", "Describe the page: text, forms with every field, links, and the requests the browser made with what was sent"],
  ["http", "One GET or POST without the browser"],
  ["save_fixture", "Keep the page or the last answer as a test fixture, with the consignment number, e-mail addresses and phone numbers removed"],
  ["list_files, read_file, write_file", "The adapter's files; writing only the adapter's own"],
  ["run_checks, finish", "Code rules, ruff, mypy and tests in the sandbox; the work is accepted only when they pass"],
], [50, 116])
H2("What the agent cannot do")
B("Reach anything but the adapter's approved hosts. A local or private address needs the exact port the adapter names, so the demo site being approved does not open the Engine, the database or the broker.",
  "Make more than a fixed number of requests per task, or two requests to a courier within a second.",
  "Write anything but one adapter's files in a throwaway clone.",
  "See a secret: the browser starts with an empty environment, the HTTP client sends no credentials.",
  "Publish by saying it is done: the guard and the sandboxed checks decide, as in Phase 9.",
  "It is told never to solve or bypass a CAPTCHA or one-time code, and to write the adapter so that a person is asked.")
P("In agent mode, requesting an adapter or a repair makes the agent open the courier's website and look up a consignment at most twice. Do this only for sites you may access this way.")

H2("Staff answer the challenges (replaced in Phase 11)")
P("In Phase 10 every user saw and answered every open challenge. Since Phase 11 only admins do; see chapter 17.")
H2("A courier is paused while its adapter is repaired")
B("While a repair task is waiting or being worked on, a new tracking request is accepted but no lookup is started; the Engine looks again every five minutes and starts it when the repair has ended.",
  "A manual refresh is answered with 409 provider_under_repair, and automatic polls are postponed.",
  "The pause ends when the task is published or has failed, and at the latest after six hours.")
H2("The agent in a container")
P("make up-ai starts the repair service as a container with the browser and the checking tools. It receives only its own settings, runs as an unprivileged user without capabilities, and needs Docker's system-call filter switched off for its sandboxes. The image has not been built or run yet.")

# ---------------------------------------------------------------- 17
H1("17. Phase 11: organizations, roles, test data, Claude")
P("The system runs on one server for many organizations. Full details and step-by-step tests are in docs/phase-11.md.")
H2("Two roles")
T(["", "Organization user", "Admin"], [
  ["Belongs to", "exactly one organization", "the platform operator; no organization"],
  ["Tracking requests", "only their own", "only their own (usually none)"],
  ["One-time codes, CAPTCHAs", "never: 403 admins_only", "all organizations' in one queue, oldest first; answers them"],
  ["Command line", "no", "the operator"]], [40, 60, 66])
B("The same number with the same courier, tracked by two organizations, is one shipment and one lookup; each sees only its own request.",
  "A disabled organization's API keys stop working at once. The database refuses an organization user without an organization and an admin with one.",
  "Users that existed before were moved into \"Default organization\"; nobody is an admin until named with admin set-role.",
  "Commands: create-organization, create-user --organization NAME | --admin, set-role, list-users. set-staff is gone.")
H2("Testing with data put straight into the database")
P("Organizations, users, shipments and tracking requests may be inserted by hand; infrastructure/test-data.sql is an example (two organizations, five users, three shipments, one shared). "
  "API keys, jobs, outbox messages, credentials and answers may not: keys are stored only as hashes, jobs and their messages are written together by the Engine, secrets are encrypted. "
  "make seed-test-data loads the file and prints one key per user; a lookup is then started with POST /v1/tracking-requests/{id}/refresh. An Engine test loads the same file on every run.")
H2("Claude as the agent's model")
T(["AI_REPAIR_MODEL_SUPPLIER", "Signs in with", "For"], [
  ["openrouter (default)", "OPENROUTER_API_KEY", "free models while developing"],
  ["claude-code", "CLAUDE_CODE_OAUTH_TOKEN from claude setup-token (a Claude subscription)", "your laptop"],
  ["anthropic", "ANTHROPIC_API_KEY", "the server used by many organizations"]], [40, 80, 46])
P("A subscription's sign-in may not power a product offered to others unless Anthropic has approved it, so the server uses an API key. "
  "With claude-code, Claude Code runs only as a model: no tools, no MCP servers, no settings or project files, a minimal environment holding only the token.")
H2("Important functions")
M("db/api_keys.rs: find_usable_by_prefix", "Every request must know who is calling, in which role and for which organization, and a disabled organization must be shut out.",
  "One query joins the key, its user and the user's organization; it returns the role and organization only if the key is not revoked, the user is active and the organization (if any) is active.")
M("api/interventions.rs: require_admin", "Only admins may see or answer one-time codes and CAPTCHAs.",
  "Every challenge endpoint checks the caller's role first and answers 403 admins_only otherwise. The SQL behind it checks the admin role again, so a mistake in one place does not open the queue.")
M("cli.rs: create-organization / create-user / set-role", "Organizations and roles are managed by the operator.",
  "An organization name is unique regardless of case; creating it again keeps the existing one. A user is created either with --organization (which must exist) or with --admin; the database constraint keeps role and organization consistent.")
M("llm.py: ClaudeCodeModel.complete", "Claude through a setup token is reached only through the Claude Code program.",
  "Runs claude --print with tools off, the system prompt as an argument and the conversation on stdin, in a new empty directory used as home and configuration; reads the JSON result and tells a rate limit (try again) from a refused token (stop). Both Claude suppliers use Claude Opus 5.5 (claude-opus-5-5) at medium effort unless AI_REPAIR_CLAUDE_MODEL or AI_REPAIR_CLAUDE_EFFORT say otherwise.")
M("llm.py: AnthropicModel.complete", "On the server Claude is reached with an API key through Anthropic's official SDK.",
  "Streams the answer with adaptive thinking and the configured effort; a refusal or a cut-off answer is never taken as an answer; the SDK waits out rate limits and retries.")
M("migration 0019_remove_skyking.sql", "SkyKing was to be removed from the system.",
  "Deletes its provider, adapter, mappings, tokens and open repair tasks; a database that already holds SkyKing shipments keeps the rows switched off instead, so no history is lost.")

# ---------------------------------------------------------------- 18
H1("18. Phase 12: couriers without an adapter; the AI builds it by itself")
P("An organization's admin or a platform admin adds a courier (until bug fixes 4c1: anyone signed in); the Engine asks the AI for its adapter without any admin step; requests wait and start by themselves when the adapter is live. Full details and the step-by-step test are in docs/phase-12.md.")
H2("The flow")
C("""
user/admin --POST /v1/providers--> provider "building" (+ login, encrypted)
        Engine scheduler: a building courier without a task --> new_provider task
user --POST /v1/tracking-requests--> accepted, waits (provider_status: building)
AI repair service: claims the task, fetches the login (only while running, audited),
        the agent logs in with {{login.email}} / {{login.password}}, checks, opens a pull request
automatic update: pull, check, make deploy (migrate, worker token, start the worker)
provider "live" --> the waiting lookups start; the worker logs in with the stored login
""")
T(["Status", "New request", "Refresh"], [
  ["building", "201, waits", "409 adapter_being_built"],
  ["live", "as always", "as always"],
  ["failed (3 tries)", "409 adapter_build_failed", "409 adapter_build_failed; admin retry-provider"]], [40, 60, 66])
H2("The login and the AI")
B("The repair service gets the login only for a task that is running; every hand-out is audited without the value.",
  "The agent writes placeholders such as {{login.password}}; they are filled only when a request is sent. Every value (also URL-encoded, HTML- or JSON-escaped) is replaced by its placeholder in everything the model reads back and in fixtures.",
  "An Authorization or API-key header is sent only when made from the login's placeholders, never with a key found on a page.",
  "The login never enters the sandbox, Git, the task, the logs or the model. One-time codes and CAPTCHAs are still answered only by an admin.")
H2("Per-organization logins")
P("An organization may store its own login for a courier. Its users' lookups use it and are shared only inside the organization (access_scope org:<id>); everyone else uses the platform's login. The worker always gets the login of the job's shipment.")
H2("More automatic repairs, automatic deploy")
B("Besides unreadable answers, a repair opens when current shipments found before (not finished, news in the last 30 days) are now NOT_FOUND; three different shipments in 24 hours, at most three repairs per adapter a day.",
  "Never sent to the AI: a refused login (the login is marked refused, lookups with it stop with 409 login_refused until a new login is stored; a build waits for a new login without spending its tries), a wrong one-time code or CAPTCHA (asked again), a rate limit, a block, a maintenance page.",
  "make auto-update now runs make deploy: make up (migrations), make worker-tokens (a token per new worker, in infrastructure/worker-tokens/, never printed or committed), and every courier's worker.",
  "The adapter's migration keeps a courier that was added at run time (and its login) and only adds the adapter, setting the method the adapter uses; on a fresh database it creates the row.")
H2("Important functions")
M("services/onboarding.rs: add_courier", "Anyone signed in must be able to add a courier, safely (since bug fixes 4c1: an organization's admin or a platform admin).",
  "Checks name, tracking address (its host becomes the only approved host; IP addresses and internal names are refused), extra hosts, notes and the method if one is given (usually not: the AI finds out); derives the code; limits an organization to five a day (serialized with a row lock); inserts the courier in building with who added it; stores the login encrypted for the organization; asks for the adapter at once.")
M("services/onboarding.rs: open_build_tasks", "No admin should be needed to start building an adapter, also for rows put straight into the database.",
  "Runs on every pass of the polling scheduler: marks couriers with an adapter live; for each building courier without an open task opens a new_provider task (the unique index on open tasks keeps two Engines from opening two); after a failed try it waits 10 minutes; after three it marks the courier failed with the last reason.")
M("services/dispatch.rs: subscribe_waiting, polling.rs: defer_for_build", "Requests for a courier being built must be accepted and start by themselves later.",
  "The request is stored with its shipment but no job; the shipment is looked at again every 60 seconds; once the adapter exists the scheduler creates the job as for any poll.")
M("db/providers.rs: scope_for, scoped", "An organization's own login must be used for its lookups only.",
  "A lookup by a user whose organization has its own login gets the shipment scope org:<id>; at every dispatch (new request, refresh, poll, retry, resume) the target's credential is set from the shipment's scope, so another organization's login is never used.")
M("services/credentials.rs: login_for_repair", "The agent works better when it can log in, but must never see the login.",
  "Hands the login to the repair service only for a running task, prefers the platform's login, then the adding organization's; writes an audit row; the HTTP answer is not cached.")
M("agent/tools.py: Toolbox.hide, _fill", "The values must reach the website but never the model or Git.",
  "_fill replaces {{login.<field>}} in URLs, headers, form and JSON values and typed text; hide replaces each value, in five spellings, longest first, in every result, refusal and error, and in fixtures before they are written.")
M("ai_repair/trial.py: Trial.run", "Passing tests on saved pages does not prove an adapter works against the courier today.",
  "Before publishing, the adapter as written looks up real numbers once (shipments it read before for a repair, the ones users wait for and the agent's own for a new adapter) from inside the sandbox; its requests come out as messages, only approved addresses are reached, the login is filled in outside and cookies stay outside. A crash, an unreadable answer or not found for a shipment read before sends the work back to the agent; an unreachable courier is only noted.")
M("services/repairs.rs: record_failure", "A site that no longer finds current shipments is also a broken adapter; a wrong password is not.",
  "Records NOT_FOUND only for unfinished shipments that have events and news in the last 30 days; counts different shipments, not jobs; opens at most three repairs per adapter in 24 hours.")
M("services/credentials.rs: mark_refused", "Trying a wrong password again and again does not help and can lock the courier account.",
  "On AUTH_INVALID marks the login the lookup used (the one in use for its scope that existed when the attempt was sent) refused and audits it; blocked_reason then stops lookups and polls with it; set_credential_for replaces it and restarts a build that waited for it.")

# ---------------------------------------------------------------- 19
H2("Phase 13: only what the users have")
P("Whoever adds a courier gives its name, an address and the login or API key the courier or their organization gave them. They no longer say whether it has an API or a website, and no permission is asked or recorded. The AI finds out how the courier is tracked and says so when it finishes; the migration that comes with its adapter records the method. Details: docs/phase-13.md.")
M("tools.py: _do_finish (method)", "Nobody has to know whether a courier has an API or a website.",
  "For a new courier, finish must name what the adapter does, api or scrape; otherwise the work is sent back before any check runs. scaffold.write_migration then writes the provider's migration with that method, and the courier becomes live with it.")
H2("Review_1, part 1: a courier's name is enough")
P("A courier can be added by its name alone. Its official site is searched for, a platform admin approves it, and only then is its adapter built, fenced to the approved host. An organization's admin who asks for a courier nobody has added starts it this way; a plain user's request for an unknown courier still answers 404. Details: docs/review1-phase1.md.")
M("ai_repair/discover.py: Finder.find", "Nobody should have to look up a courier's tracking address, but what the search finds must not steer anything.",
  "Wikidata first (no key): the official website of an item named like the courier and described as a courier or logistics company. Otherwise two Tavily searches, keeping only https sites whose domain carries the name, without aggregators, tracking portals (also <name>tracking.com), social networks, punycode look-alikes and rejected hosts; the best three fetched through the agent's fence, redirects only over https within the same domain. No model reads any of it.")
M("services/discovery.rs: found", "The service read untrusted text; only a safe address may be kept.",
  "Ends the discover task (done, never published) for the claim that holds it, keeps only a public https address that no admin rejected and evidence of at most 16 KiB, sets the courier waiting, and raises the alert domain_waiting with the host only.")
M("services/discovery.rs: approve, reject", "The approved host becomes the fence of the AI and the adapter, so a person decides once.",
  "Platform admins only (API and CLI), audited. Approve sets the tracking address and the one host and opens the build; reject remembers the host, never proposes it again and searches anew; three rejections fail the courier.")
M("api/tracking_requests.rs: add_unknown_courier", "A lookup for a courier the system does not know yet should start it, but a typo must not start a build.",
  "Only an organization's admin or a platform admin; the courier is added by provider_name and the request waits like any for a courier being built, within the five-a-day limit. Plain users get 404.")
H2("Review_1, part 2: people in the loop")
P("A courier can ask for a login, a fresh login or a session besides a code or a CAPTCHA, and the answer is a JSON object of the values asked for. The organization whose login it is answers its own challenges (its admins and the user whose lookup it is); a webhook tells someone when one waits; a login is reused across lookups; and the AI building an adapter can stop and ask a person. Details: docs/review1-phase2.md.")
M("services/answers.rs: check_fields, check_answer", "A person's answer must reach the courier only if it can be right, and what is asked must stay small and plain.",
  "Fields: 1 to 8, plain unique names, short labels, lengths up to 4096. Answers: only those keys, text values, the needed ones present, none too long or with control characters, 16 KiB in all.")
M("services/interventions.rs: visible_to_caller, submit", "An organization must answer challenges on its own login, and nobody else's.",
  "One SQL rule decides for list, view and answer: platform admins all; an organization's admins and the requester those on the organization's login. Anything else is as unknown as a missing challenge. The answer is sealed with the master key and audited without its value.")
M("services/interventions.rs: ask, build_answer", "The AI may need a code or a login while it explores, but must never see it.",
  "Only a running build under its claim may ask, three times, for 15 minutes each; the answer is handed out once and deleted. The agent writes placeholders that are filled in when a request is sent.")
M("services/webhooks.rs: deliver_due, HttpSender", "Someone must learn that a challenge waits, without the Engine becoming a way into the network.",
  "Identifiers only, signed with HMAC-SHA256 over timestamp and body. The address is resolved and every result must be public; the connection is pinned to it, with no redirects and a 10-second limit. Six tries while the challenge waits.")
M("courier_adapter_sdk/saved_logins.py: SavedLogin", "Signing in on every lookup is slow and can trigger codes; one organization's session must never serve another.",
  "Encrypted in Redis under an HMAC of the login's reference and values; a typed login is never kept. An expired saved login is forgotten and the lookup tried once more; then a relogin is asked if the adapter allows it.")
H2("Review_1, part 3: reliable repair, limits, richer results, browser adapters")
P("A repair is done only when its fix is seen working; every failure counts towards an adapter's health; the AI's tokens are capped per day; a lookup brings the ETA, origin, destination and weight; the AI proposes what unmapped status wordings mean and an admin decides; an adapter can read its courier in a fenced browser. Details: docs/review1-phase3.md.")
M("services/verification.rs: send_canaries, verify", "A merged pull request is not a working adapter: the pause used to lift on a timer.",
  "The courier stays paused after the merge; every 10 minutes one shipment is looked up, another one when the last said nothing. The first telling result of a version first seen after the merge decides: a success passes (the pause lifts, failed lookups run again), a parse or drift failure fails (a person is told); not found, blocked or down decide nothing. Six hours without a new version: timed out, a person is told.")
M("services/health.rs: check_health, flag_unclaimed_tasks", "Breaks that open no repair, and work nobody picks up, went unseen.",
  "The newest version of each adapter below 50 % success over at least 10 runs in 24 hours (the Engine's clock) raises adapter_degraded; a task waiting 24 hours raises needs_person. Each at most once a day.")
M("services/spend.rs: mark_held, record_usage", "A model can spend money without end; one organization's builds must not use everyone's tokens.",
  "The service reports each task's tokens with its claim. A task is handed out only while the platform's and, for a build, its organization's 24-hour tokens are under the caps, with what is left as its budget; a waiting task says why and a person is told once a day.")
M("ai_repair/llm.py: Metered", "The cap must stop a task in the middle, not only before it starts.",
  "Wraps the model for one task, counts the tokens of each answer as the supplier reports them, and refuses the next question once the budget is spent; the task fails with that reason and its usage is reported first.")
M("services/events.rs: store_details", "Users want the ETA, origin, destination and weight, never the recipient.",
  "Kept on the shipment from a successful result: a field left out keeps the earlier value, an ETA over a year away is dropped, places keep only their five text fields.")
M("services/mapping_proposals.rs: wanted, propose, accept", "Unmapped wordings stay UNKNOWN until someone maps them; the AI may help but must not decide.",
  "Batches of 20 unmapped wordings nobody decided on, never the events' descriptions (they name recipients); the model's answers are only proposals, checked against the batch and the seven statuses, its reason kept only if safe to show. A platform admin accepts (mapped as 'ai', events updated in one transaction; a hand-made mapping wins) or rejects (never proposed again).")
M("courier_adapter_sdk/browser.py: Relay, Page, ContainedBrowser", "Some couriers build their page with scripts; a browser must not become a way around the fence.",
  "Chromium runs inside bubblewrap with no network at all, the seccomp filter, an empty environment and its own /proc. The worker sends every request of a page with the adapter's fenced transport and follows redirects itself, each hop checked. Adapters get a narrow Page (text in, text out), never Playwright's objects. A fresh context per lookup; its own worker image; tried live by the AI with every page request answered outside the sandbox.")
H2("S1: no AI code runs on the deploy host outside the sandbox")
P("The first review found that the automatic update ran the adapter tests, which the AI writes, directly on the deploy host, and deployed anything in an AI commit as long as those tests passed. The update now goes fetch, gate, merge, sandboxed checks, deploy. Details: docs/safety.md.")
M("deploy_gate.py: gate, check_commit", "An AI commit must not be able to change the Makefile, Compose settings, migrations or anything else outside its adapter.",
  "Before anything is pulled, every commit by the AI repair service (its author email or a Repair-Task line) may change one adapter's modules, tests and fixtures, as plain files, with one parent. A new courier may also add its queues, worker service and one migration, and only exactly as the templates of the commit before write them. If a commit is refused, nothing is pulled until a person runs auto-update.sh --approve.")
M("deploy_gate.py: check (make check-update)", "Tests the AI wrote must not be able to read .env, worker tokens or the database.",
  "Exports the tracked files with git archive and runs ruff, mypy and pytest in bubblewrap: no network, an empty environment, no .git, the adapters' environment mounted read-only. Without bubblewrap it fails, and nothing is deployed. A skipped test counts as a failure.")
M("deploy_gate.py: host_tests; guard.PROTECTED", "The SDK's broker and Redis tests, and the contained-browser test, need the network, .env or a browser, so they cannot run in the sandbox, but must not be skipped either.",
  "They run on the host after make up-deps. They import nothing the AI may change; the dummy adapter they start is protected (the service refuses such a task and the gate refuses such a commit). A skipped test (no RabbitMQ or Redis) fails the check.")
H2("S2: the guard, the agent's network and the sandbox hold")
P("The review showed five holes: the guard could be talked around through modules (typing.sys) and through addresses put together at run time; the browser did not check redirect hops; a name could resolve to a public address when checked and to this machine when connected to; a login over 60 characters reached the model; the sandbox had no limits. Each was shown to work, then closed. Details: docs/safety.md.")
M("guard.py: _check_module_use", "An allowed module must not be a door to the forbidden ones, and an adapter must not send requests around the worker's fence.",
  "Of an imported module only public names that are not modules themselves; nothing that evaluates text; nothing assigned to a module or what it holds; no import *. An adapter makes no client of its own (httpx.AsyncClient(), httpx.get, new_client, type(client)()); naming a class in an annotation is fine.")
M("courier_adapter_sdk/fence.py: Fence, apply", "An address assembled at run time cannot be caught by reading the code.",
  "run() installs a fence: every client ctx.http() makes reaches only the hosts written in the adapter's files and the one the operator set in <KEY>_BASE_URL. Names are resolved when connecting and must lead to public addresses (an operator's host may be private). proxy, mounts and uds are refused; a transport the adapter brings is checked too.")
M("agent/net.py: Net.connect_address, checked_transport, FenceProxy", "A name that turns private after it was checked (DNS rebinding), and redirect hops the browser follows unseen.",
  "Resolves once when connecting, refuses if any address is inside unless it is the exact approved local origin, and connects to that address. The agent's HTTP client and the trial use it; the browser sends every connection, redirect hops and WebSockets included, through a local proxy that applies it.")
M("agent/tools.py: Toolbox.hide; sandbox.py: limits", "A login cut by a shortened line slipped past hiding; the sandbox had no limits.",
  "hide also replaces every piece of a login of 6 characters or more, and password fields show only (filled in). The sandbox runs under prlimit (4 GiB memory, 256 MiB files, 1,024 open files, no core dumps, at most 1,024 more processes) with fixed-size /tmp, /home and /run.")
H2("S2b: a kernel filter for what runs untrusted, a profile for the AI container")
P("The AI container ran with Docker's seccomp filter switched off. Looking closer: Chromium's own sandbox was never on (Playwright passes --no-sandbox, and the sandbox cannot start here); the service's tokens in /proc/1/environ were readable by any process of its user; and without an init, orphaned processes piled up as zombies. Details: docs/safety.md.")
M("ai_repair/seccomp.py: program", "Untrusted code needs only a small part of the kernel; exploits usually start in the rest.",
  "A classic BPF program, no library: refuses ptrace, keyrings, BPF, userfaultfd, perf_event_open, io_uring, new namespaces and mounts, modules, kexec and administration with EPERM; clone3 with ENOSYS so that the C library uses clone, which is checked for namespace flags; kills calls of another architecture. bwrap --seccomp applies it to the sandbox.")
M("agent/browser.py: contained_chromium", "Pages of courier websites were rendered with no filter at all.",
  "Starts the headless Chromium inside bubblewrap: the same filter, a read-only file system except /tmp and /dev, the home folder hidden, a PID namespace and /proc of its own. The network is shared, so the proxy still checks every connection.")
M("sandbox.py: keep_to_itself; seccomp/ai-repair.json", "The service's tokens must not be readable by other processes of its user; the container must not run without a filter.",
  "The service makes itself non-dumpable at start. The container uses Docker's default profile plus only clone with namespace flags, unshare, mount, umount2 and pivot_root; systempaths=unconfined so bubblewrap can give a private /proc; init: true reaps orphans; 6 GB and 1,024 processes at most.")
H2("S3: one RabbitMQ account per worker")
P("All workers shared one RabbitMQ account and the Engine never checked who sent a result, so any worker could read every courier's jobs (tracking numbers) and report a forged result, such as DELIVERED, for any shipment. Details: docs/safety.md.")
M("infrastructure/worker-accounts.sh", "Each worker must reach only its own courier's work.",
  "Gives every adapter-<key> service in the Compose file the account adapter-<key> with a random password kept only in infrastructure/worker-accounts/<key>.env (mode 600, not in Git), passed to RabbitMQ on standard input. Rights: read only adapter.<key>.jobs/resume/control, write only courier.events with the three worker event routing keys, create nothing. Removes the old shared account and accounts of removed workers. make up, up-ai, deploy and check-update run it.")
M("SDK AmqpPublisher (user_id); Engine Sender and sender_may_report", "A worker could otherwise still report on another courier's job through courier.events.",
  "The worker stamps each event with its account as user_id; RabbitMQ refuses a user_id that is not the connection's own. The Engine maps user_id to an adapter and, before the inbox, rejects an event whose adapter_key is not the sender's or whose job does not belong to the sender's provider. An event naming no known account is parked in the dead-letter queue.")
M("messaging/broker.rs: watch_parked; /readyz events_parked", "Events the Engine refuses are parked in engine.events.dlq, which nothing consumes; a refused worker must not go unnoticed.",
  "Counts the queues marked consumer: none every minute, logs a warning when the number grows, and reports it in /readyz. The test suites also put their start time in their queue prefix and delete stale topologies of killed runs (older than an hour, unused).")
H2("Bug fixes from the first review (B1 to B5)")
P("Five bugs the review found, each fixed and tested. Details: docs/safety.md.")
M("adapters/india.py: status_code", "B1: \"Not delivered\" or \"Delivery attempted\" became DELIVERED, the worst wrong answer the system can give.",
  "\"Yet to be delivered\" reads as on its way; failed, attempted and refused deliveries read as undelivered; any other negated text is passed on unmapped for a person to map, instead of being guessed.")
M("courier_adapter_sdk/worker.py: _run", "B2: an answer that broke the message contract was never acknowledged, so it held a worker's slot and the job never finished.",
  "The job is reported as a non-retryable INTERNAL failure naming the fields (never their values) and its session deleted; any other unexpected error sends the message to the dead-letter queue. Either way the slot is freed.")
M("services/onboarding.rs: open_build_tasks", "B3: an adapter that was published but never deployed kept its courier 'building' for good.",
  "First fixed with a 6-hour limit; S4 (below) replaced it: a courier now waits for the review of its pull request as long as it takes, and a pull request closed without merging marks it failed.")
M("infrastructure/check-migrations.sh; cli.rs: explain_migration_error", "B4: released migrations were rewritten, so older databases can no longer be migrated.",
  "CI and make check-migrations refuse any change to a released migration and new ones that are not numbered after the last. The Engine explains a checksum mismatch and how to repair it.")
M("infrastructure/worker-accounts.sh (Redis)", "B5: all workers used Redis with full rights and one shared session key, so any worker could read every courier's login sessions.",
  "Each worker gets a Redis account limited to its own keys and the few commands the SDK uses, and a session key of its own, in its worker-accounts file; Redis holds only hashes and now runs as its own user. verify-deps checks every worker is refused another courier's key.")
H2("S4: the AI proposes, a person merges, this machine pulls only what was merged")
P("The AI service pushed straight to main, and the automatic update deployed whatever passed the gate and the sandboxed checks. The model reads untrusted courier pages, so a page written to steer it (prompt injection) could make it write code that keeps every rule and still does harm, with no person looking. Now a person reviews every change before this machine takes it. Details: docs/safety.md.")
M("service.py: _propose; github.py: GitHub.open_pull_request", "AI-written code must not reach main without a person's review.",
  "The commit goes to a branch of its own, ai-repair/<task>-<time>; push refuses the base branch and is never forced. The pull request says a model wrote it after reading untrusted pages; the model's summary is shown in a code block, so it cannot mention (notify) anyone or load images.")
M("__main__.py: report_closed_pull_requests; repairs::not_merged", "A pull request a person closes must not leave its courier waiting for good.",
  "Every 5 minutes the service lists its closed, unmerged pull requests and tells the Engine (repair token only). The task becomes failed, a courier being built from it becomes failed (admin retry-provider starts again), and the pause before another repair counts from the close. While a pull request is open, a courier waits without a time limit (the 6-hour limit of B3 was removed).")
M("deploy_gate.py: not_merged; auto-update.sh", "This machine must not pull a commit nobody merged, even if the token could push to main.",
  "Before pulling, every new commit on main must belong to a pull request merged into main, and not by the AI's own account (AUTO_UPDATE_AI_LOGIN, required; same-as-owner when the AI uses the owner's account). A direct push waits for auto-update.sh --approve; if GitHub cannot be asked, the update tries again later. The gate and the sandboxed checks still follow. On GitHub the owner must also require pull requests on main and give the AI's token only Contents and Pull requests rights.")
H2("Bug fixes 2: the open findings of the first review")
P("Twelve findings of the first review were checked again after S4; these changes close them. Details, tests and limits: docs/safety.md.")
M("courier_adapter_sdk/credentials.py: CredentialDenied", "1: our own errors (a rejected worker token, a worker not set up) were reported as AUTH_INVALID, which makes the Engine mark the user's login refused and stop every lookup with it.",
  "They are INTERNAL now. Only an adapter's AuthInvalid, the courier saying no, is AUTH_INVALID.")
M("retry_scheduler.rs: open_one; interventions.rs: submit", "2: a retry or a resumed lookup signed in again with a login the courier had refused meanwhile, or ran for a courier switched off.",
  "They get the checks of a new lookup: closed as FAILED (no sign-in), held while the adapter is under repair, and an answer that cannot continue is refused with 409.")
M("db/providers.rs: under_repair; repairs::merged; onboarding.rs", "3 and 4: the repair pause ended when the pull request was opened, and a courier whose adapter was merged but never deployed waited for ever.",
  "Lookups stay held while the AI's pull request waits for review (no time limit) and until 15 minutes after its merge. The service reports merges; a new courier not deployed 6 hours after the merge is marked failed with a hint, and goes live if the adapter arrives later.")
M("tracking_event_key (migration 0033); adapters/tables.py; adapters/india.py", "5: two scans at the same time were stored as one, same-day scans of newest-first pages came out reversed, and 'RTO initiated' counted as RETURNED, which is final.",
  "Events are told apart by status, time, description and place. Newest-first pages are reversed before sorting; the table with the most dated rows is the history. RETURNED only for a return that ended; anything else about a return is left for a person to map.")
M("context.py: MAX_EVIDENCE_BYTES; worker.py: _publish_result", "6: evidence was cut by characters and an oversized SUCCESS lost its events.",
  "Evidence is cut by its encoded size; an oversized result drops the page and keeps its events, and fails only if the events alone are too large.")
M("worker.py: AmqpPublisher, AnswerAlreadyUsed", "7: one failed publish tore down every running job, a resume could submit a one-time code twice, and a closed consume channel went unnoticed.",
  "A publish is retried on a fresh channel and, if refused again, only that job is rejected. An answer is marked used before the courier gets it, so a later copy asks for a new code instead. A closed consume channel reconnects.")
M("retry and polling schedulers; messaging/relay.rs", "8: one bad job undid a whole batch, two schedulers could deadlock, and an unroutable message held the relay for ever.",
  "Each job runs in its own savepoint; provider rows are locked in one order; the relay claims rows with a lease, carries on past an unroutable message and parks it after 5 tries (outbox_parked in /readyz).")
M("repairs::claim (claim_token, MAX_CLAIMS); __main__.py", "9: a repair could run twice and a late result of an old claim was accepted.",
  "Results and logins need the current claim's token; a task is handed out at most 3 times; the service retries its report and, when claimed again, reports its existing pull request instead of redoing the work.")
M("credentials::login_for_repair", "10: the AI could be given any organization's login for a courier.",
  "Only the platform's login, the adding organization's (new courier) or that of an organization whose lookups failed (repair).")
M("worker.py (NOT_FOUND); demolocker and demosite parsers", "11: an adapter that misread a changed page as 'not found' or 'try later' was never repaired.",
  "NOT_FOUND carries its page; error words count only in a page's message area, 'not found' only in its result area, and an unexpected 400 is schema drift with the page.")
M("deploy_gate.py: ai_login_problem", "12: without AUTO_UPDATE_AI_LOGIN a merge by the AI counted as a person's.",
  "The gate refuses to pull until it is set. The AI's token here is the owner's own account, so it is same-as-owner, with a warning on every run; main must require pull requests with 'Do not allow bypassing the above settings' on.")
H2("Bug fixes 3a: adapters and the worker SDK")
P("A review after Bug fixes 2 found problems the fixes had brought in themselves. Each change below was read by an independent reviewer before the commit; details and limits: docs/safety.md.")
M("adapters/india.py: status_code, _ENDED_RETURN", "'Return to origin initiated', 'Will be returned to shipper' or 'Returned to origin - OFD' came out RETURNED, and 'Will be delivered tomorrow' or 'Partially delivered' DELIVERED: both final, so lookups stopped while the parcel still moved.",
  "RETURNED only when the whole status is an ended return ('Returned to shipper', 'RTO delivered', 'Return to origin delivered'), with only dates and closing words after it; 'Returned to origin' alone stays with a person. DELIVERED is not read for a future, partial, mis-delivered or handed-over delivery. tests/test_status_phrases.py lists the wordings every change must pass.")
M("adapters/tables.py: history_events", "One row in a new date format hid the history behind a one-row summary, without an error.",
  "The history is the largest table about the shipment (charges, forecasts, holiday lists and notices are left out). If it, or a table as large, has a row that cannot be read, the page fails with schema drift or a parse error and gets repaired.")
M("demolocker parser; context.py; worker.py: AmqpPublisher", "A block page with styles, menu and footer was not recognized; some JSON answers could not be kept or sent; every failed publish left a channel open.",
  "A large inline style no longer hides a short block page (menus, footers and scripts still count, so a redesigned page is schema drift); comments are not text. Lone surrogates become '?', and JSON nested deeper than 200 levels is kept as text. Jobs that fail together share one new channel, and the old one is closed after the publish timeout.")
H2("Bug fixes 3b: which pull request is the AI's")
M("github.py: _ours, pull_request_of; repairs::merged and not_merged", "Anyone could open and close a pull request from their own copy of the repository with the AI's branch name, so that the Engine failed the AI's real proposal; and a merge could fall off the list the service looked at.",
  "A pull request counts only when its branch is in this repository. The Engine accepts a merged or closed report only for the task's own published commit (409 commit_mismatch, audited, otherwise). The service asks GitHub about each task's commit from the Engine's list of tasks awaiting review, so no merge is missed; a pull request closed without merging is found from the task's own branch. When GitHub fails, the round stops at once.")
M("deploy_gate.py: _github_for", "A stray space in AUTO_UPDATE_AI_LOGIN passed the check but matched no merge.", "The setting is trimmed once where it is read.")
H2("Bug fixes 3c: the Engine")
M("onboarding::open_build_tasks", "A courier built again after its merged adapter was not deployed in time failed again at once.", "The deploy check looks at the current build round's tasks only.")
M("retry_scheduler::may_continue", "An answer to a challenge resumed a lookup with no login left or while its adapter was being repaired.", "Retries and resumes share one check; a refused answer is not stored (409 lookup_cannot_continue).")
M("messaging::relay::relay_once", "A relay whose lease ran out could park a message another relay had sent, or release its claim; outage tries counted toward parking.", "Updates after a failure apply only while the relay's own claim holds; only unroutable tries count (migration 0034).")
M("polling::schedule_next_poll_unless_busy; ix_outbox_parked", "Closing a retry could deadlock with polling; /readyz read the whole outbox.", "The scheduler no longer waits for a locked shipment; a partial index serves the parked count.")
H2("Bug fixes 4a: the deploy chain")
M("auto-update.sh: --approve", "--approve took whatever GitHub had when it ran, so a commit that arrived after the review was deployed unchecked.", "It is --approve COMMIT with the commit the refusal printed; if the refusal, GitHub or the checkout changed since, nothing is approved and the next look shows everything again.")
M("deploy_gate.py: gate", "The gate loaded the templates of a commit nobody reviewed (pushed straight to main, or a refused AI commit), running its code on the host.", "The content check runs only when every commit came through a merged pull request, and stops at the first refused commit.")
M("deploy_gate.py: reviewed", "A squash-merged AI pull request under the owner's account lost the AI's markers and passed as a person's commit.", "A commit whose pull request came from an ai-repair/ branch is checked as the AI's.")
M("auto-update.sh; deployed-ok.sh", "Uncommitted files were built into images unchecked; a gate error became a permanent refusal; two runs could collide; a crash-looping worker counted as deployed.", "Nothing is pulled or deployed with local changes in what is built; only a refusal waits for a person; one run at a time; make deploy fails when a container does not stay up.")
H2("Bug fixes 4b1: what the AI's code may do")
M("guard.py: _attribute_refused, _NOT_INHERITED", "A generator's frame led to the builtins and to __import__, so AI code could start any program; a new test file inherited asyncio's subprocess functions; a comment satisfied the fixture rule.", "The interpreter's frame, generator, traceback and code attributes are refused, also in match patterns; only four double-underscore names; help() banned; dangerous modules are not inherited and asyncio's program and socket functions are banned; the fixture must be named in a string.")
M("guard.py: _check_private_use, _PRIVATE_OF_OTHERS", "x._name was never checked: typing's ForwardRef._evaluate ran any code, and ctx.http()._transport._fence opened the worker's fence.", "Private attributes only as self._name in a method, for names the file gives itself and never the SDK's, httpx's or typing's; self cannot be rebound; no str.format in adapters.")
M("guard.py: _MODULE_ATTRIBUTES, _BUILTIN_ATTRIBUTES, class patterns, comments", "Objects hold modules under public names (soup.css.api.cm.re.enum.bltns.eval ran code); case JobContext(_, ..., resolver) read a private field; an address in a comment widened the worker's fence.", "No attribute named like a standard module or a door-opening builtin; positional class patterns only for builtin types; every address in the whole text is checked.")
M("guard.py: module names stay put", "h = httpx; h.AsyncClient() made a client outside the fence; m = http; m.fence.Path read files.", "A module's name is used only as module.<name> or in an annotation; attributes are not named like packages or SDK modules; no module is imported from the adapter's own files.")
M("fence.apply; guard._COPYING_FIELDS", "A transport the adapter brought got only the host-name check; dataclasses.asdict(ctx) would copy the private _resolver.", "With a fence installed a brought transport is refused; asdict and astuple are refused in AI code.")
M("guard._ANNOTATION_PARTS", "Python runs annotations unless __future__ annotations is imported: x: httpx.AsyncClient().get(url) made a client outside the fence.", "An annotation names types only: no call, walrus, lambda or arithmetic in it.")
M("fence._ORIGIN; guard.hosts_in", "http://attacker@courier/ was the courier to the guard but 'attacker' to the fence, which then let run-time addresses to it through.", "The fence skips the user part as httpx does; the guard counts the hosts of both readings.")
M("guard.local_origins_in", "An approved local host was every port on it: a repair could add 127.0.0.1:16379 and the fence would open it.", "For addresses inside, host and port together must already be named, or be the new courier's own address.")
M("trial.py; deploy_gate.duplicate_migrations; check-migrations.sh", "An adapter that always said 'blocked' passed the trial; two new couriers could share a migration number.", "'Blocked' counts only if the courier really redirected, refused, failed or was slow for that same number (not the service's own refusals); the gate and CI refuse two migrations with one number.")
H2("Bug fixes 4b2: the AI service and its sandbox")
M("agent/tools.py: encodings, hide, untrusted", "A browser-encoded password (Chrome keeps * and writes ~ as %7E) reached the model in pieces; values under four characters were never hidden; a page could close its own untrusted block; one bad address ended the task.", "Every browser, JavaScript, PHP, Go and Python form, in any letter case and Unicode form, is found, overlaps too, before anything is replaced, so neither a value nor a placeholder can hide the other; short values as whole words; pages are hidden before the untrusted block is made; a request that cannot be sent is a failed request.")
M("trial.py: _forward", "Malformed headers or methods from the sandbox stopped the run with the program still alive, or counted as the courier's trouble.", "Refused as not reached: the adapter's fault. A TAB in a value is sent.")
M("engine.claim; service.pushed_task; _propose", "An unreadable claim crashed the service at every restart; a stop after the push reported the task failed and orphaned its pull request; a lost GitHub answer did the same.", "An unreadable claim is an outage; after a push the task stays claimed and the next claim finds the pull request; a pull request opened before a timeout is found by its branch.")
M("net, fence, guard: _leads_inside", "NAT64 (64:ff9b::7f00:1) and IPv4-compatible (::127.0.0.1) forms of inside addresses counted as public.", "Every IPv4-in-IPv6 form is judged by its IPv4 address.")
M("scaffold.py; browser.NO_UDP", "A NUL in a courier name broke the migration and invisible marks disguised names; WebRTC sent UDP around the fence proxy.", "Control, format and unassigned characters are refused in names; Chromium sends no UDP outside the proxy.")
M("sandbox.py: /dev, run, converse, _end", "/dev was a writable tmpfs with no limit; all output stayed in memory; a program that stopped reading blocked the service for ever; a failed answer left the program running.", "/dev read-only with a 16 MiB /dev/shm; the last MiB of output kept; answers written only when the program reads; every abnormal end kills the process group.")
H2("Security fixes 5a1: what a courier's adder and the AI can steer")
M("scaffold.valid_name; deploy_gate", "U+2028 in a courier's name is a line break to YAML: the name wrote a service of its own into the Compose file, and the gate's templates wrote the same.", "Names hold no line or paragraph separator and no space but ' ' (joiners allowed); the gate checks names by its own rules; a template that refuses is a refusal.")
M("scaffold._tracking_url", "http://c.example@169.254.169.254:80@c.example/ was c.example to the checks but approved 169.254.169.254:80 for the agent.", "The address is kept only if its authority is exactly an approved host and perhaps a port (1-65535); the agent gets that origin alone, not one named in the query.")
M("guard._check_tests_check; deploy_gate", "Tests were only counted: a test whose body was pass counted; the fixture could be named in a docstring.", "Every test asserts something it computed or uses pytest.raises; no skip, xfail or pytest.exit; each test file runs in a pytest of its own, whose JUnit report must show every collected test passed once; attributes set only on self, items only in containers the file made; the fixture is named in a string the tests use.")
M("prompts.new_provider", "The name, address and notes of any signed-in user were trusted text in the prompt.", "They are inside an untrusted block.")
M("guard env rule; fence.for_adapter", "An adapter keyed worker could read WORKER_TOKEN and the fence trusted WORKER_ENGINE_INTERNAL_URL.", "Only <KEY>_BASE_URL may be read and is trusted.")
M("browser.contained_chromium", "The browser had the host's /tmp, which holds the clone and git's settings.", "A private 256 MiB /tmp with only the browser's profile folder bound in.")
H2("Security fixes 5a2: the Engine's own checks, and the update check")
M("onboarding::valid_name, host_of", "The Engine let U+2028 into a name and took the host after the last @ of an address.", "The same rules as the AI service: no separators, odd spaces or invisible characters; no user part, backslash or bad port.")
M("RESERVED_CODES / RESERVED_KEYS; deploy_gate", "A courier keyed india would have made adapters/india/, which Python takes before the shared adapters/india.py.", "The shared modules' names are refused as keys by the Engine, the guard and the gate.")
M("make check-update", "Services were started (and could be recreated) from the pulled Compose file, and broker accounts removed, before any check passed.", "The sandbox check first; services only started if not running (--no-recreate); worker accounts kept (--keep), removed by make deploy alone.")
H2("Bug fixes 4c1: logins and access")
M("credentials::resolve, mark_refused; credential_ref", "A refused login was still handed to lookups queued before it was refused; each sign-in could lock the account.", "resolve refuses a refused login; the refusal closes the lookups in flight with that login (closed_by engine); no job carries a refused login.")
M("onboarding::add_courier; scaffold", "One organization's own login made the shared courier demand a login (409) from every other organization.", "A login is required only if the adder says needs_login, or the login is the platform's; the AI is told when it is optional.")
M("POST /v1/providers; role org_admin", "Any user of any organization added a courier every organization shares.", "Only an organization's admin (new role org-admin) or a platform admin; others get 403.")
M("resume_after_login; open_build_tasks", "Another organization's login restarted a build that could not use it.", "Only the platform's or the adding organization's login restarts the build or counts as its login.")
M("DELETE /v1/providers/{code}/login", "An organization could store its login but not take it back.", "It revokes the caller's organization's own login (an admin: the platform's); 404 if none.")
H2("Bug fixes 4c2a: messages")
M("broker.rs: is_transient, with_patience, with_tries", "An event (or dead-letter) whose handling always failed was requeued every 200 ms for ever; RabbitMQ 4 does not count a requeue.", "An error that says nothing about the message (database away, read-only, password, missing table, deadlock) gives it back to its queue after a short wait, uncounted, until the database is back; an error from its data is tried 5 times, then the event is parked and the dead-letter dropped.")
M("run_relay; BrokerPublisher::publish", "A message for a missing exchange closed the publishing channel and stopped every message behind it.", "A closed channel ends the session (a new one is built); a message the broker refuses counts as unroutable and is parked after 5 tries.")
M("retention::clean_messages", "Parked outbox messages were never deleted.", "Deleted 30 days after they were created.")
H2("Bug fixes 4c2b: what is stored")
M("contracts::parse_json; ApiJson", "A NUL in a worker's result made it fail for good; one in an API body was a 500.", "NULs are removed from what workers send; the API answers 422 (404 for a courier code in the address).")
M("events::recompute_shipment_status", "An event dated 2099 stayed the latest and pinned the shipment's status.", "An event dated more than a day after it was recorded counts as happening when it was recorded.")
M("mappings::lock_mappings", "A mapping changed while a result was being stored left that event UNKNOWN.", "A per-courier lock: exclusive for a mapping change, shared for results, taken before the shipment lock.")
H2("Bug fixes 4c3: repairs")
M("repairs::record_failure", "Two failures at the same moment could both fall short of the threshold; one shipment could fill every sample; a published fix blocked its version for good.", "One failure per adapter at a time; one sample per shipment; a fix still not running a day after its merge is repaired again.")
M("polling::poll_due; interventions::hold_for_repair", "A lookup asked for, or a challenge answered, during a repair could be lost; the resume skipped the rate limit.", "The lookup is owed until it runs, or held like a retry; the resume takes the courier's next free slot.")
M("repairs::full_commit_id; fail_by_admin", "A short commit id kept a courier paused for good; a stuck task could not be ended; a short token failed silently.", "Only full commit ids (422 otherwise); admin fail-repair; the Engine refuses to start with a short token.")
H2("Bug fixes 4c4: the API")
M("onboarding::add_courier", "Two additions of one courier at once, or a build not asked for in time, answered 500.", "409 provider_exists; 202 with the build asked for later.")
M("db::providers::list_visible; is_visible", "A switched-off courier, or one another organization was building, could be seen and given a login.", "Unknown (404) to whoever may not see it; live couriers are everybody's.")
M("dto::ListParams::page_size; dto::page", "Events, jobs, couriers and challenges came whole.", "Pages of up to 200 with next_cursor.")
M("db::api_keys::set_membership", "A user moved to another organization kept the old one's shipments.", "Their requests for shipments of other organizations are cancelled.")
H2("Bug fixes 6a: the AI and its secrets")
M("guard.encoding_problem; deploy_gate.check_commit", "A # coding: utf-7 line hid code from the guard that Python then ran.", "Only plain UTF-8 files; the deploy gate checks again.")
M("repairs::claim (login_scope); credentials::login_for_repair", "A repair was given every organization's pages and numbers, and used one organization's login on them.", "The owner of the login is chosen at the claim; samples and trial numbers are shared ones and that owner's.")
M("trial.Trial._echoes_login; trial._word", "A login echoed in a binary answer reached the sandbox; sandbox text went unchecked into the pull request.", "Such answers are withheld; names from the sandbox are kept to identifiers; the summary is hidden.")
H2("Bug fixes 6b: the workers")
M("http._SizeLimited; http._Capped", "A huge or gzip-bomb answer was read whole into memory before its size was checked.", "Only gzip and deflate, unpacked by the SDK; at most 2 MB, data after the end counted too.")
M("tables._tables; tables._cell_text", "Pages of nested tables, or of rows without end tags, took minutes and held up the worker.", "One walk over the page; a cell's text leaves out its table's rows.")
M("JobContext.without_login; hide_login; learn_login", "The login's e-mail on a courier's page went to the Engine and the AI.", "Replaced by [login] in answers, events, evidence, messages, prompts and logs; on resume checked against the login the session used, or the page withheld.")
M("tables.in_time_order (four adapters); errors.describe", "Two events of one minute in the wrong order; a long place failed the lookup as INTERNAL.", "Page order kept; a validation error is a PARSE_ERROR with the page.")
M("Worker._take_lease (_LeftToLeaseHolder)", "One stuck resume ended the broker session and every other lookup of the worker.", "That copy is acknowledged; the lease holder or the reaper finishes it.")
H2("Bug fixes 6c: the Engine")
M("engine-events-length-limit (RabbitMQ policy)", "One worker could fill the shared events queue and the broker's disk until RabbitMQ stopped everyone.", "At most 100,000 messages or 256 MiB; a worker's message beyond that is refused and its job retried later (a long flood can use up a job's tries).")
M("credentials::resolve; credentials::mark_refused", "A new login saved while a lookup with the old one ran could be marked refused for the old one's failure.", "The attempt records the login handed out; exactly that one is marked.")
M("events::on_started / on_result; interventions", "A message naming another job's execution changed that job's log.", "An execution is updated only by messages of its own job and attempt; others are rejected.")
M("repairs::never_linked", "A pull request GitHub never linked held the courier's lookups for good.", "After three days with none by its commit nor open from its branches, the task fails like a closed pull request; review still waits as long as it takes.")
M("ListParams::text_cursor; credentials::validate_label; text::shown", "A NUL cursor gave a 500; a label could rewrite the admin's terminal.", "422; labels without control characters; listings filter them.")
H2("Bug fixes 6d: the configuration")
M("worker-accounts.sh; docker-compose.yml; deploy_gate.host_tests", "Without REDIS_PASSWORD, Redis used the password published in .env.example.", "No default: nothing starts without one, and the published value is refused.")
M("RedisSessionStore.release_lease; worker Redis accounts", "A worker could run Lua scripts, one of which could hold Redis for every worker.", "The lease is released by a WATCH/MULTI transaction; workers may run no script.")
M("Config.enable_dummy_provider", "The test couriers were offered unless switched off.", "Off unless ENABLE_DUMMY_PROVIDER=true (the development .env sets it).")
H2("Bug fixes 7: the review of 1 December")
M("test_resume_lease (mypy); conftest REQUIRE_EVERY_TEST; ci.yml", "A type error in a test made the deploy gate refuse every deploy; sandbox and browser tests skipped quietly in CI; CI never built the AI image nor ran make deploy.", "Fixed; in CI a skipped AI test fails; CI deploys the stack, runs the smoke test and builds the AI image.")
M("demo adapters' parsers (in_time_order)", "Events were sorted by time only, so two scans in the same minute could come out in either order.", "The shared in_time_order keeps the page's own order for equal times, newest-first or oldest-first.")
M("rate_limit::Limiter; auth::require_api_key", "The public API had no rate limit.", "120 requests a minute per API key, 30 refused keys a minute per address (IPv6 by /64); 429 with Retry-After; 0 switches a limit off.")
M("scrub::scrub (names and addresses)", "Names and street addresses in courier answers reached the AI model and the repository's fixtures.", "Labelled ones (JSON fields, a value after its label or in the next cell) are replaced; unlabelled ones are not recognized.")
M("infrastructure/apparmor/courier-ai-repair; make apparmor", "The AI container ran without AppArmor, since Docker's profile forbids bubblewrap's mounts.", "A profile of its own (docker-default plus bubblewrap's needs), used once the owner loads it and sets AI_REPAIR_APPARMOR.")
H2("Bug fixes 8: repair reliability")
M("worker.crashed_on_answer; repairs::record_failure", "An adapter whose own code crashed on a changed page (INTERNAL) was retried and never repaired.", "The page goes with such a crash (not with the SDK's, the courier's or the machine's errors) and counts toward a repair.")
M("repairs::merged; repairs::look_up_again", "The lookups whose failures opened a repair waited for their next poll, or for ever on a courier that is not polled.", "Once the fix is merged, they are polled again 15 minutes later, under polling's usual rules.")
M("repairs::claim_limited; repairs::needs_person", "Nothing capped how often the AI ran; nobody learned when a repair was no longer possible.", "At most AI_TASKS_PER_DAY repairs (20) a day (new couriers are not counted since Phase 4); repair.cap_reached and repair.needs_person are audited once a day.")
H2("Bug fixes 9: status mappings and alerts")
M("api::status_mappings", "Only the command line could list the wordings no mapping covers and map them.", "Platform admins list, set and remove mappings over /v1/status-mappings; audited with the admin.")
M("migration 0038; services::alerts", "Nothing told anyone when something needed a person.", "Four alerts, raised once each by triggers, without courier text: an adapter keeps failing, its repair was merged, a build failed, a challenge waits. GET /v1/alerts lists them to platform admins.")
H2("Bug fixes 2026-12-06: found in the live test of Review_1 part 3")
P("The whole system was run live from a clone of main (lookups, people answering, discovery, mapping proposals, the AI building and repairing adapters through pull requests). What it found was fixed in one commit; details in docs/bug-fixes-2026-12-06.md, and the step-by-step test in docs/manual-test.md.")
M("service._new_provider; repairs::finish login_missing", "A new courier needing a login, with none the build may use, spent 40 steps; its next try proposed an adapter that never read the courier.", "The build stops before the model is asked; the courier waits for a login without spending tries, and storing one starts the build again.")
M("service.try_live", "A trial with no tracking number passed as \"not tried\".", "At least one number must be tried; the agent is told to look one up.")
M("agent/tools.py hide_personal", "A real courier's pages become fixtures in a public repository, and the scrubbing misses names without a label.", "For a real courier the agent names every person's name, address and phone it saw; each becomes a fixed invented value (Person Name, 1 Example Street, 9000000000) in every fixture, in the strings of its code and in its summary, and finish is refused until it did. A detail it does not name is public once the branch is pushed, so real couriers are built only with shipments whose details may be published.")
M("__main__._delete_branch; github.delete_branch", "Every AI pull request left its branch on GitHub.", "Once the Engine has recorded a pull request as merged or closed, the service deletes that task's own branch (never another one).")
M("deploy_gate.only_adapter; auto-update.sh", "A merged pull request of one adapter waited about 4 minutes for every adapter's checks.", "When only one adapter's files (and the topology) changed since the commit deployed last, only that adapter's checks and tests run in the sandbox; anything else runs them all. The host tests always run.")
M("repairs::record_failure", "A failed build try held back the repair of the adapter a later try built, for 6 hours.", "Only a failed repair holds back the next one.")
M("test_browser_contained; worker-accounts.sh --keep", "A deploy check failed while the agent's own browser ran; a second checkout's check changed the broker passwords of the first one's workers.", "The test counts only its own browser; --keep changes no password that differs from its file.")
H2("Audit 2026-12-04: the whole system read through")
P("A read-only audit found 18 medium and 71 low problems and no high one; all were fixed in one round and then reviewed independently. The details are in docs/safety.md.")
M("api::providers set_login / revoke_login", "Any user of an organization could replace its working courier login.", "Only an organization's admin (or a platform admin) stores or takes back a login.")
M("migration 0039; repairs::finish", "A dry run of the AI service was listed as a failed repair.", "It is stored and listed as a dry run.")
M("job.track min_interval_ms; worker._spaced", "Lookups of a rate-limited courier that waited in the queue were called back to back.", "The worker waits the courier's interval between calls, before it reports the job started.")
M("adapters/tables.py check_number; WrongShipment", "A page about another shipment was read as this one's.", "It is refused, and the page is not sent on (it is somebody else's).")
M("ai_repair/scrub.py", "Numbers in JSON answers and some phone forms reached the model; a 10-digit AWB became a phone placeholder.", "Every known tracking number is replaced first; JSON numbers and more phone forms are scrubbed.")
M("ai_repair/deploy_gate.py", "Every new courier with an optional login was refused by the gate.", "The gate rebuilds the request the way the service made it.")
M("human_interface sign-in", "No form token, no limit on wrong keys, old session kept.", "Form token, a throttle that counts before the Engine is asked, a new session at each sign-in.")
M("infrastructure: make env, rotate-passwords, compose networks", "Published passwords, the Engine on the database superuser, one flat network.", "Random passwords, an Engine database account without superuser rights, data stores on an internal network; the owner rotates the live passwords.")
H2("Intake Phase 6: any method, any organization")
P("A user gives a courier's name and whatever it gave them; the system finds how the courier answers, with or without a login, and nothing a user asks for is lost while a login is missing. Migrations 0054 (credential mode, kinds, paused builds, hosts waiting, the encrypted query of an admin's address) and 0055 (repair signals).")
M("dispatch::try_create; ApiError::NeedsLogin", "A request for a courier that needs a login nobody in the user's scope gave was refused and rolled back: the user had to ask again later.", "409 needs_login with the request's id, the kinds asked for and the next command; the request is kept and starts once the login is given.")
M("tracking_requests::put_extras; courier login-for", "A login could only be given with a new request or by an organization's admin.", "PUT /v1/tracking-requests/{id}/extras by the request's own user (anyone else 404), held in the organization's scope, released where a platform admin approved the site; resumes a build only for the adding organization; at most 10 a day per request; a platform admin is refused (a typed secret never becomes everyone's login).")
M("repairs::finish needs_login / needs_host; retention::fail_unanswered_logins", "A build without a login spent its tries; a courier on another domain could not be built.", "The agent says needs_login (canonical kinds) or needs_host (a public host under a company's own domain, never a paste or file-sharing site); the build pauses. A login paused 7 days fails the build and deletes its held secrets; stale held secrets are deleted, not revoked.")
M("discovery::approve_host / reject_host; courier approve-host", "A host outside the domain could not be reached at all.", "One platform admin approves exactly the waiting host: doc (read once as plain text by read_doc, never a secret) or api (one of the courier's hosts; closes the domain).")
M("service._check_credential_claim; trial.found_for_requester", "Whether a courier needs a login was the adder's word; a user's number answered 'not found' passed the trial.", "A second trial run without the login proves the mode the migration writes; a new courier needs events for a user's number; a person answering in the trial counts only if events follow.")
M("intake::split_url_keep_path; credentials::seal_for_provider; /repairs/{id}/link", "An admin's tracking address with its query was stored plain and shown to the model.", "Only scheme, host, port and path stay readable; the rest is encrypted and reaches the agent only as {{link.full}}.")
M("repairs::record_failure signals; worker moved evidence; health::check_health", "Timeouts, moved pages, ended sign-ins and lost workers opened no repair and counted nowhere.", "They count, with guards: no success of the version since the first sample, at least two hours apart; a moved page counts like an unreadable answer; reaped attempts count toward adapter_degraded.")

H1("19. The whole system tested live, with Claude")
P("On 2026-11-27 everything ran together on one machine: the real Engine, real workers, PostgreSQL, RabbitMQ, Redis, the demo courier website, the AI repair service with Claude (claude-opus-5-5) pushing to GitHub, and the automatic update pulling, checking and deploying. The test used its own database (courier_systest), queue prefix and ports, so the development stack was not touched. The full report is docs/system-test.md.")
T(["Scenario", "What happened", "Result"], [
  ["Adapter exists and works", "dummy and demo-site lookups complete; the raw answer (whole HTML page or JSON) is in raw_tracking_responses, the formatted events (time, courier's text, normalized status, place) in tracking_events", "passed"],
  ["One-time code and CAPTCHA", "the lookups wait; only an admin sees the challenges (an organization user gets 403); the owner answered both at the human interface; both lookups completed, also across a worker restart", "passed"],
  ["Adapter breaks", "three shipments got a redesigned page (SCHEMA_DRIFT); the Engine opened a repair; Claude rewrote the parser (0.2.1) and its tests; pushed d71f99b; the automatic update pulled, checked and deployed it; the failed shipment and a new one then completed", "passed"],
  ["No adapter", "Demo Express was inserted straight into the database; a request for it waited; the Engine opened a new_provider task; Claude built the adapter, parser, tests, queues, worker service and migration 0021; pushed fbf0678; deployed with its own worker token; the waiting request completed by itself", "passed"]],
  [34, 110, 22])
H2("Problems found")
B("GitHub's checks failed on the AI's repair commit: two older tests assumed the demo-site adapter would never change (a fixed version 0.2.0, and the redesigned page as the example of an unreadable page). Both tests now follow the adapter; the demo site has a page no version can read, DEMO-SCRAMBLED-*. The automatic update had deployed the commit because it runs the contract and adapter checks only; the deployed adapter was right.",
  "A repair task is left running when the AI service stops in the middle (here the test's own deploy script stopped it). The Engine hands it out again after two hours; it then finished on its second try.")

H2("Second run: adapters removed, a courier with a login")
P("For the second run the AI-built code was taken out of main: Demo Express deleted, the demo-site adapter rolled back to 0.2.0. The demo site gained Demo Secure, a courier whose tracking page needs a sign-in. Claude repaired the demo-site adapter (3 minutes), built Demo Secure while signing in through {{login.email}} and {{login.password}} placeholders (10 minutes), and built Demo Express on its third try. Every request that waited returned its data by itself after the deploy, and all AI commits passed every GitHub check.")
B("The password of Demo Secure is in no commit, file, AI log or table; the lookup used the organization's own login, audited at every use.",
  "Security fix: the agent could be pointed at this machine through a public name that resolves to 127.0.0.1; now only an address written as a local one (which the API refuses) is exempt.",
  "A refused login was reported as SCHEMA_DRIFT by the adapter the AI wrote; the agent's rules now say AuthInvalid, and the adapter was fixed (0.1.1).",
  "Demo Express lost one try to a clone cut off by GitHub and one to main moving during the task; cut connections are now retried and work is replayed on top of a moved branch, checked again and pushed, never forced.",
  "The one-time code was answered wrongly in the second run (answers came within seconds of each challenge, from outside the system); it passed in the first and third runs.")

H2("Third run: everything the AI built removed again")
P("On 2026-11-30 Demo Express, Demo Secure and the demo-site repair were removed from main once more. With the fixes of the second run in place, every task succeeded on its first try: Claude repaired the demo-site adapter (4 minutes), built Demo Express and Demo Secure (5 minutes each); each was pushed, pulled and deployed by itself and every waiting request returned its data. The adapter Claude wrote for Demo Secure reports a refused login as AUTH_INVALID by itself, the rule added after the second run. The one-time code and the CAPTCHA were each answered once by the admin and accepted. No person did anything else.")

H2("Fourth run: only the test couriers ship")
P("Later on 2026-11-30 the hand-written courier adapters were removed (DHL, Delhivery, Safexpress, ABT, Balaji Roadlines, The Professional Couriers; migration 0021 removes their rows) together with the rest of Demo Express and Demo Secure; only dummy and demosite ship, and demosite is the example the agent follows when it writes a new adapter. The run used the committed test-stack script (docs/manual-test.md) next to the owner's own stack. Claude repaired demosite (a80198c) and built Demo Express (12115c1) and Demo Secure (0ef89ac), each on the first try; every waiting request completed after its deploy, a wrong stored password gave AUTH_INVALID, the password leaked nowhere, the owner answered the one-time code and the CAPTCHA once each, and all commits passed GitHub's checks.")
B("A stalled connection to GitHub had stopped the automatic update for good (one fetch hung for 12 minutes); the fetch now gives up after AUTO_UPDATE_FETCH_TIMEOUT_S (120 s) and is tried again.",
  "The test-stack script can run a second stack beside another one (TEST_STACK_PORT_OFFSET).")

H2("Fifth run: refused logins and other answers that are not a broken adapter")
P("Also on 2026-11-30, after the change that keeps a refused login, a wrong one-time code or CAPTCHA, a rate limit, a block and a maintenance page away from the AI. A wrong stored password gave AUTH_INVALID: the login was marked refused, no repair opened, new lookups and refreshes got 409 login_refused, and the right login made them complete. Claude repaired the demo-site adapter (cb127b7) and built Demo Parcel (3841d21), each on the first try. Demo Vault was given a wrong password: the agent signed in, reported login_refused, and the courier waited for a new login without spending a try; storing the right one started the build again, and Claude published it (f40798c). A one-time code and a CAPTCHA were answered by the owner. The password is in no commit, log or table; every commit passed its 8 GitHub checks.")

# ---------------------------------------------------------------- 20
H2("The whole-system test of 2026-12-09 and its fixes")
P("Every automated check passed, but the live run failed on both real couriers: SkyKing never gave a first result, and Azeem Transport Company never got its \"no online tracking\" answer. All twelve problems found, and the three open risks, were fixed in one batch. Details: docs/safety.md (Phase 10).")
B("SkyKing: its page sends a fixed key and a shared e-mail for every visitor; the agent took them for a login. The prompt now says such values belong in the adapter, and needs_login is refused once a trial proved the site or an answer of the courier held the requester's parcel data without anyone's login.",
  "A courier whose every candidate site has no tracking is marked as having no online tracking (looked at again later) instead of being searched for again in rounds that told the user nothing.",
  "A site found only by guessing its domain still gives its requester the first result, but no login goes there until a platform admin confirms it: anyone could register the courier's exact name.",
  "A site is proven when the build sends its first result, so a task claimed again after its pull request was opened no longer loses the proof.",
  "Requesters are sent to courier challenges only for a challenge they may answer, and the message says what is asked (a code, a picture check, a login).",
  "courier track waits in a terminal and prints the result with each event's place; a name alone asks for the number; ids are listed long enough to tell apart; messages carry no API field names and times are to the minute.")
H2("The live test of 2026-12-10 and its fixes")
P("Allcargo was built by itself in about 8 minutes (45 agent steps) and looked up in seconds afterwards. Delhivery failed: the owner's number was an LRN, which Delhivery tracks apart from an AWB, and its full history needs the mobile number given at booking and a code it then texts there. The picture check went to the staff after one misread digit. Fixed in one batch, then reviewed independently and fixed again.")
B("Kinds of number: \"319823622 (LRN)\", \"LRN 319823622\" or \"AWB ...\" say the kind; most users do not know it, so an adapter tries every kind its courier takes. A number the courier did not know, sent again with a kind not tried before, is looked up again (switching back and forth starts nothing more).",
  "More details: an adapter returns the basic result first and says the courier shows more after the customer's mobile number, e-mail or sign-in. courier track then offers \"Get them now? [y/N]\"; on a yes the number is asked alone, the code only after the courier sent it, each skippable. courier details <id> does it later. Couriers that show everything ask nothing.",
  "Privacy of the more: what a details lookup finds is kept on its requester's own request, never in the history every user of the number shares; such a lookup never gets the service's stored login, saves no sign-in, and is limited to five an hour per user and number.",
  "Picture checks: drawn at their own width and kept in the temporary folder to open; a requester gets new pictures until three wrong answers at a courier within an hour (ten for everyone), then the staff answer.",
  "courier track starts a new courier without asking; make down also stops the AI service and the demo workers; Demo Freight on the demo site behaves like Delhivery for testing.")
H1("20. Deterministic Automation Framework: Phases 0 to 8")
P("From 2026-12-10 the system becomes the Deterministic Automation Framework (DAF v3). Phase 0 renamed the component folders: engine, workers, agent and contracts. Phase 1 adds telemetry: what happened in every lookup, kept as checked records, without a tracking number, an answer or a secret in any of them. Details: docs/telemetry.md.")
H2("What is recorded")
B("Every lookup is a run. Database triggers write its events in the same transaction as each change of the job: the run starting and ending, each stage (queue, lookup, waiting for a person, waiting to retry) with its time, every failure with its category, and each challenge being asked, answered, refused, used or closed.",
  "Every event follows the registry in contracts/telemetry/v1/registry.json; the contract tests and the Engine check the same cases (vectors.json), and the events the Engine really writes.",
  "When a run has ended, the monitor (every 5 s, 30 s after the end) reduces its events to one summary: time per stage, waits for people, retries, failures, tokens. The same events always give the same bytes.",
  "Before anything is written it is scanned for secrets (keys, tokens, e-mail addresses, long numbers); a hit drops the line and leaves a notice naming only the rule and the field.",
  "Each AI task records the tokens and the model it used (an agent session); cost is worked out from contracts/telemetry/price-table.json when reported.",
  "Events cannot be changed; retention deletes a run's events and summary after TELEMETRY_RETENTION_DAYS (400), keeping its line in the index and any run of a courier under repair.")
H2("Reading it")
C("""
courier-engine admin telemetry verify          # everything re-checked; fails if anything is corrupt
courier-engine admin telemetry query run --run <job id>
courier-engine admin telemetry query similar --code PARSE_ERROR --stage lookup
courier-engine admin telemetry query baseline --stage lookup
courier-engine admin telemetry export --dir /path/to/new/folder
""")
P("Every question answers at most 50 rows and 64 KiB, and is itself recorded.")

H2("Phase 2: the task manifest, the stage machine, one submission per answer")
P("tasks/courier-tracking/task.json describes the lookup as the DAF spec describes a task: the stages queue and lookup, the person's answer as the one irreversible step, every error code and where it goes. The Engine checks it against 17 rules when it starts and refuses to run on a fault (CONFIG_FAULT). Details: docs/task-manifest.md.")
B("From the manifest the Engine generates the table of allowed run states (tasks/courier-tracking/transitions.json) and a conformance suite that tries every legal and illegal move.",
  "Each job records its run state (running:lookup, waiting_input:lookup, complete, ...). The database refuses a move the table does not allow, and a job marked complete without the worker's result.",
  "A person's answer is handed to a worker once. A repeated request, such as a message delivered twice, is refused, so a code is never submitted twice.",
  "A lookup that used a person's answer is not retried after a later failure. If the courier's reply to the answer was never seen, the lookup ends as AMBIGUOUS_LOOKUP for review: the answer may have been used.",
  "No adapter may reload a page or go back to the address it is on: either could send a submission again. make test-adapters checks every adapter, and the AI deploy gate checks every AI-written one.")
C("""
courier-engine task check          # the manifest against every rule
courier-engine task table          # the generated transition table
courier-engine task conformance    # the conformance suite
""")

H2("Phase 3: kill switch, sign-out, webhooks sent once, sorted errors")
P("Details: docs/delivery-cleanup-exceptions.md.")
B("The kill switch: a platform admin stops every lookup or one courier's. No new request or refresh is accepted, no job is launched, and no person's answer is handed to the courier until it is cleared. Each change is audited.",
  "A webhook whose outcome was never recorded (the Engine stopped mid-send) is marked uncertain and never sent again.",
  "A lookup signs out of the courier once when it ends (also when the worker is stopped), never while waiting for a person. Its result says how: logout_verified, external_expiry, resource_closed or unknown.",
  "Every error belongs to a class of the spec's fixed list, with a reason: a rejected code is not rejected credentials, and an error page is not a timeout. The API shows it with each job, next to one progress text taken from task.json.",
  "A failed lookup carries a cleaned list of the addresses it called: method, host, path with any value masked, status. No query, header, body or cookie.")
C("""
courier pause <courier>|all --reason TEXT      # platform admins
courier paused
courier unpause <courier>|all
""")

H2("Phase 4: the agent finishes a stopped lookup, then fixes the program")
P("Details: docs/agent-handoffs.md.")
B("A lookup the program could not finish (a parsing error or a changed page, say) is handed to the agent once. Each step is a new line in an append-only journal: handed over, woken, followed up, told to the owner. Nothing is ever overwritten.",
  "Every 5 seconds a monitor checks the handoffs. One nothing settled is followed up after 5 minutes, twice at most, then the owner is told. Never while a repair of the courier is running.",
  "The repair of the courier tries its candidate fix on the stopped number. When the trial passes, what it read finishes the lookup at once, before the fix is merged. The Engine checks first that the lookup is still stopped and that finishing is allowed.",
  "A lookup where a person's answer may already have been used is never finished by the agent: it stays paused and goes to the owner.",
  "A repair that fails leaves the lookup unresolved, with the action a person must take; the owner is told.")
C("""
courier handoffs        # platform admins: open, finished, told to the owner
""")

H2("Phase 5: holding a result for the operator, and keeping the agent apart")
P("Details: docs/holds-and-isolation.md.")
B("A platform admin can hold one lookup's result before anyone sees it. The hold belongs to that lookup only. When the courier's answer arrives it is kept aside, and the admin then shows it (continue) or drops it (abort). If nobody decides within the time given (10 minutes unless set, 30 at most), it is dropped.",
  "A dropped result is never shown and wakes no one. Asking again later gives the decision already made; nothing is shown twice.",
  "The AI agent runs as its own user, on a network that reaches only the Engine and the demo site, with none of the Engine's secrets. Tests prove its token cannot hold, release, pause, read lookups or fetch a courier login.")
C("""
courier hold <job-id> [--minutes N]
courier holds
courier release <job-id> continue|abort
""")
H2("Phase 6: how a courier task is born (recorded onboarding)")
P("Details: docs/recorded-onboarding.md.")
B("Every browser step the agent takes is recorded by the tool that takes it, before and after: why it was taken, what was expected, the page's shape (never its values), and the page's requests with their values masked. A step without a reason is refused; a typed value can only be a reference to a login, an answer or the task's own number; a step that cannot be undone is done at most once.",
  "The agent writes its procedure as it goes, under fixed headings. A recording that still holds any login, answer or number is not kept at all.",
  "Each recording is checked against eight rules (G1). The Engine checks them again and moves the courier task through its stages: proposed, recording, synthesising, exploring, offline replay, supervised, production (and degraded, blocked, retired).",
  "Only the owner (a platform admin) signs the charter, approves explorations and promotes. An exploration nobody approves in time is refused, and an approved one has an action budget. Promotion needs 3 clean supervised runs in a row (5 for risk class C). A repair's fix is accepted only after its recovery added the path it took.",
  "Every change is kept in an append-only history, the audit log and a lifecycle.changed telemetry event. A courier without a lifecycle works exactly as before.")
C("""
courier lifecycle <courier> [propose|charter --file F|skip_exploration|offline_passed|promote|...]
courier supervised-run <courier> <job-id> [--agent-actions N] [--override] [--no-logout]
courier explorations
courier explore <id> approve P-1,P-2 | refuse
""")
H2("Phase 7: cheaper ways to do a step (the transport ladder)")
P("Details: docs/transport-ladder.md.")
B("Every lookup now records which requests it made, and the names and shapes of what it sent and received. Values are never kept: each one becomes a fingerprint that means something only inside that one lookup. Logins, codes and names are not even fingerprinted.",
  "A background job turns these records into a catalogue of the courier's endpoints, with no traffic and no AI tokens. It works out where each value came from: the tracking number, or an earlier answer. A step whose requests are fully explained for 5 lookups in a row becomes a candidate for a cheaper way than the browser.",
  "Nothing changes on its own. A person turns probing on, and the owner gives a probe budget. The cheaper way then runs next to the browser, and its result is compared and thrown away. After 10 equal results over two kinds of answer, the owner may sign off. After that, every 10th lookup still uses the browser.",
  "Any doubt goes back to the browser: a different result, a fallback, or a change in the requests. A login page, an error page or a security notice turns probing off for that courier; only a person turns it on again.",
  "The courier task's lookup takes human input, so today every courier step stays on the browser. The ladder takes effect only where a task's manifest allows it.")
C("""
courier transport [<courier>]
courier transport switch all|<courier> on|off
courier transport budget <courier> <stage> <step> --level L1|L2 --total N --per-day N --days N [--terms-confirmed]
courier transport promote|ban|reject|reset <courier> <stage> <step>
""")

H2("Phase 8: the manifest decides retries; a lookup only a person can settle waits for them")
B("A failed lookup is retried only when the task manifest lists its kind of failure and allows another attempt (at most 5). A worker's refused login is no longer retried; lookups the Engine stops because the courier refused their login still go on without an optional login.",
  "A stopped lookup the agent may only look at (an answer whose result is unknown) now waits for the person to look the shipment up again. The agent is woken once; there are no follow-ups and the owner is not told. A later lookup that finishes closes it. Details: docs/task-manifest.md and docs/agent-handoffs.md.")

H2("Whole-system test and spec fixes (after Phase 8)")
B("Every suite was run and the code was checked against every chapter of the specification. The places where it did something the specification forbids were fixed: a retry that ran out goes to the agent (to look only); run summaries show when the agent has a run; events carry the courier's real lifecycle phase; open exceptions keep their runs and network traces; probe levels follow the specification (L1 tap, L2 in-page, L4 direct); a failed precheck demotes a step; a hold decision after its deadline ends as a timeout; a person's answer older than one hour is never submitted; gate G4 checks the lookup's own records; a recorded run submits the login once and fails G1 on a page it could not clean.",
  "The JSON library of the Engine was upgraded (serde_json 1.0.157) for three published advisories.")

H2("DAF Phase 9: the agent is woken and the operator is told")
B("A stopped lookup the agent may fix now starts a repair of its courier at once (under the same daily limits as a repair from failure samples, never for a paused courier). The repair task carries each open handoff's wake text: what stopped and the steps the agent may take, in order.",
  "The operator is told by an alert (needs_attention) and, when one is set, the platform's webhook (operator.attention): a handoff escalated after its follow-ups, the same code of a courier three times within 14 days (escalated at once), a lookup only a person can settle, a held result that ran out, a transport stop condition, and input rejected again and again (which also wakes the agent). Identifiers and a reason word only.",
  "The kill switch stops a running lookup when it next wants a person's answer: the run ends disabled (class DISABLED) and clearing the switch does not revive it.",
  "A new lookup's reply says when an earlier run of the same shipment still needs attention (earlier_runs).")

H2("DAF Phase 10: the fix brief and the repair record")
B("Every handoff carries a fix brief, built by the monitor at zero tokens: how often the failure was seen, the courier's earlier repairs, the last good run, where the run diverged, endpoints and versions that changed, and which evidence exists. The agent reads it first and may ask more through bounded, logged queries about its own courier only.",
  "A published repair writes a repair record once: its root cause (category, statement, confidence, why unproven), the handoffs it answers, the script digests before and after, regression tests and whether the failure was fixed. Fail before, pass after is proven on real data: the fix read, live, a number the old adapter failed on. The first lookup with no agent after the merge is recorded as its live proof.",
  "A happy lookup is checked end to end to make no model call, no repair and no handoff.")
H2("DAF Phase 11: the telemetry records")
B("Every result carries its cleanup evidence; one that gives none is stored as \"unknown\". A run's end, its summary and its index line name it.",
  "An exception says whether the run had passed its irreversible step (a submitted challenge answer) and names the courier's last good run.",
  "The monitor keeps more ledgers, each line written once and kept for good: closed handoffs, repair records and their live proofs, transport attempts, lifecycle changes, a person's operator actions (from the audit log), delivery receipts and acceptances (a completed run is accepted after a week unless the person asked again).",
  "The network journal records how long each answer took and how big it was; each endpoint keeps its median and longest time.",
  "Once a day the Engine re-checks all stored telemetry and tells the operator if anything is corrupt.",
  "A running lookup tells its user when it tries again, and when it takes longer than usual.")
H2("DAF Phase 12: onboarding gates that read recorded facts")
B("A task starts only with a complete charter: what it is for, what it may never touch, which actions cannot be undone, where it may go and why automated access is acceptable. The Engine checks every field and keeps the signed charter unchanged.",
  "After a first build passed its trial, a second agent session, with no browser, network or person, ties the recording to the adapter. A program checks that every step and every recorded action has a function that does it. The proven adapter is never lost to this session.",
  "Going on to supervised runs needs that map, the merged build and a time baseline. Promotion also needs lookups no slower than twice the recording and no answer submitted twice. Probation ends after 20 lookups, 90% of them with no agent, with a proven fix after every failure that was the program's.",
  "Every path has a state, from suspected to proven live, and the owner can ban one for good.",
  "The agent can wait for an element, read a download, and run a short prepared burst for a code that soon expires. All are recorded and guarded like every other action.")

H2("DAF Phase 13: any task, not only couriers")
B("The system runs any task described in tasks/ that has an adapter. Courier tracking is one of them and works as before. A user lists the tasks (courier tasks), runs one by name with its inputs (courier run) and gets its own result (courier result); the same program is also installed as daf.",
  "The flow is the couriers' flow: the Engine checks the inputs, a worker does the work, a question of the site goes to the person who asked, and the result comes back by itself.",
  "What cannot be done is answered with the reason: no such task, wrong inputs (with what is needed), a login is missing or refused, the task is paused, or the adapter says why it is not possible.",
  "What cannot be taken back (an order) is begun once: one attempt, and the Engine lets one execution begin it, ever, even after a restart. If it fails half-way the user is told to check before running it again.",
  "A run is its user's alone: no colleague or admin reads it or answers its questions. The one exception is the platform's own account having to sign in again.",
  "A result is shown only if it has the shape the task promises. Inputs and results are deleted by the retention settings.",
  "Details: docs/general-tasks.md.")
H2("DAF Phase 14: the AI builds and repairs any task")
B("A user says what they want done (courier ask). The AI writes a draft: what the task needs, what it gives back, which sites it uses and what cannot be undone. Nothing is built before the user approves it with an example.",
  "The AI then looks at the site, writes the adapter and tries it with the example. The Engine compares the result with the approved shape, and the user sees it at once. A person reviews the pull request; after the merge everybody can run the task.",
  "What cannot be undone is never done while building: the adapter marks its last step (ctx.point_of_no_return()), the trial stops there, and until then only reading requests leave the machine, whatever the adapter does.",
  "What the user wrote stays out of the repository: the draft may not repeat their numbers or e-mail addresses, and examples and answers of the site are held back by the leak check.",
  "The task's files are written by a template from the approved draft, never by the model, and the deploy gate takes nothing else. A later repair may change the adapter only.",
  "What cannot be done ends with the reason in plain words. Details: docs/general-tasks.md.")

H2("DAF Phase 15: files, delivery and set times")
B("A run can be given files and can give files back. The Engine checks each one before the result is accepted: that it is the kind it says, and that its content is what the task promises. A file belongs to one person.",
  "A result can also go to a folder, to an e-mail address or to the organization's webhook. Each delivery is written down before it is sent and is done only with proof (a file's checksum, the mail server's answer, the receiver's status).",
  "What may have arrived is never sent twice by itself: the run says undelivered and the person decides.",
  "A person can have a task run at set times in their own time zone. A missed or refused time is said, never hidden.",
  "The demo task makes a report from a file of orders, so the whole way is tested without any courier. Details: docs/general-tasks.md.")

H2("DAF Phase 16: cheaper ways for any task")
B("The transport ladder of Phase 7 now works for every task: each step is judged by its own task's definition, not the courier's.",
  "What the owner approves is exactly what is tried, and only what was compared is ever used. Another version of the adapter is compared again before it is used.",
  "Adapters have two new helpers: one reads an answer the page already got, one asks the same site from inside the page. Both stay within the adapter's fence.",
  "The AI may write such a second way for a task that only reads and asks the person nothing. It is never used before ten equal comparisons and the owner's word.",
  "courier transport shows the time measured both ways, the probes used and what can be done next. Details: docs/transport-ladder.md.")

H2("DAF Phase 17: a worker proves itself first")
B("Each worker checks itself before it takes work: its program, its messages, its fence and its browser. No site is asked and no login is used.",
  "The Engine keeps the proof with digests of the program and its packages and the Python and browser versions. A change, another stored login or 7 days ask for all the checks again.",
  "A worker that does not pass takes no work and tries again by itself. A person who starts a general task is told at once; courier lookups wait as before.",
  "After a change the worker looks once at the public start page an adapter names. A difference is shown to administrators and blocks nothing, so a failing task can still be repaired.",
  "courier preflight shows it all. Details: docs/preflight.md.")

H2("DAF Phase 18: stored logins and their key")
B("The master key can be changed: make rotate-master-key puts a new one beside the old, the Engine moves everything stored when it starts, and make rotate-master-key-finish removes the old one once nothing needs it.",
  "A login that is replaced or taken back is erased in the same moment. The audit log keeps who stored and used it.",
  "The Engine opens everything stored when it starts and every hour. A login it cannot read counts as not stored, and people are told before a run starts, not after it failed.",
  "courier logins shows what is stored, by whom and when it was last used, never a value; courier login-remove takes a login back.",
  "When the site of a task the AI built asks for a sign-in, an organization's admin can store that login once. The worker then answers the sign-in itself; a refused login is not tried again and the person is asked.",
  "Tests put known secrets into a run and look for them in every table, message and log line. Details: docs/secrets.md.")
H2("The system test after DAF Phase 18")
B("The whole system ran in real containers, on its own database, queues and ports: tracking, codes and picture checks, general tasks, files, deliveries, schedules, stored logins, a master key change, the browser worker, 40 requests at once, and every part killed or restarted in the middle of work.",
  "The AI built a general task from one sentence and tried it on the live site, as a dry run without a push.",
  "Found and fixed: every request of a courier that is never polled answered an internal error once its program was more than ten minutes old; a failed lookup said only \"Status: unknown.\" and could not be asked for again; a dry run built a task twice.",
  "A failed lookup now has its own stage, lookup_failed: why it failed, and whether it is tried again by itself. The same number sent again starts a new lookup.")

H1("21. Current state, open points and what comes next")
H2("Verified")
B("942 automated tests passed at the time: 99 contract, 210 Engine, 389 adapter, 31 human-interface (since removed with the interface), 160 AI repair service, 53 end-to-end.",
  "The whole system ran live with Claude five times: repairs and new couriers, one with a login, written, pushed, pulled and deployed with no person involved (chapter 19).",
  "The real Engine binary and real worker process work together through real PostgreSQL and RabbitMQ, including crash, hang, restart and duplicate scenarios.",
  "The worker runs correctly with the restricted RabbitMQ account.")
H2("Not yet verified")
B("The Docker images and the full container stack (make up, make smoke) had not been built at the time of writing; the Compose file itself validates.",
  "The GitHub Actions workflow has been written but never run.",
  "No real courier's website or API has been used by an adapter; that needs the owner's permission and, for an API, an account.",
  "The agent has completed real tasks with Claude only against the demo courier website (chapter 19); no real courier website has been built or repaired by it yet.",
  "The Redis and human-interface containers have not been started by the author either; the tests used a Redis on the development machine and the human interface as a local process.",
  "The courier's login through placeholders has been used live only with the demo site's Demo Secure courier.",
  "make deploy and make worker-tokens have been run only with a stand-in for Docker (worker-tokens needs Docker Compose 2.24 or newer).",
  "Session-key rotation tooling and an external secrets manager are not built (the master key can be changed since DAF Phase 18).")
H2("Open decisions and leftovers")
B("The dummy courier is created by migration 0008 in every database. Since Phase 6 the ENABLE_DUMMY_PROVIDER setting switches it on or off (off unless set, since bug fixes 6d).",
  "Test leftovers in the development PostgreSQL: a few smoke-test users and shipments in database courier, the database courier_e2e (recreated by every end-to-end run) and one old _sqlx_test_... database. None affect the system.",
  "adapter_versions is not filled yet; there is no minimum interval between manual refreshes; status mappings are managed by command line only.",
  "The \"job in step with a crashing job\" limitation described in chapter 4.",
  "Two timing-dependent end-to-end tests (a courier added by a user, which waits on the 60-second recheck; calls to a rate-limited courier spaced 0.6 s apart) each failed once in a full run under load and passed in every run since.",
  "The automatic update checks contracts and adapters only; a pushed adapter can be deployed while GitHub's AI-service or end-to-end checks fail on it (as in chapter 19).")
H2("Roadmap")
T(["Phase", "Deliverable"], [
  ["6 (done)", "Encrypted credential storage and an internal resolve API, the DHL adapter, a scraping adapter against a local demo site, per-provider rate limiting"],
  ["7 (done)", "Status-mapping management, automatic re-polling until a shipment is finished, archiving and retention"],
  ["8 (done)", "Redis, sessions, OTP / CAPTCHA intervention workflow, minimal human interface (since removed)"],
  ["9 (done)", "AI repair service: repairs a broken adapter or writes one for a new courier, checks it in a sandbox and pushes it to GitHub"],
  ["10 (done)", "The agent: browser, HTTP client and code environment for the AI, with any model; staff answer CAPTCHAs and one-time codes; a courier is paused during its repair; container for the agent"],
  ["11 (done)", "Organizations with two roles (organization user, admin); test data straight into the database; Claude in the agent (setup token or API key); SkyKing removed"],
  ["12 (done)", "Anyone adds a courier; the AI builds its adapter by itself, may log in with the stored login through placeholders; requests wait; automatic deploy; per-organization logins; more repair triggers"],
  ["Clean-up (done)", "Only the test couriers ship (dummy, demo site); the hand-written courier adapters removed (migration 0021); the AI builds any courier's adapter when it is needed"],
  ["13", "Metrics, circuit breaker, dead-letter tooling, chaos tests"],
  ["14 (done)", "Production images: CI publishes them to GitHub's container registry; ./install.sh sets up a server without building anything; the automatic update pulls the images of each merged commit (docs/install.md)"]], [16, 150])
H2("Glossary")
T(["Term", "Meaning"], [
  ["Adapter", "Python class that talks to one courier."], ["Worker", "A process running one adapter for many jobs at once."],
  ["Job", "One lookup of one shipment."], ["Attempt / execution", "A logical try created by the Engine / one actual run by a worker."],
  ["Outbox", "Table of messages to publish, written in the same transaction as the data they describe."],
  ["Inbox", "Table of message IDs already processed, used to ignore duplicates."],
  ["Dead-letter queue (DLQ)", "Where RabbitMQ puts messages that were rejected or failed too often."],
  ["Reaper", "Engine task that closes attempts whose deadline has passed."],
  ["Idempotent", "Doing it twice has the same effect as doing it once."],
  ["Correlation ID", "One ID that follows a request through API, messages and logs."],
  ["Intervention / challenge", "A question only a person can answer: a one-time code or a CAPTCHA."],
  ["Session", "What an adapter needs to continue a paused lookup; kept encrypted in Redis."],
  ["Quorum queue", "RabbitMQ's replicated, durable queue type with a delivery limit."]], [44, 122])

def footer(canvas, doc):
    canvas.saveState(); canvas.setFont("Helvetica", 8); canvas.setFillColor(colors.HexColor("#7b8794"))
    if doc.page > 1:
        canvas.drawString(20 * mm, 11 * mm, "Deterministic Automation - project guide")
        canvas.drawRightString(190 * mm, 11 * mm, f"Page {doc.page}")
    canvas.restoreState()

doc = SimpleDocTemplate(OUT, pagesize=A4, leftMargin=20 * mm, rightMargin=20 * mm, topMargin=18 * mm, bottomMargin=18 * mm,
                        title="Deterministic Automation - Project Guide", author="Deterministic Automation")
doc.build(S, onFirstPage=footer, onLaterPages=footer)
