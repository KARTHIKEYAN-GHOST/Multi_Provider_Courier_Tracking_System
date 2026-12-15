-- DAF Phase 11: the records the telemetry spec still lacked (13 §4).
--
-- 1. Index ledgers (13 §2: `index/<kind>.jsonl`): handoffs closed, repair records, transport
--    attempts, lifecycle changes, operator actions, deliveries and acceptances. The monitor
--    writes each line once, keyed by its record; lines are kept indefinitely.
DO $$
DECLARE
    name text;
BEGIN
    SELECT c.conname INTO STRICT name FROM pg_constraint c
     WHERE c.conrelid = 'telemetry_index'::regclass AND c.contype = 'c'
       AND pg_get_constraintdef(c.oid) LIKE '%agent-sessions%';
    EXECUTE format('ALTER TABLE telemetry_index DROP CONSTRAINT %I', name);
END $$;
ALTER TABLE telemetry_index ADD CONSTRAINT telemetry_index_kind_check CHECK (kind IN (
    'runs', 'env', 'privacy', 'agent-sessions', 'handoffs', 'repairs', 'transport', 'lifecycle',
    'operator', 'deliveries', 'acceptance'));

-- 2. An exception says whether the session could still be used, whether the run had passed its
--    irreversible step, and the courier's last good run (13 record 5). The worker closes every
--    session when its attempt ends (task.json cleanup runOn), so no session outlives one.
CREATE INDEX ix_tracking_jobs_adapter_good ON tracking_jobs (adapter_id, completed_at DESC)
    WHERE status = 'COMPLETED' AND outcome = 'SUCCESS';

CREATE OR REPLACE FUNCTION telemetry_on_attempt_close() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_at    timestamptz := clock_timestamp();
    r       telemetry_runs;
    j       tracking_jobs;
    v_code  text;
    v_stage text;
    v_good  uuid;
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
            SELECT g.id INTO v_good FROM tracking_jobs g
             WHERE g.adapter_id = j.adapter_id AND g.status = 'COMPLETED' AND g.outcome = 'SUCCESS'
               AND g.id <> j.id AND g.completed_at > v_at - interval '60 days'
             ORDER BY g.completed_at DESC LIMIT 1;
            PERFORM telemetry_append(v_at, NEW.job_id, 'controller', 'exception.raised', NEW.attempt, NEW.id,
                NULL, NULL,
                jsonb_build_object(
                    'code', v_code,
                    'stage', v_stage,
                    'category', telemetry_category(v_code),
                    'fingerprint', telemetry_digest12(v_code || '|' || coalesce(v_stage, '-') || '|'
                                                      || coalesce(telemetry_adapter_key(NEW.job_id), '-')),
                    'closedBy', coalesce(NEW.closed_by::text, 'engine'),
                    'route', CASE WHEN telemetry_stage_of(j.status) IS NULL THEN 'terminal' ELSE 'retry' END,
                    'sessionUsable', false,
                    'checkpoint', CASE WHEN EXISTS (
                            SELECT 1 FROM human_interventions h
                             WHERE h.job_id = NEW.job_id AND h.attempt = NEW.attempt
                               AND h.status IN ('completed', 'rejected'))
                        THEN 'after_irreversible' ELSE 'before_irreversible' END,
                    'lastGoodRunId', v_good));
        END IF;
        IF telemetry_stage_of(j.status) IS NULL AND j.attempt = NEW.attempt THEN
            PERFORM telemetry_end_run(v_at, j);
        END IF;
    EXCEPTION WHEN OTHERS THEN
        PERFORM telemetry_failed(NEW.job_id, 'job_attempts.close', SQLSTATE);
    END;
    RETURN NULL;
END $$;

-- 3. A run's end names its cleanup evidence (13 record 1 `cleanup`; 09 §4.3: `complete` only
--    with cleanup evidence): the last attempt's, as the worker reported it.
CREATE OR REPLACE FUNCTION telemetry_end_run(p_at timestamptz, j tracking_jobs) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    v_state text := CASE
        WHEN j.status = 'COMPLETED' AND j.outcome = 'SUCCESS' THEN 'complete'
        WHEN j.status = 'COMPLETED' AND j.outcome = 'NOT_FOUND' THEN 'not_found'
        WHEN j.status = 'EXPIRED' THEN 'expired'
        WHEN j.status = 'CANCELLED' THEN 'cancelled'
        ELSE 'failed' END;
    v_cleanup text;
BEGIN
    SELECT l.metrics->>'cleanup' INTO v_cleanup FROM adapter_execution_logs l
     WHERE l.job_id = j.id AND l.attempt = j.attempt AND l.finished_at IS NOT NULL
     ORDER BY l.finished_at DESC LIMIT 1;
    PERFORM telemetry_append(p_at, j.id, 'controller', 'run.ended', j.attempt,
        telemetry_launch(j.id, j.attempt), NULL, NULL,
        jsonb_build_object(
            'finalState', v_state,
            'outcome', j.outcome::text,
            'code', CASE WHEN v_state IN ('complete', 'not_found') THEN NULL ELSE j.last_error_class::text END,
            'attempts', j.attempt,
            'challenges', j.challenge_count,
            'cleanup', CASE WHEN v_cleanup IN ('logout_verified', 'resource_closed', 'external_expiry', 'unknown')
                            THEN to_jsonb(v_cleanup) ELSE telemetry_missing('not_applicable') END));
    UPDATE telemetry_runs SET ended_at = p_at, ended_txid = txid_current(),
                              stage = NULL, stage_started_at = NULL, stage_attempt = NULL
     WHERE run_id = j.id;
END $$;

-- 4. The nightly verify (13 §2, C11): one row a day, claimed by the Engine that runs it, with
--    the counts it found (never an event's content). Corruption tells the operator.
CREATE TABLE telemetry_verify_runs (
    day          date PRIMARY KEY,
    started_at   timestamptz NOT NULL DEFAULT clock_timestamp(),
    finished_at  timestamptz,
    corrupt      boolean,
    counts       jsonb CHECK (counts IS NULL OR (jsonb_typeof(counts) = 'object'
                                                 AND octet_length(counts::text) <= 2048))
);

-- 5. An endpoint's run aggregate has its timing and answer size (13 record 14: p50Ms, maxMs,
--    respBytesP50), from the journal's dur_ms and resp_bytes. NULL: the journal did not say.
ALTER TABLE daf_endpoint_runs
    ADD COLUMN p50_ms integer CHECK (p50_ms >= 0),
    ADD COLUMN max_ms integer CHECK (max_ms >= 0),
    ADD COLUMN resp_bytes_p50 bigint CHECK (resp_bytes_p50 >= 0);

-- 6. The ledgers read each source over a short recent window, through these indexes.
CREATE INDEX ix_run_summaries_written ON run_summaries (written_at);
CREATE INDEX ix_tracking_jobs_completed_good ON tracking_jobs (completed_at)
    WHERE status = 'COMPLETED' AND outcome = 'SUCCESS';
CREATE INDEX ix_daf_handoffs_at ON daf_handoffs (at);
CREATE INDEX ix_daf_repair_records_created ON daf_repair_records (created_at);
CREATE INDEX ix_repair_tasks_handoff_job ON repair_tasks ((request->>'handoff_job'))
    WHERE request ? 'handoff_job';
