-- DAF Phase 13 (second security review): what cannot be taken back is begun once, whatever is
-- restarted. The worker asks the Engine before it begins a run, and the first execution to ask
-- is written here. (It was kept in Redis, which is empty after a restart while RabbitMQ hands
-- the message out again.)
ALTER TABLE tracking_jobs
    ADD COLUMN begun_at timestamptz,
    -- The execution that asked first.
    ADD COLUMN begun_execution_id uuid,
    ADD CONSTRAINT ck_tracking_jobs_begun
        CHECK ((begun_at IS NULL) = (begun_execution_id IS NULL));
