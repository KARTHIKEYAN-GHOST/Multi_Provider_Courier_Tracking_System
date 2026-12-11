-- DAF v3 Phase 2 (milestones M2 and M3): the stage machine and the submission journal.
--
-- 1. A job row records its run state (spec 09 §3.1) in `run_state`, derived from its status
--    by a trigger. A change of run state that the transition table generated from
--    tasks/courier-tracking/task.json does not allow is refused. The table's rows are
--    `graph::project` of the generated table (engine/src/task); tests/stage_machine.rs fails
--    when they differ, so a manifest change comes with a migration.
-- 2. A job becomes COMPLETED only with a receipt: at commit, its attempt is closed by the
--    worker's result with an accepted execution and an answer (SUCCESS or NOT_FOUND).
-- 3. The submission journal: a person's answer handed to a worker is an intent, keyed per
--    challenge; the courier's observed reply is its completion. A key is handed out once.
-- 4. A retry (status RETRYING) needs an empty journal: no answer of a person was used in the
--    run (09 §3.5).

-- ----------------------------------------------------------------------------- the table

CREATE TABLE daf_run_transitions (
    task_id    text NOT NULL,
    from_state text NOT NULL,
    to_state   text NOT NULL,
    guard      text CHECK (guard IN ('receipts_and_cleanup', 'retry_allowed', 'nothing_delivered',
                                     'checkpoint_resumable')),
    PRIMARY KEY (task_id, from_state, to_state)
);

INSERT INTO daf_run_transitions (task_id, from_state, to_state, guard) VALUES
    ('courier-tracking', 'agent_review_required', 'cleared', NULL),
    ('courier-tracking', 'created', 'agent_review_required', NULL),
    ('courier-tracking', 'created', 'cleared', NULL),
    ('courier-tracking', 'created', 'complete', 'receipts_and_cleanup'),
    ('courier-tracking', 'created', 'ended_external:*', NULL),
    ('courier-tracking', 'created', 'running:lookup', NULL),
    ('courier-tracking', 'created', 'running:queue', NULL),
    ('courier-tracking', 'created', 'waiting_input:lookup', NULL),
    ('courier-tracking', 'running:lookup', 'agent_review_required', NULL),
    ('courier-tracking', 'running:lookup', 'cleared', NULL),
    ('courier-tracking', 'running:lookup', 'complete', 'receipts_and_cleanup'),
    ('courier-tracking', 'running:lookup', 'ended_external:*', NULL),
    ('courier-tracking', 'running:lookup', 'running:queue', 'retry_allowed'),
    ('courier-tracking', 'running:lookup', 'waiting_input:lookup', NULL),
    ('courier-tracking', 'running:queue', 'agent_review_required', NULL),
    ('courier-tracking', 'running:queue', 'cleared', NULL),
    ('courier-tracking', 'running:queue', 'complete', 'receipts_and_cleanup'),
    ('courier-tracking', 'running:queue', 'ended_external:*', NULL),
    ('courier-tracking', 'running:queue', 'running:lookup', NULL),
    ('courier-tracking', 'running:queue', 'waiting_input:lookup', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'agent_review_required', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'cleared', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'complete', 'receipts_and_cleanup'),
    ('courier-tracking', 'waiting_input:lookup', 'ended_external:*', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'running:lookup', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'running:queue', 'retry_allowed');

-- Where each exception code goes (the manifest's routes): a FAILED job whose code goes to
-- the agent waits in agent_review_required; any other ends ended_external:<code>.
CREATE TABLE daf_routes (
    task_id     text NOT NULL,
    code        text NOT NULL,
    disposition text NOT NULL CHECK (disposition IN ('message_only', 'auto_retry', 'agent', 'person', 'closed')),
    PRIMARY KEY (task_id, code)
);

INSERT INTO daf_routes (task_id, code, disposition) VALUES
    ('courier-tracking', 'ADAPTER_TIMEOUT', 'auto_retry'),
    ('courier-tracking', 'AMBIGUOUS_*', 'agent'),
    ('courier-tracking', 'AMBIGUOUS_LOOKUP', 'agent'),
    ('courier-tracking', 'AUTH_EXPIRED', 'agent'),
    ('courier-tracking', 'AUTH_INVALID', 'person'),
    ('courier-tracking', 'BLOCKED', 'message_only'),
    ('courier-tracking', 'CHALLENGE_LIMIT_EXCEEDED', 'message_only'),
    ('courier-tracking', 'CONFIG_FAULT', 'person'),
    ('courier-tracking', 'CONTROLLER_EXITED', 'person'),
    ('courier-tracking', 'CONTROLLER_START_FAILED', 'person'),
    ('courier-tracking', 'DELIVERY_LIMIT_EXCEEDED', 'auto_retry'),
    ('courier-tracking', 'DELIVERY_UNCERTAIN', 'agent'),
    ('courier-tracking', 'ENV_FAULT', 'person'),
    ('courier-tracking', 'EXTERNAL_ERROR', 'message_only'),
    ('courier-tracking', 'EXTERNAL_REJECTION', 'message_only'),
    ('courier-tracking', 'HELD_ABORTED', 'closed'),
    ('courier-tracking', 'HELD_TIMEOUT', 'closed'),
    ('courier-tracking', 'HTTP_5XX', 'auto_retry'),
    ('courier-tracking', 'HUMAN_CANCEL', 'message_only'),
    ('courier-tracking', 'INPUT_ACK_UNCONFIRMED', 'agent'),
    ('courier-tracking', 'INPUT_REJECTED', 'message_only'),
    ('courier-tracking', 'INPUT_STALE', 'message_only'),
    ('courier-tracking', 'INPUT_TIMEOUT', 'message_only'),
    ('courier-tracking', 'INTERNAL', 'auto_retry'),
    ('courier-tracking', 'INTERVENTION_EXPIRED', 'message_only'),
    ('courier-tracking', 'NETWORK_CONNECT', 'auto_retry'),
    ('courier-tracking', 'NETWORK_TIMEOUT', 'auto_retry'),
    ('courier-tracking', 'PARSE_ERROR', 'agent'),
    ('courier-tracking', 'PROBE_STOP', 'person'),
    ('courier-tracking', 'PROGRAM_DEFECT', 'agent'),
    ('courier-tracking', 'QUEUE_WAIT_EXCEEDED', 'auto_retry'),
    ('courier-tracking', 'RATE_LIMITED', 'auto_retry'),
    ('courier-tracking', 'SCHEMA_DRIFT', 'agent'),
    ('courier-tracking', 'SESSION_EXPIRED', 'message_only'),
    ('courier-tracking', 'SESSION_LOST', 'auto_retry'),
    ('courier-tracking', 'TRANSPORT_FALLBACK', 'message_only'),
    ('courier-tracking', 'UNKNOWN', 'agent'),
    ('courier-tracking', 'WORKER_LOST', 'auto_retry');

-- ----------------------------------------------------------------------------- the journal

CREATE TABLE daf_submission_journal (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    run_id          uuid NOT NULL REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    attempt         integer NOT NULL CHECK (attempt >= 1),
    stage           text NOT NULL,
    step            text,
    idempotency_key text NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 300),
    seq             integer NOT NULL DEFAULT 1 CHECK (seq >= 1),
    phase           text NOT NULL CHECK (phase IN ('intent', 'completed')),
    -- The execution an answer was handed to (an intent's; NULL from a worker that did not say).
    execution_id    uuid,
    evidence        text CHECK (length(evidence) <= 100),
    at              timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK ((phase = 'completed') = (evidence IS NOT NULL)),
    UNIQUE (idempotency_key, seq, phase)
);
CREATE INDEX ix_daf_submission_journal_run ON daf_submission_journal (run_id);

-- Append-only: a line is never changed nor deleted, except with its job (the cascade, once
-- the job row is gone). Without its lines a job could be retried after an answer was used.
CREATE FUNCTION daf_journal_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'TRUNCATE' THEN
        RAISE EXCEPTION 'the submission journal is append-only' USING ERRCODE = 'P0001';
    END IF;
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM tracking_jobs WHERE id = OLD.run_id) THEN
            RAISE EXCEPTION 'the submission journal is append-only' USING ERRCODE = 'P0001';
        END IF;
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        RAISE EXCEPTION 'the submission journal is append-only' USING ERRCODE = 'P0001';
    END IF;
    -- A completion completes an intent of the same run.
    IF NEW.phase = 'completed' AND NOT EXISTS (
        SELECT 1 FROM daf_submission_journal i
         WHERE i.idempotency_key = NEW.idempotency_key AND i.seq = NEW.seq
           AND i.phase = 'intent' AND i.run_id = NEW.run_id) THEN
        RAISE EXCEPTION 'a completion needs its intent (key %)', NEW.idempotency_key USING ERRCODE = 'P0001';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER daf_journal_append_only BEFORE INSERT OR UPDATE OR DELETE ON daf_submission_journal
    FOR EACH ROW EXECUTE FUNCTION daf_journal_guard();
CREATE TRIGGER daf_journal_no_truncate BEFORE TRUNCATE ON daf_submission_journal
    FOR EACH STATEMENT EXECUTE FUNCTION daf_journal_guard();

-- 09 §3.5: no retry once a person's answer was used in the run.
CREATE FUNCTION daf_retry_allowed(job uuid) RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT NOT EXISTS (SELECT 1 FROM daf_submission_journal WHERE run_id = job)
$$;

-- ----------------------------------------------------------------------------- run state

-- The run state a status means for the courier-tracking task. QUEUED is the queue stage,
-- except right after a person's answer: then the lookup goes on with it.
CREATE FUNCTION daf_courier_run_state(old_status execution_status, old_state text,
                                      new_status execution_status, class error_class)
RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE new_status
        WHEN 'PENDING' THEN 'created'
        WHEN 'QUEUED' THEN CASE
            WHEN old_status IN ('WAITING_FOR_OTP', 'WAITING_FOR_CAPTCHA') THEN 'running:lookup'
            WHEN old_status = 'QUEUED' THEN old_state
            ELSE 'running:queue' END
        WHEN 'PROCESSING' THEN 'running:lookup'
        WHEN 'WAITING_FOR_OTP' THEN 'waiting_input:lookup'
        WHEN 'WAITING_FOR_CAPTCHA' THEN 'waiting_input:lookup'
        WHEN 'RETRYING' THEN 'running:queue'
        WHEN 'COMPLETED' THEN 'complete'
        WHEN 'CANCELLED' THEN 'cleared'
        ELSE CASE
            -- The code's own route, else (an AMBIGUOUS_ code without one) the AMBIGUOUS_* route.
            WHEN COALESCE(
                    (SELECT r.disposition FROM daf_routes r
                      WHERE r.task_id = 'courier-tracking' AND r.code = COALESCE(class::text, 'UNKNOWN')),
                    (SELECT r.disposition FROM daf_routes r
                      WHERE r.task_id = 'courier-tracking' AND r.code = 'AMBIGUOUS_*'
                        AND class::text LIKE 'AMBIGUOUS\_%')) = 'agent'
                THEN 'agent_review_required'
            ELSE 'ended_external:' || COALESCE(class::text, 'UNKNOWN') END
        END
$$;

-- The table key of a state: every ended_external:<code> is ended_external:*.
CREATE FUNCTION daf_state_key(state text) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN state LIKE 'ended\_external:%' THEN 'ended_external:*' ELSE state END
$$;

CREATE FUNCTION daf_job_transition() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_from text;
    v_allowed  boolean;
    v_guard    text;
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.status = OLD.status THEN
        -- Nothing moved: the state stays what it was, whatever the statement wrote.
        NEW.run_state := OLD.run_state;
        RETURN NEW;
    END IF;
    v_from := CASE WHEN TG_OP = 'INSERT' THEN 'created' ELSE OLD.run_state END;
    NEW.run_state := daf_courier_run_state(
        CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE OLD.status END,
        v_from, NEW.status, NEW.last_error_class);
    -- 09 §3.5, at every retry whatever the states: no retry once an answer was used.
    IF NEW.status = 'RETRYING' AND NOT daf_retry_allowed(NEW.id) THEN
        RAISE EXCEPTION 'DAF: job % may not be retried: a person''s answer was used in it', NEW.id
            USING ERRCODE = 'P0001';
    END IF;
    IF daf_state_key(NEW.run_state) = daf_state_key(v_from) THEN
        RETURN NEW;
    END IF;
    SELECT true, t.guard INTO v_allowed, v_guard FROM daf_run_transitions t
     WHERE t.task_id = 'courier-tracking'
       AND t.from_state = daf_state_key(v_from) AND t.to_state = daf_state_key(NEW.run_state);
    IF v_allowed IS NULL THEN
        RAISE EXCEPTION 'DAF: invalid transition % -> % for job % (status % -> %)',
            v_from, NEW.run_state, NEW.id,
            CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE OLD.status END, NEW.status
            USING ERRCODE = 'P0001';
    END IF;
    IF v_guard = 'retry_allowed' AND NOT daf_retry_allowed(NEW.id) THEN
        RAISE EXCEPTION 'DAF: transition % -> % for job % needs a retry, which is not allowed',
            v_from, NEW.run_state, NEW.id USING ERRCODE = 'P0001';
    END IF;
    -- receipts_and_cleanup is checked at commit (daf_job_receipt below). A guard this
    -- trigger does not implement is refused rather than passed unchecked.
    IF v_guard IS NOT NULL AND v_guard NOT IN ('retry_allowed', 'receipts_and_cleanup') THEN
        RAISE EXCEPTION 'DAF: transition % -> % for job % needs guard %, which is not implemented',
            v_from, NEW.run_state, NEW.id, v_guard USING ERRCODE = 'P0001';
    END IF;
    RETURN NEW;
END $$;

-- 09 §3.2: complete only with a receipt. At commit the job (if still COMPLETED) has its
-- attempt closed by the worker's result, with the accepted execution and an answer.
CREATE FUNCTION daf_job_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM tracking_jobs j WHERE j.id = NEW.id AND j.status = 'COMPLETED')
       AND NOT EXISTS (
           SELECT 1 FROM tracking_jobs j
             JOIN job_attempts a ON a.job_id = j.id AND a.attempt = j.attempt
            WHERE j.id = NEW.id AND a.closed_at IS NOT NULL AND a.closed_by = 'result'
              AND a.accepted_execution_id IS NOT NULL AND a.outcome IN ('SUCCESS', 'NOT_FOUND')) THEN
        RAISE EXCEPTION 'DAF: job % is COMPLETED without a receipt (an accepted result of its attempt)', NEW.id
            USING ERRCODE = 'P0001';
    END IF;
    RETURN NULL;
END $$;

ALTER TABLE tracking_jobs ADD COLUMN run_state text;

-- Existing jobs: their state as the function above would have recorded it. A job queued
-- again after its answer (QUEUED with an answered challenge of this attempt) is in the lookup.
UPDATE tracking_jobs j SET run_state = CASE
        WHEN j.status = 'QUEUED' AND EXISTS (
            SELECT 1 FROM human_interventions i
             WHERE i.job_id = j.id AND i.attempt = j.attempt AND i.status = 'answered')
            THEN 'running:lookup'
        ELSE daf_courier_run_state(NULL, NULL, j.status, j.last_error_class) END;

ALTER TABLE tracking_jobs ALTER COLUMN run_state SET NOT NULL;
ALTER TABLE tracking_jobs ADD CONSTRAINT ck_tracking_jobs_run_state CHECK (
    run_state IN ('created', 'running:queue', 'running:lookup', 'waiting_input:lookup', 'complete',
                  'cleared', 'agent_review_required')
    OR run_state ~ '^ended_external:[A-Z][A-Z0-9_]*$');

-- Also on a write of run_state alone, so the column cannot be set by hand.
CREATE TRIGGER daf_job_transition BEFORE INSERT OR UPDATE OF status, run_state ON tracking_jobs
    FOR EACH ROW EXECUTE FUNCTION daf_job_transition();
CREATE CONSTRAINT TRIGGER daf_job_receipt AFTER INSERT OR UPDATE OF status ON tracking_jobs
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (NEW.status = 'COMPLETED') EXECUTE FUNCTION daf_job_receipt();

-- The exception category of the new code (13 record 5): a person's answer is involved.
CREATE OR REPLACE FUNCTION telemetry_category(code text) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE
        WHEN code IN ('NETWORK_TIMEOUT', 'NETWORK_CONNECT', 'HTTP_5XX', 'RATE_LIMITED', 'BLOCKED') THEN 'external'
        WHEN code IN ('AUTH_INVALID', 'AUTH_EXPIRED') THEN 'operator'
        WHEN code IN ('PARSE_ERROR', 'SCHEMA_DRIFT', 'ADAPTER_TIMEOUT', 'INTERNAL') THEN 'program'
        WHEN code IN ('DELIVERY_LIMIT_EXCEEDED', 'QUEUE_WAIT_EXCEEDED', 'WORKER_LOST') THEN 'platform'
        WHEN code IN ('SESSION_LOST', 'INTERVENTION_EXPIRED', 'CHALLENGE_LIMIT_EXCEEDED', 'AMBIGUOUS_LOOKUP') THEN 'input'
        ELSE 'unknown' END
$$;
