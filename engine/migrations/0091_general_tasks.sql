-- DAF Phase 13: any task, not only courier tracking.
--
-- A general task is a row of `providers` of kind `task` (its adapter, limits, login, kill
-- switch and breaker work as for a courier), and a run of it is a row of `shipments` with the
-- run's inputs, followed by one `tracking_requests` row: the queue, the retries, the questions
-- to a person, the operator's hold and the telemetry are the same for every task.

ALTER TABLE providers
    ADD COLUMN kind text NOT NULL DEFAULT 'courier' CHECK (kind IN ('courier', 'task')),
    -- What the task does, what each request type needs and gives back (tasks/<id>/, read by
    -- the Engine when it starts).
    ADD COLUMN task_definition jsonb,
    -- The task is in no release any more: its runs stay readable, none is started.
    ADD COLUMN task_withdrawn_at timestamptz,
    ADD CONSTRAINT ck_providers_task_definition
        CHECK ((kind = 'task') = (task_definition IS NOT NULL)),
    ADD CONSTRAINT ck_providers_task_withdrawn
        CHECK (task_withdrawn_at IS NULL OR kind = 'task');

ALTER TABLE shipments
    ADD COLUMN request_type text CHECK (length(request_type) BETWEEN 1 AND 100),
    -- What the user gave for the run. Only an object, at most 64 KB; emptied by retention.
    ADD COLUMN inputs jsonb CHECK (jsonb_typeof(inputs) = 'object' AND octet_length(inputs::text) <= 65536),
    -- The same inputs given again while a run is under way are that run.
    ADD COLUMN inputs_key text,
    ADD CONSTRAINT ck_shipments_run CHECK (
        (request_type IS NULL AND inputs IS NULL AND inputs_key IS NULL)
        OR (request_type IS NOT NULL AND inputs IS NOT NULL AND access_scope <> 'public'));
CREATE INDEX ix_shipments_inputs_key ON shipments (provider_id, inputs_key)
    WHERE inputs_key IS NOT NULL;

-- A run is started by a person's request only. Whatever part of the system plans the next
-- look at a shipment (a poll, a held lookup, a repair that ended), a run is never among them:
-- doing a task twice by itself could order, pay or send something twice.
CREATE FUNCTION shipments_run_is_not_polled() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.inputs IS NOT NULL THEN
        NEW.next_poll_at := NULL;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER shipments_run_is_not_polled BEFORE INSERT OR UPDATE ON shipments
    FOR EACH ROW EXECUTE FUNCTION shipments_run_is_not_polled();

-- The accepted result of a run, checked against the task's own schema before it is stored.
CREATE TABLE task_results (
    job_id      uuid PRIMARY KEY REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    shipment_id uuid NOT NULL REFERENCES shipments (id) ON DELETE CASCADE,
    result      jsonb NOT NULL CHECK (jsonb_typeof(result) = 'object'),
    sha256      bytea NOT NULL CHECK (octet_length(sha256) = 32),
    created_at  timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX ix_task_results_shipment ON task_results (shipment_id);

-- The route of the new code, as task.json writes it.
INSERT INTO daf_routes (task_id, code, disposition) VALUES ('courier-tracking', 'NOT_POSSIBLE', 'message_only')
ON CONFLICT DO NOTHING;
