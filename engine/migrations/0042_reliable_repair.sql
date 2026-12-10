-- Review_1 part 3a: a repair counts as done when its fix is seen working, not when it is
-- merged; an adapter's success rate is watched; a person is told when nothing else will help.

-- A merged repair's fix is verified by the first lookups made with a version first seen
-- after the merge: one that succeeds passes it, one the new version cannot read fails it.
-- Unverified after `providers::VERIFY_WAIT_HOURS`, it times out (most likely never deployed).
-- While it is unverified the courier's lookups stay held, but for one canary lookup at a time.
ALTER TABLE repair_tasks
    ADD COLUMN verification   text CHECK (verification IN ('passed', 'failed', 'timed_out')),
    ADD COLUMN verified_at    timestamptz,
    ADD COLUMN canary_job_id  uuid REFERENCES tracking_jobs (id) ON DELETE SET NULL,
    ADD COLUMN canary_at      timestamptz,
    ADD CONSTRAINT ck_repair_tasks_verification
        CHECK ((verification IS NULL) = (verified_at IS NULL)
               AND (verification IS NULL OR merged_at IS NOT NULL));

-- Repairs merged before this migration were treated as deployed 15 minutes after the merge:
-- they count as passed, so no lookup is held for them now.
UPDATE repair_tasks SET verification = 'passed', verified_at = merged_at + interval '15 minutes'
 WHERE kind = 'repair' AND merged_at IS NOT NULL;

CREATE INDEX ix_repair_tasks_unverified ON repair_tasks (adapter_key)
    WHERE kind = 'repair' AND merged_at IS NOT NULL AND verification IS NULL;

-- The versions workers ran (the table existed since 0003 but was never filled). Filled from
-- every job.started and job.result from now on, and here from the runs kept so far. Its last
-- success tells a courier with few lookups that keeps failing (`repairs::record_failure`).
ALTER TABLE adapter_versions ADD COLUMN last_success_at timestamptz;
INSERT INTO adapter_versions (id, adapter_id, version, first_seen_at, last_seen_at, last_success_at)
SELECT gen_random_uuid(), j.adapter_id, l.adapter_version, min(l.created_at), max(l.created_at),
       max(l.created_at) FILTER (WHERE l.outcome = 'SUCCESS' AND l.disposition = 'accepted')
  FROM adapter_execution_logs l JOIN tracking_jobs j ON j.id = l.job_id
 GROUP BY j.adapter_id, l.adapter_version
ON CONFLICT (adapter_id, version) DO NOTHING;

-- The success rate of an adapter's runs over the last day (`health::check_health`), by the
-- Engine's clock (created_at), never the worker's (finished_at is what the worker says).
CREATE INDEX ix_execution_logs_created ON adapter_execution_logs (created_at)
    WHERE finished_at IS NOT NULL;

-- Two more alerts: an adapter's lookups mostly fail (whatever the reason: crashes, timeouts,
-- blocks, server errors); and a person is needed (a fix never seen working, a repair that did
-- not help, a task nobody picked up).
ALTER TABLE alerts DROP CONSTRAINT alerts_kind_check;
ALTER TABLE alerts ADD CONSTRAINT alerts_kind_check CHECK (kind IN (
    'adapter_failing', 'adapter_repaired', 'build_failed', 'challenge_waiting', 'domain_waiting',
    'adapter_degraded', 'needs_person'));

-- "Repaired" when the fix is seen working, not when its pull request is merged.
DROP TRIGGER alert_adapter_repaired ON repair_tasks;
CREATE TRIGGER alert_adapter_repaired
    AFTER UPDATE OF verification ON repair_tasks
    FOR EACH ROW WHEN (NEW.kind = 'repair' AND NEW.verification = 'passed'
                       AND OLD.verification IS DISTINCT FROM 'passed')
    EXECUTE FUNCTION alert_adapter_repaired();
