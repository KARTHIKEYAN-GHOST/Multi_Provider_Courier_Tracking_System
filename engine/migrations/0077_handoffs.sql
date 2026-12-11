-- DAF Phase 4 (M8, M9): the handoff of a stopped lookup to the agent, and the agent finishing
-- it from its checkpoint before the fix ships.

-- The handoff journal (02 §7): one row per event, append-only, keyed by the run. The monitor
-- writes the system events (enqueued, wake_requested, followup, escalated, superseded); only
-- the agent's channel writes a disposition. A handoff's state is the fold of its rows, so no
-- write can overwrite another's. A row goes only with its job (the cascade).
CREATE TABLE daf_handoffs (
    id               uuid PRIMARY KEY,
    job_id           uuid NOT NULL REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    handoff_key      text NOT NULL CHECK (char_length(handoff_key) <= 200),
    event            text NOT NULL CHECK (event IN ('enqueued', 'wake_requested', 'followup',
                                                    'escalated', 'superseded', 'disposition')),
    written_by       text NOT NULL CHECK (written_by IN ('monitor', 'agent')),
    at               timestamptz NOT NULL DEFAULT clock_timestamp(),
    -- enqueued: the error code, the wake text's version and the actions the agent may take.
    code             text CHECK (code ~ '^[A-Z][A-Z0-9_]{0,63}$'),
    wake_version     integer,
    capabilities     text[],
    followup_count   integer CHECK (followup_count BETWEEN 1 AND 10),
    disposition      text CHECK (disposition IN ('delivered', 'waiting_user', 'unresolved')),
    blocker          text CHECK (char_length(blocker) <= 200),
    required_action  text CHECK (char_length(required_action) <= 200),
    CHECK ((event = 'disposition') = (disposition IS NOT NULL)),
    CHECK ((event = 'disposition') = (written_by = 'agent')),
    CHECK ((event = 'followup') = (followup_count IS NOT NULL)),
    CHECK ((event = 'enqueued') = (code IS NOT NULL AND wake_version IS NOT NULL
                                   AND capabilities IS NOT NULL))
);
-- Each system event once per handoff (a retried write never duplicates it); each follow-up
-- once per number.
CREATE UNIQUE INDEX ux_daf_handoffs_once ON daf_handoffs (handoff_key, event)
    WHERE event IN ('enqueued', 'wake_requested', 'escalated', 'superseded');
CREATE UNIQUE INDEX ux_daf_handoffs_followup ON daf_handoffs (handoff_key, followup_count)
    WHERE event = 'followup';
-- Each disposition once per handoff: two finishes at once never both deliver.
CREATE UNIQUE INDEX ux_daf_handoffs_disposition ON daf_handoffs (handoff_key, disposition)
    WHERE event = 'disposition';
CREATE INDEX ix_daf_handoffs_job ON daf_handoffs (job_id);

CREATE FUNCTION daf_handoffs_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'TRUNCATE' OR TG_OP = 'UPDATE' THEN
        RAISE EXCEPTION 'the handoff journal is append-only' USING ERRCODE = 'P0001';
    END IF;
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM tracking_jobs WHERE id = OLD.job_id) THEN
            RAISE EXCEPTION 'the handoff journal is append-only' USING ERRCODE = 'P0001';
        END IF;
        RETURN OLD;
    END IF;
    -- Every event after the first belongs to an enqueued handoff of the same job.
    IF NEW.event <> 'enqueued' AND NOT EXISTS (
        SELECT 1 FROM daf_handoffs h
         WHERE h.handoff_key = NEW.handoff_key AND h.event = 'enqueued' AND h.job_id = NEW.job_id) THEN
        RAISE EXCEPTION 'handoff % was never enqueued', NEW.handoff_key USING ERRCODE = 'P0001';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER daf_handoffs_append_only BEFORE INSERT OR UPDATE OR DELETE ON daf_handoffs
    FOR EACH ROW EXECUTE FUNCTION daf_handoffs_guard();
CREATE TRIGGER daf_handoffs_no_truncate BEFORE TRUNCATE ON daf_handoffs
    FOR EACH STATEMENT EXECUTE FUNCTION daf_handoffs_guard();

-- Events the agent read while it finished a stopped lookup (M9): kept apart from a worker's.
ALTER TABLE tracking_events DROP CONSTRAINT tracking_events_origin_check;
ALTER TABLE tracking_events ADD CONSTRAINT tracking_events_origin_check
    CHECK (origin IN ('worker', 'build_trial', 'agent_finish'));

-- A handoff's state: the fold of its rows (02 §7), never a row that is rewritten.
CREATE VIEW daf_handoff_state AS
SELECT e.handoff_key, e.job_id, e.code, e.capabilities, e.wake_version, e.at AS enqueued_at,
       (SELECT max(f.followup_count) FROM daf_handoffs f
         WHERE f.handoff_key = e.handoff_key AND f.event = 'followup') AS followups,
       (SELECT max(w.at) FROM daf_handoffs w
         WHERE w.handoff_key = e.handoff_key AND w.event IN ('wake_requested', 'followup'))
           AS last_wake_at,
       d.disposition, d.blocker, d.required_action, d.at AS disposition_at,
       EXISTS (SELECT 1 FROM daf_handoffs x
                WHERE x.handoff_key = e.handoff_key AND x.event = 'escalated') AS escalated,
       EXISTS (SELECT 1 FROM daf_handoffs x
                WHERE x.handoff_key = e.handoff_key AND x.event = 'superseded') AS superseded
  FROM daf_handoffs e
  LEFT JOIN LATERAL (
      SELECT disposition, blocker, required_action, at FROM daf_handoffs d
       WHERE d.handoff_key = e.handoff_key AND d.event = 'disposition'
       ORDER BY d.at DESC, d.id DESC LIMIT 1) d ON true
 WHERE e.event = 'enqueued';
