-- DAF Phase 5 (M10): the operator's hold before a result is shown (09 §9). A platform admin
-- arms a hold on one job (its launch); when the worker's result arrives it is kept here, not
-- applied, until the admin continues (the result is applied and shown) or aborts, or the hold
-- runs out (nothing is shown; the job ends without a wake).
CREATE TABLE daf_holds (
    job_id         uuid PRIMARY KEY REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    hold_point     text NOT NULL CHECK (hold_point ~ '^[a-z][a-z0-9_]{0,63}$'),
    hold_ms        integer NOT NULL CHECK (hold_ms BETWEEN 1000 AND 1800000),
    -- armed: waiting for the result; held: the result waits for a decision; continued,
    -- aborted, timeout: decided; disarmed: the run ended before it reached the hold point.
    state          text NOT NULL DEFAULT 'armed'
                   CHECK (state IN ('armed', 'held', 'continued', 'aborted', 'timeout', 'disarmed')),
    armed_by       uuid NOT NULL,
    armed_at       timestamptz NOT NULL DEFAULT clock_timestamp(),
    -- Set when held: the decision must name this nonce (it binds a decision to this hold).
    nonce          uuid,
    held_at        timestamptz,
    deadline_at    timestamptz,
    -- The worker's result message, exactly as it came; applied on continue, then cleared.
    result         bytea,
    decided_by     uuid,
    decided_at     timestamptz,
    CHECK ((state = 'armed') = (held_at IS NULL) OR state = 'disarmed'),
    CHECK (state <> 'held' OR (nonce IS NOT NULL AND deadline_at IS NOT NULL AND result IS NOT NULL))
);
CREATE INDEX ix_daf_holds_open ON daf_holds (state) WHERE state IN ('armed', 'held', 'continued');

ALTER TABLE tracking_jobs DROP CONSTRAINT ck_tracking_jobs_run_state;
ALTER TABLE tracking_jobs ADD CONSTRAINT ck_tracking_jobs_run_state CHECK (
    run_state IN ('created', 'running:queue', 'running:lookup', 'waiting_input:lookup', 'complete',
                  'cleared', 'agent_review_required', 'held_aborted', 'held_timeout')
    OR run_state ~ '^ended_external:[A-Z][A-Z0-9_]*$'
    OR run_state ~ '^held:[a-z][a-z0-9_]*$');

-- The transitions the hold adds (the manifest's generated table; a test compares them).
INSERT INTO daf_run_transitions (task_id, from_state, to_state, guard) VALUES
    ('courier-tracking', 'created', 'held:before_delivery', NULL),
    ('courier-tracking', 'held:before_delivery', 'agent_review_required', NULL),
    ('courier-tracking', 'held:before_delivery', 'cleared', NULL),
    ('courier-tracking', 'held:before_delivery', 'complete', 'receipts_and_cleanup'),
    ('courier-tracking', 'held:before_delivery', 'ended_external:*', NULL),
    ('courier-tracking', 'held:before_delivery', 'held_aborted', 'nothing_delivered'),
    ('courier-tracking', 'held:before_delivery', 'held_timeout', 'nothing_delivered'),
    ('courier-tracking', 'running:lookup', 'held:before_delivery', NULL),
    ('courier-tracking', 'running:queue', 'held:before_delivery', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'held:before_delivery', NULL);

-- Entering a hold leaves the status as it is (the worker's result is not applied yet), so
-- the state is written alone; only with the job's hold row in `held` (never by hand). A job
-- that leaves a hold without its result (CANCELLED) records why: aborted or timed out.
CREATE OR REPLACE FUNCTION daf_job_transition() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_from text;
    v_allowed  boolean;
    v_guard    text;
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.status = OLD.status THEN
        IF NEW.run_state IS DISTINCT FROM OLD.run_state AND NEW.run_state LIKE 'held:%'
           AND OLD.run_state NOT LIKE 'held:%'
           AND EXISTS (SELECT 1 FROM daf_holds h
                        WHERE h.job_id = NEW.id AND h.state = 'held'
                          AND 'held:' || h.hold_point = NEW.run_state) THEN
            IF NOT EXISTS (SELECT 1 FROM daf_run_transitions t
                            WHERE t.task_id = 'courier-tracking'
                              AND t.from_state = OLD.run_state AND t.to_state = NEW.run_state) THEN
                RAISE EXCEPTION 'DAF: invalid transition % -> % for job %',
                    OLD.run_state, NEW.run_state, NEW.id USING ERRCODE = 'P0001';
            END IF;
            RETURN NEW;
        END IF;
        -- Nothing moved: the state stays what it was, whatever the statement wrote.
        NEW.run_state := OLD.run_state;
        RETURN NEW;
    END IF;
    v_from := CASE WHEN TG_OP = 'INSERT' THEN 'created' ELSE OLD.run_state END;
    NEW.run_state := daf_courier_run_state(
        CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE OLD.status END,
        v_from, NEW.status, NEW.last_error_class);
    IF v_from LIKE 'held:%' AND NEW.status = 'CANCELLED' THEN
        NEW.run_state := CASE WHEN EXISTS (SELECT 1 FROM daf_holds h
                                            WHERE h.job_id = NEW.id AND h.state = 'aborted')
                              THEN 'held_aborted' ELSE 'held_timeout' END;
    END IF;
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
    -- nothing_delivered: a hold ends undelivered only while its result was never applied.
    IF v_guard = 'nothing_delivered' AND EXISTS (
        SELECT 1 FROM daf_holds h WHERE h.job_id = NEW.id AND h.state = 'continued') THEN
        RAISE EXCEPTION 'DAF: transition % -> % for job %: its result was already applied',
            v_from, NEW.run_state, NEW.id USING ERRCODE = 'P0001';
    END IF;
    -- receipts_and_cleanup is checked at commit (daf_job_receipt). A guard this trigger does
    -- not implement is refused rather than passed unchecked.
    IF v_guard IS NOT NULL
       AND v_guard NOT IN ('retry_allowed', 'receipts_and_cleanup', 'nothing_delivered') THEN
        RAISE EXCEPTION 'DAF: transition % -> % for job % needs guard %, which is not implemented',
            v_from, NEW.run_state, NEW.id, v_guard USING ERRCODE = 'P0001';
    END IF;
    RETURN NEW;
END $$;
