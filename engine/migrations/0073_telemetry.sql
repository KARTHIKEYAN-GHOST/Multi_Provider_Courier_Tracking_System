-- Telemetry first (DAF v3 chapter 13, milestone M0c).
--
-- Events are the truth; summaries are derived from them. Every change of a lookup's state (a
-- tracking job is one run of the courier-tracking task) appends a registered event, written by
-- the triggers below in the SAME transaction as the change itself: an event exists exactly when
-- its change committed, and no code path can forget one. The registry of event types and fields
-- is contracts/telemetry/v1/registry.json; these triggers write only fields it lists, all of them
-- labels, numbers, ids and timestamps (never a tracking number, an answer, a prompt or an error
-- text). engine/tests/telemetry.rs checks every event they produce against the registry.
--
-- Writers and their counters: "controller" (job and attempt changes) numbers its events per run
-- under the job's row lock, which every such change already holds; "input-hook" (challenge
-- changes) numbers its own. So the triggers add no lock order the code did not already have.
--
-- Telemetry never breaks the change it describes: a trigger that fails records the failure in
-- telemetry_write_failures ("collector_failed") and lets the change commit. A run that started
-- before this migration is not recorded at all (it has no run.started).

-- The append-only event log. `event` is the full envelope; exports serialize it canonically.
CREATE TABLE telemetry_events (
    id       uuid PRIMARY KEY,
    run_id   uuid,                                   -- NULL for an event outside a run
    writer   text NOT NULL,
    seq      bigint NOT NULL CHECK (seq >= 1),
    at       timestamptz NOT NULL,
    mono_ms  bigint CHECK (mono_ms >= 0),
    type     text NOT NULL,
    event    jsonb NOT NULL CHECK (octet_length(event::text) <= 8192),
    UNIQUE NULLS NOT DISTINCT (run_id, writer, seq)
);
CREATE INDEX ix_telemetry_events_run ON telemetry_events (run_id, mono_ms, writer, seq) WHERE run_id IS NOT NULL;
CREATE INDEX ix_telemetry_events_type ON telemetry_events (type, at);
-- Events outside a run, oldest first (their retention).
CREATE INDEX ix_telemetry_events_system ON telemetry_events (at, id) WHERE run_id IS NULL;

-- Per run and writer, the last sequence number used. The nil UUID stands for "no run".
CREATE TABLE telemetry_seq (
    run_key   uuid NOT NULL,
    writer    text NOT NULL,
    last_seq  bigint NOT NULL CHECK (last_seq >= 1),
    PRIMARY KEY (run_key, writer)
);

-- What the controller needs to know about a run between two of its events: when it started
-- (monoMs counts from there), the stage it is in and since when, and whether it has ended.
-- A pointer, rewritten in place; the history is in telemetry_events.
CREATE TABLE telemetry_runs (
    run_id            uuid PRIMARY KEY,
    started_at        timestamptz NOT NULL,
    stage             text,
    stage_started_at  timestamptz,
    stage_attempt     integer,
    last_ended_stage  text,
    ended_at          timestamptz,
    ended_txid        bigint       -- the transaction that ended the run (see run_is_open)
);
CREATE INDEX ix_telemetry_runs_ended ON telemetry_runs (ended_at) WHERE ended_at IS NOT NULL;

-- A telemetry write that failed (the change it described still committed): counted as
-- collector_failed by `telemetry verify`; tests assert there are none.
CREATE TABLE telemetry_write_failures (
    id         bigserial PRIMARY KEY,
    at         timestamptz NOT NULL DEFAULT clock_timestamp(),
    run_id     uuid,
    source     text NOT NULL,
    sqlstate   text NOT NULL
);

-- The run summary (record 1), written once by the reducer when the run has ended; `summary`
-- holds the exact canonical bytes, so a re-derivation can be compared byte for byte.
CREATE TABLE run_summaries (
    run_id      uuid PRIMARY KEY,
    summary     text NOT NULL,
    digest      text NOT NULL CHECK (digest ~ '^sha256:[0-9a-f]{64}$'),
    written_at  timestamptz NOT NULL DEFAULT now()
);

-- The cross-run index ledgers (index/<kind>.jsonl): one line per record, appended once, kept
-- indefinitely and values-free by construction.
CREATE TABLE telemetry_index (
    kind         text NOT NULL CHECK (kind IN ('runs', 'env', 'privacy', 'agent-sessions')),
    record_key   text NOT NULL CHECK (char_length(record_key) BETWEEN 1 AND 100),
    line         text NOT NULL CHECK (octet_length(line) <= 4095),
    appended_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (kind, record_key)
);

-- Agent sessions (record 7): one row per model session, written by the usage collector from the
-- model host's own accounting. Token counts and the model only; money is computed at report
-- time from contracts/telemetry/price-table.json.
CREATE TABLE agent_sessions (
    session_ref     uuid PRIMARY KEY,
    purpose         text NOT NULL CHECK (purpose IN ('recording', 'synthesis', 'exploration', 'audit',
                        'recovery_finish', 'diagnose_fix', 'candidate_proposal', 'report')),
    repair_task_id  uuid REFERENCES repair_tasks (id) ON DELETE SET NULL,
    run_id          uuid,
    model           text CHECK (model ~ '^[A-Za-z0-9][A-Za-z0-9_.:/+-]{0,99}$'),
    tokens_in       bigint NOT NULL DEFAULT 0 CHECK (tokens_in >= 0),
    tokens_out      bigint NOT NULL DEFAULT 0 CHECK (tokens_out >= 0),
    cache_read      bigint CHECK (cache_read >= 0),
    cache_write     bigint CHECK (cache_write >= 0),
    reports         integer NOT NULL DEFAULT 0 CHECK (reports >= 0),
    usage_source    text NOT NULL CHECK (usage_source IN ('host_accounting', 'transcript_metadata', 'missing')),
    started_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    ended_at        timestamptz,
    outcome         text CHECK (outcome IN ('delivered', 'parked', 'fix_activated', 'no_fix',
                        'script_written', 'failed'))
);
CREATE INDEX ix_agent_sessions_task ON agent_sessions (repair_task_id) WHERE repair_task_id IS NOT NULL;
CREATE INDEX ix_agent_sessions_run ON agent_sessions (run_id) WHERE run_id IS NOT NULL;

-- History is append-only: no UPDATE ever, and DELETE only by the retention job, which marks its
-- own transaction (SET LOCAL daf.retention = 'on').
CREATE FUNCTION telemetry_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('daf.retention', true) = 'on' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION '% is append-only (% refused)', TG_TABLE_NAME, TG_OP
        USING ERRCODE = 'insufficient_privilege';
END $$;
CREATE TRIGGER telemetry_events_append_only BEFORE UPDATE OR DELETE ON telemetry_events
    FOR EACH ROW EXECUTE FUNCTION telemetry_append_only();
CREATE TRIGGER telemetry_events_no_truncate BEFORE TRUNCATE ON telemetry_events
    FOR EACH STATEMENT EXECUTE FUNCTION telemetry_append_only();
CREATE TRIGGER telemetry_index_append_only BEFORE UPDATE OR DELETE ON telemetry_index
    FOR EACH ROW EXECUTE FUNCTION telemetry_append_only();
CREATE TRIGGER telemetry_index_no_truncate BEFORE TRUNCATE ON telemetry_index
    FOR EACH STATEMENT EXECUTE FUNCTION telemetry_append_only();
CREATE TRIGGER run_summaries_append_only BEFORE UPDATE OR DELETE ON run_summaries
    FOR EACH ROW EXECUTE FUNCTION telemetry_append_only();
CREATE TRIGGER run_summaries_no_truncate BEFORE TRUNCATE ON run_summaries
    FOR EACH STATEMENT EXECUTE FUNCTION telemetry_append_only();

-- ----------------------------------------------------------------------------- helpers

CREATE FUNCTION telemetry_ts(t timestamptz) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT to_char(t AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
$$;

-- Whole milliseconds from a to b, never negative.
CREATE FUNCTION telemetry_ms(a timestamptz, b timestamptz) RETURNS bigint LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN a IS NULL OR b IS NULL THEN NULL
                ELSE greatest(0, floor(extract(epoch FROM (b - a)) * 1000))::bigint END
$$;

CREATE FUNCTION telemetry_missing(reason text) RETURNS jsonb LANGUAGE sql IMMUTABLE AS $$
    SELECT jsonb_build_object('missing', reason)
$$;

-- The stage of the courier-tracking task a job status belongs to; NULL when terminal.
CREATE FUNCTION telemetry_stage_of(s execution_status) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE s
        WHEN 'PENDING' THEN 'queue'
        WHEN 'QUEUED' THEN 'queue'
        WHEN 'PROCESSING' THEN 'lookup'
        WHEN 'WAITING_FOR_OTP' THEN 'await_input'
        WHEN 'WAITING_FOR_CAPTCHA' THEN 'await_input'
        WHEN 'RETRYING' THEN 'retry_wait'
        ELSE NULL END
$$;

-- The exception category of an error code (13 record 5).
CREATE FUNCTION telemetry_category(code text) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE
        WHEN code IN ('NETWORK_TIMEOUT', 'NETWORK_CONNECT', 'HTTP_5XX', 'RATE_LIMITED', 'BLOCKED') THEN 'external'
        WHEN code IN ('AUTH_INVALID', 'AUTH_EXPIRED') THEN 'operator'
        WHEN code IN ('PARSE_ERROR', 'SCHEMA_DRIFT', 'ADAPTER_TIMEOUT', 'INTERNAL') THEN 'program'
        WHEN code IN ('DELIVERY_LIMIT_EXCEEDED', 'QUEUE_WAIT_EXCEEDED', 'WORKER_LOST') THEN 'platform'
        WHEN code IN ('SESSION_LOST', 'INTERVENTION_EXPIRED', 'CHALLENGE_LIMIT_EXCEEDED') THEN 'input'
        ELSE 'unknown' END
$$;

-- sha256:<first 12 hex> of a text.
CREATE FUNCTION telemetry_digest12(t text) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT 'sha256:' || left(encode(sha256(convert_to(t, 'UTF8')), 'hex'), 12)
$$;

-- The attempt row's id: the launch of that attempt.
CREATE FUNCTION telemetry_launch(job uuid, attempt_no integer) RETURNS uuid LANGUAGE sql STABLE AS $$
    SELECT id FROM job_attempts WHERE job_id = job AND attempt = attempt_no
$$;

-- The adapter key of a job, e.g. 'demosite'.
CREATE FUNCTION telemetry_adapter_key(job uuid) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT a.key FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id WHERE j.id = job
$$;

-- How the lookup stage reaches the courier: through a browser, or directly over HTTP.
CREATE FUNCTION telemetry_transport(job uuid) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE a.method WHEN 'browser' THEN 'browser' ELSE 'direct' END
      FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id WHERE j.id = job
$$;

-- A run takes events until it ends, and within the transaction that ended it (that transaction
-- may still close the run's challenge after run.ended). Once that transaction committed nothing
-- more is added, so a summary written afterwards can always be re-derived byte for byte.
CREATE FUNCTION telemetry_run_open(p_run uuid) RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM telemetry_runs
                    WHERE run_id = p_run
                      AND (ended_at IS NULL OR ended_txid = txid_current()))
$$;

-- Appends one event with the full envelope and returns nothing. p_run NULL: an event outside a
-- run (monoMs, launchId and attempt are then NULL too). The script digest is that of the adapter
-- version the run's latest execution reported (none yet: not_applicable); the environment digest
-- and task version come from the connection (set by the Engine on every connection it opens;
-- absent: not_supported_by_host).
CREATE FUNCTION telemetry_append(p_at timestamptz, p_run uuid, p_writer text, p_type text,
                                 p_attempt integer, p_launch uuid, p_stage text, p_transport text,
                                 p_data jsonb) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    v_started  timestamptz;
    v_seq      bigint;
    v_version  text;
    v_script   jsonb;
    v_env      text := current_setting('daf.env_digest', true);
    v_task     text := current_setting('daf.task_version', true);
    v_id       uuid := gen_random_uuid();
    v_event    jsonb;
BEGIN
    IF p_run IS NOT NULL THEN
        SELECT started_at INTO v_started FROM telemetry_runs WHERE run_id = p_run;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'telemetry: run % has no run state', p_run;
        END IF;
        IF NOT telemetry_run_open(p_run) THEN
            RAISE EXCEPTION 'telemetry: run % has ended', p_run;
        END IF;
        SELECT l.adapter_version INTO v_version
          FROM adapter_execution_logs l
         WHERE l.job_id = p_run
         ORDER BY l.created_at DESC, l.execution_id DESC LIMIT 1;
        v_script := CASE WHEN v_version IS NULL THEN telemetry_missing('not_applicable')
                         ELSE to_jsonb(telemetry_digest12(telemetry_adapter_key(p_run) || '@' || v_version)) END;
    ELSE
        v_script := telemetry_missing('not_applicable');
    END IF;
    INSERT INTO telemetry_seq AS s (run_key, writer, last_seq)
         VALUES (coalesce(p_run, '00000000-0000-0000-0000-000000000000'), p_writer, 1)
    ON CONFLICT (run_key, writer) DO UPDATE SET last_seq = s.last_seq + 1
    RETURNING last_seq INTO v_seq;
    v_event := jsonb_build_object(
        'v', 1,
        'id', v_id,
        'at', telemetry_ts(p_at),
        'monoMs', telemetry_ms(v_started, p_at),
        'writer', p_writer,
        'seq', v_seq,
        'taskId', 'courier-tracking',
        'runId', p_run,
        'launchId', p_launch,
        'lifecyclePhase', 'production',
        'scriptDigest', v_script,
        'taskVersion', CASE WHEN v_task ~ '^[A-Za-z0-9][A-Za-z0-9_.:+-]{0,63}$' THEN to_jsonb(v_task)
                            ELSE telemetry_missing('not_supported_by_host') END,
        'envDigest', CASE WHEN v_env ~ '^sha256:[0-9a-f]{12}$' THEN to_jsonb(v_env)
                          ELSE telemetry_missing('not_supported_by_host') END,
        'type', p_type,
        'stage', p_stage,
        'step', NULL,
        'attempt', p_attempt,
        'transport', p_transport,
        'data', p_data);
    INSERT INTO telemetry_events (id, run_id, writer, seq, at, mono_ms, type, event)
         VALUES (v_id, p_run, p_writer, v_seq, p_at, telemetry_ms(v_started, p_at), p_type, v_event);
END $$;

CREATE FUNCTION telemetry_failed(p_run uuid, p_source text, p_sqlstate text) RETURNS void
LANGUAGE sql AS $$
    INSERT INTO telemetry_write_failures (run_id, source, sqlstate) VALUES (p_run, p_source, p_sqlstate)
$$;

-- Ends the run: run.ended from the job's final row.
CREATE FUNCTION telemetry_end_run(p_at timestamptz, j tracking_jobs) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    v_state text := CASE
        WHEN j.status = 'COMPLETED' AND j.outcome = 'SUCCESS' THEN 'complete'
        WHEN j.status = 'COMPLETED' AND j.outcome = 'NOT_FOUND' THEN 'not_found'
        WHEN j.status = 'EXPIRED' THEN 'expired'
        WHEN j.status = 'CANCELLED' THEN 'cancelled'
        ELSE 'failed' END;
BEGIN
    PERFORM telemetry_append(p_at, j.id, 'controller', 'run.ended', j.attempt,
        telemetry_launch(j.id, j.attempt), NULL, NULL,
        jsonb_build_object(
            'finalState', v_state,
            'outcome', j.outcome::text,
            'code', CASE WHEN v_state IN ('complete', 'not_found') THEN NULL ELSE j.last_error_class::text END,
            'attempts', j.attempt,
            'challenges', j.challenge_count));
    UPDATE telemetry_runs SET ended_at = p_at, ended_txid = txid_current(),
                              stage = NULL, stage_started_at = NULL, stage_attempt = NULL
     WHERE run_id = j.id;
END $$;

-- Starts a stage of the run (the attempt row must exist: it is the launch).
CREATE FUNCTION telemetry_start_stage(p_at timestamptz, j tracking_jobs, p_stage text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    v_deadline timestamptz := CASE p_stage
        WHEN 'queue' THEN j.queue_deadline_at
        WHEN 'lookup' THEN j.execution_deadline_at
        WHEN 'await_input' THEN j.intervention_deadline_at
        WHEN 'retry_wait' THEN j.next_attempt_at END;
BEGIN
    PERFORM telemetry_append(p_at, j.id, 'controller', 'stage.started', j.attempt,
        telemetry_launch(j.id, j.attempt), p_stage,
        CASE WHEN p_stage = 'lookup' THEN telemetry_transport(j.id) END,
        jsonb_build_object('budgetMs', telemetry_ms(p_at, v_deadline)));
    UPDATE telemetry_runs SET stage = p_stage, stage_started_at = p_at, stage_attempt = j.attempt
     WHERE run_id = j.id;
END $$;

-- ----------------------------------------------------------------------------- triggers

-- A new attempt: attempt 1 starts the run; any attempt starts the stage the job is in when no
-- stage is open (a retry's queue stage starts here, once its attempt row, its launch, exists).
CREATE FUNCTION telemetry_on_attempt_insert() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_at  timestamptz := clock_timestamp();
    j     tracking_jobs;
    r     telemetry_runs;
BEGIN
    BEGIN
        SELECT * INTO j FROM tracking_jobs WHERE id = NEW.job_id;
        IF NEW.attempt = 1 AND NOT EXISTS (SELECT 1 FROM telemetry_runs WHERE run_id = NEW.job_id) THEN
            INSERT INTO telemetry_runs (run_id, started_at) VALUES (NEW.job_id, v_at);
            PERFORM telemetry_append(v_at, j.id, 'controller', 'run.started', NEW.attempt, NEW.id, NULL, NULL,
                jsonb_build_object(
                    'requestType', 'track',
                    'trigger', CASE WHEN j.trigger = 'poll' THEN 'schedule' ELSE 'api' END,
                    'jobTrigger', j.trigger::text,
                    'principal', CASE WHEN j.trigger = 'poll' THEN 'principal:scheduler' ELSE 'principal:requester' END,
                    'adapterRef', 'adapter:' || telemetry_adapter_key(j.id),
                    'commandAt', telemetry_ts(j.created_at),
                    'maxAttempts', j.max_attempts));
        END IF;
        SELECT * INTO r FROM telemetry_runs WHERE run_id = NEW.job_id FOR UPDATE;
        IF FOUND AND r.ended_at IS NULL AND r.stage IS NULL AND NEW.attempt = j.attempt
           AND telemetry_stage_of(j.status) IS NOT NULL THEN
            PERFORM telemetry_start_stage(v_at, j, telemetry_stage_of(j.status));
        END IF;
    EXCEPTION WHEN OTHERS THEN
        PERFORM telemetry_failed(NEW.job_id, 'job_attempts.insert', SQLSTATE);
    END;
    RETURN NULL;
END $$;
CREATE TRIGGER telemetry_attempt_insert AFTER INSERT ON job_attempts
    FOR EACH ROW EXECUTE FUNCTION telemetry_on_attempt_insert();

-- A job changed status (or attempt): the open stage ends, the next one starts, and a final
-- status ends the run (after the attempt closes, when it is still open: see below).
CREATE FUNCTION telemetry_on_job_update() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_at       timestamptz := clock_timestamp();
    r          telemetry_runs;
    v_next     text := telemetry_stage_of(NEW.status);
    v_outcome  text;
BEGIN
    BEGIN
        SELECT * INTO r FROM telemetry_runs WHERE run_id = NEW.id FOR UPDATE;
        IF NOT FOUND OR r.ended_at IS NOT NULL THEN
            RETURN NULL;
        END IF;
        IF r.stage IS NOT NULL AND (r.stage IS DISTINCT FROM v_next OR r.stage_attempt IS DISTINCT FROM NEW.attempt) THEN
            v_outcome := CASE
                WHEN NEW.status = 'RETRYING' THEN 'retry'
                WHEN NEW.status IN ('FAILED', 'EXPIRED') THEN 'exception'
                WHEN NEW.status = 'COMPLETED' AND NEW.outcome = 'FAILURE' THEN 'exception'
                WHEN NEW.status = 'CANCELLED' THEN 'skipped'
                ELSE 'ok' END;
            PERFORM telemetry_append(v_at, NEW.id, 'controller', 'stage.ended', r.stage_attempt,
                telemetry_launch(NEW.id, r.stage_attempt), r.stage,
                CASE WHEN r.stage = 'lookup' THEN telemetry_transport(NEW.id) END,
                jsonb_build_object(
                    'durMs', telemetry_ms(r.stage_started_at, v_at),
                    'waitKind', CASE r.stage WHEN 'await_input' THEN 'human' WHEN 'retry_wait' THEN 'backoff' ELSE 'none' END,
                    'outcome', v_outcome,
                    'code', CASE WHEN v_outcome IN ('retry', 'exception') THEN NEW.last_error_class::text END));
            UPDATE telemetry_runs SET stage = NULL, stage_started_at = NULL, stage_attempt = NULL,
                                      last_ended_stage = r.stage
             WHERE run_id = NEW.id;
            r.stage := NULL;
        END IF;
        IF v_next IS NOT NULL AND r.stage IS NULL AND telemetry_launch(NEW.id, NEW.attempt) IS NOT NULL THEN
            PERFORM telemetry_start_stage(v_at, NEW, v_next);
        END IF;
        IF v_next IS NULL THEN
            -- Final. While the attempt is still open, its closing (same transaction, next
            -- statement) ends the run, so the exception it records comes before run.ended.
            IF NOT EXISTS (SELECT 1 FROM job_attempts
                            WHERE job_id = NEW.id AND attempt = NEW.attempt AND closed_at IS NULL) THEN
                PERFORM telemetry_end_run(v_at, NEW);
            END IF;
        END IF;
    EXCEPTION WHEN OTHERS THEN
        PERFORM telemetry_failed(NEW.id, 'tracking_jobs.update', SQLSTATE);
    END;
    RETURN NULL;
END $$;
CREATE TRIGGER telemetry_job_update AFTER UPDATE ON tracking_jobs
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status OR OLD.attempt IS DISTINCT FROM NEW.attempt)
    EXECUTE FUNCTION telemetry_on_job_update();

-- An attempt closed: a failure is an exception; a final job ends its run.
CREATE FUNCTION telemetry_on_attempt_close() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_at    timestamptz := clock_timestamp();
    r       telemetry_runs;
    j       tracking_jobs;
    v_code  text;
    v_stage text;
BEGIN
    BEGIN
        SELECT * INTO r FROM telemetry_runs WHERE run_id = NEW.job_id FOR UPDATE;
        IF NOT FOUND OR r.ended_at IS NOT NULL THEN
            RETURN NULL;
        END IF;
        SELECT * INTO j FROM tracking_jobs WHERE id = NEW.job_id;
        IF NEW.error_class IS NOT NULL OR NEW.outcome = 'FAILURE' THEN
            v_code := coalesce(NEW.error_class::text, 'UNKNOWN');
            v_stage := r.last_ended_stage;
            PERFORM telemetry_append(v_at, NEW.job_id, 'controller', 'exception.raised', NEW.attempt, NEW.id,
                NULL, NULL,
                jsonb_build_object(
                    'code', v_code,
                    'stage', v_stage,
                    'category', telemetry_category(v_code),
                    'fingerprint', telemetry_digest12(v_code || '|' || coalesce(v_stage, '-') || '|'
                                                      || coalesce(telemetry_adapter_key(NEW.job_id), '-')),
                    'closedBy', coalesce(NEW.closed_by::text, 'engine'),
                    'route', CASE WHEN telemetry_stage_of(j.status) IS NULL THEN 'terminal' ELSE 'retry' END));
        END IF;
        IF telemetry_stage_of(j.status) IS NULL AND j.attempt = NEW.attempt THEN
            PERFORM telemetry_end_run(v_at, j);
        END IF;
    EXCEPTION WHEN OTHERS THEN
        PERFORM telemetry_failed(NEW.job_id, 'job_attempts.close', SQLSTATE);
    END;
    RETURN NULL;
END $$;
CREATE TRIGGER telemetry_attempt_close AFTER UPDATE ON job_attempts
    FOR EACH ROW WHEN (OLD.closed_at IS NULL AND NEW.closed_at IS NOT NULL)
    EXECUTE FUNCTION telemetry_on_attempt_close();

-- A challenge of a lookup (never its prompt, image or answer): prompted, answered, refused at
-- submission, rejected by the site, consumed, or closed. Build questions (no job) are not part
-- of a lookup run.
CREATE FUNCTION telemetry_on_intervention() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_at      timestamptz := clock_timestamp();
    v_launch  uuid;
    v_base    jsonb;
BEGIN
    BEGIN
        IF NOT telemetry_run_open(NEW.job_id) THEN
            RETURN NULL;
        END IF;
        v_launch := telemetry_launch(NEW.job_id, NEW.attempt);
        v_base := jsonb_build_object('inputKind', NEW.kind, 'interventionRef', NEW.id);
        IF TG_OP = 'INSERT' THEN
            PERFORM telemetry_append(v_at, NEW.job_id, 'input-hook', 'input.prompted', NEW.attempt, v_launch,
                NULL, NULL, v_base || jsonb_build_object(
                    'sequence', NEW.sequence,
                    'expiresInMs', telemetry_ms(NEW.created_at, NEW.expires_at)));
            RETURN NULL;
        END IF;
        IF NEW.submit_failures > OLD.submit_failures THEN
            PERFORM telemetry_append(v_at, NEW.job_id, 'input-hook', 'input.rejected', NEW.attempt, v_launch,
                NULL, NULL, v_base || jsonb_build_object('rejectReason', 'refused_at_submit'));
        END IF;
        IF NEW.status IS DISTINCT FROM OLD.status THEN
            IF NEW.status = 'answered' THEN
                PERFORM telemetry_append(v_at, NEW.job_id, 'input-hook', 'input.received', NEW.attempt, v_launch,
                    NULL, NULL, v_base || jsonb_build_object(
                        'ageAtSubmitMs', telemetry_ms(NEW.created_at, coalesce(NEW.answered_at, v_at))));
            ELSIF NEW.status = 'rejected' THEN
                PERFORM telemetry_append(v_at, NEW.job_id, 'input-hook', 'input.rejected', NEW.attempt, v_launch,
                    NULL, NULL, v_base || jsonb_build_object('rejectReason', 'rejected_by_site'));
            ELSIF NEW.status = 'completed' THEN
                PERFORM telemetry_append(v_at, NEW.job_id, 'input-hook', 'input.consumed', NEW.attempt, v_launch,
                    NULL, NULL, v_base || jsonb_build_object('challengeAgeMs', telemetry_ms(NEW.created_at, v_at)));
            ELSIF NEW.status IN ('expired', 'closed') THEN
                PERFORM telemetry_append(v_at, NEW.job_id, 'input-hook', 'input.closed', NEW.attempt, v_launch,
                    NULL, NULL, v_base || jsonb_build_object('reason', NEW.status));
            END IF;
        END IF;
    EXCEPTION WHEN OTHERS THEN
        PERFORM telemetry_failed(NEW.job_id, 'human_interventions.' || lower(TG_OP), SQLSTATE);
    END;
    RETURN NULL;
END $$;
CREATE TRIGGER telemetry_intervention_insert AFTER INSERT ON human_interventions
    FOR EACH ROW WHEN (NEW.job_id IS NOT NULL)
    EXECUTE FUNCTION telemetry_on_intervention();
CREATE TRIGGER telemetry_intervention_update AFTER UPDATE ON human_interventions
    FOR EACH ROW WHEN (NEW.job_id IS NOT NULL
                       AND (OLD.status IS DISTINCT FROM NEW.status OR NEW.submit_failures > OLD.submit_failures))
    EXECUTE FUNCTION telemetry_on_intervention();

-- An agent session ends when its claim does: the task leaves "running" (published, failed, or
-- back to pending) or is claimed again under a new token (the old claim went stale). The
-- outcome is what the task became; a repair's published fix still waits for review, so it is
-- "script_written", not "fix_activated".
CREATE FUNCTION telemetry_on_repair_task() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    BEGIN
        UPDATE agent_sessions
           SET ended_at = clock_timestamp(), updated_at = clock_timestamp(),
               outcome = CASE NEW.status WHEN 'published' THEN 'script_written'
                                         WHEN 'failed' THEN 'failed'
                                         ELSE 'parked' END
         WHERE session_ref = OLD.claim_token AND ended_at IS NULL;
    EXCEPTION WHEN OTHERS THEN
        PERFORM telemetry_failed(NULL, 'repair_task', SQLSTATE);
    END;
    RETURN NULL;
END $$;
CREATE TRIGGER telemetry_repair_task AFTER UPDATE ON repair_tasks
    FOR EACH ROW
    WHEN (OLD.claim_token IS NOT NULL
          AND (OLD.claim_token IS DISTINCT FROM NEW.claim_token OR NEW.status <> 'running'))
    EXECUTE FUNCTION telemetry_on_repair_task();
