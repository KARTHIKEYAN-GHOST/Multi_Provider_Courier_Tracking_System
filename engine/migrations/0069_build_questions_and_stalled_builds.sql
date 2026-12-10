-- 2026-12-09, the owner's manual test.
--
-- 1. A first build's question goes to the user who waits on the courier (the owner: the agent
--    asks for a one-time code, a CAPTCHA or a login "just like a tracking id given now"), so a
--    build's question may name its requester now. A lookup's challenge keeps everything it had.
ALTER TABLE human_interventions DROP CONSTRAINT ck_interventions_lookup_or_build;
ALTER TABLE human_interventions ADD CONSTRAINT ck_interventions_lookup_or_build CHECK (
    (job_id IS NOT NULL AND repair_task_id IS NULL
     AND attempt IS NOT NULL AND sequence IS NOT NULL
     AND session_ref IS NOT NULL AND execution_id IS NOT NULL)
    OR (job_id IS NULL AND repair_task_id IS NOT NULL
        AND attempt IS NULL AND sequence IS NULL
        AND session_ref IS NULL AND execution_id IS NULL));

-- 2. A build that ended without any passing trial says how its last checks failed (lint,
--    tests, rules, trial, nothing_written, no_checks). Two such builds in a row for the same
--    site, ending the same way, end the round: the next starts by itself days later instead of
--    burning a third build's tokens at once (Delhivery: three builds, 4.2M tokens).
ALTER TABLE repair_tasks ADD COLUMN stalled text
    CHECK (stalled IS NULL OR stalled ~ '^[a-z_]{1,30}$');
