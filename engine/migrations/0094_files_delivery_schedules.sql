-- DAF Phase 15: files a run is given and gives back, its result delivered to a folder, by
-- e-mail or to a webhook, and runs at set times.

-- A file belongs to one person. Uploaded for a run (job_id null), or given back by one.
CREATE TABLE task_files (
    id           uuid PRIMARY KEY,
    user_id      uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    shipment_id  uuid REFERENCES shipments (id) ON DELETE CASCADE,
    job_id       uuid REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    attempt      integer,
    -- The execution that wrote it: only the files of the execution whose result was accepted
    -- are the run's (accepted_at).
    execution_id uuid,
    artifact     text CHECK (length(artifact) BETWEEN 1 AND 100),
    generated    boolean NOT NULL DEFAULT false,
    accepted_at  timestamptz,
    name         text NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
    container    text NOT NULL CHECK (container IN ('pdf', 'xls', 'xlsx', 'csv', 'png', 'json', 'other')),
    -- Null once deleted (retention); what it was stays readable with its run.
    content      bytea CHECK (octet_length(content) BETWEEN 1 AND 10485760),
    size         integer NOT NULL CHECK (size > 0),
    sha256       bytea NOT NULL CHECK (octet_length(sha256) = 32),
    used_at      timestamptz,
    created_at   timestamptz NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT ck_task_files_output CHECK (
        (job_id IS NULL AND shipment_id IS NULL AND attempt IS NULL AND execution_id IS NULL
             AND artifact IS NULL AND accepted_at IS NULL)
        OR (job_id IS NOT NULL AND shipment_id IS NOT NULL AND attempt IS NOT NULL
             AND execution_id IS NOT NULL AND artifact IS NOT NULL))
);
-- Not compressed: a download reads a file in parts.
ALTER TABLE task_files ALTER COLUMN content SET STORAGE EXTERNAL;
CREATE UNIQUE INDEX ux_task_files_output ON task_files (execution_id, artifact) WHERE job_id IS NOT NULL;
CREATE INDEX ix_task_files_job ON task_files (job_id) WHERE job_id IS NOT NULL;
CREATE INDEX ix_task_files_shipment ON task_files (shipment_id) WHERE shipment_id IS NOT NULL;
CREATE INDEX ix_task_files_user ON task_files (user_id, created_at);
CREATE INDEX ix_task_files_kept ON task_files (created_at) WHERE content IS NOT NULL;

-- Where a run's result goes besides the API (09 §6): one row per target, made with the run.
-- waiting: not sent. sending: the intent, committed before anything is sent. sent: with the
-- receipt. uncertain: sent, and nobody knows whether it arrived; never sent again by itself.
CREATE TABLE run_deliveries (
    id              uuid PRIMARY KEY,
    shipment_id     uuid NOT NULL REFERENCES shipments (id) ON DELETE CASCADE,
    user_id         uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    target          text NOT NULL CHECK (target IN ('folder', 'email', 'webhook')),
    recipient       text CHECK (length(recipient) BETWEEN 3 AND 254),
    status          text NOT NULL DEFAULT 'waiting'
                    CHECK (status IN ('waiting', 'sending', 'sent', 'uncertain', 'failed', 'dropped')),
    attempts        integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    sending_since   timestamptz,
    receipt         jsonb,
    last_error      text CHECK (length(last_error) <= 300),
    created_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    settled_at      timestamptz,
    CONSTRAINT ck_run_deliveries_recipient CHECK ((target = 'email') = (recipient IS NOT NULL)),
    -- 09 §6: the receipt is the only proof of delivery.
    CONSTRAINT ck_run_deliveries_receipt CHECK (status <> 'sent' OR receipt IS NOT NULL),
    CONSTRAINT ck_run_deliveries_sending CHECK ((status = 'sending') = (sending_since IS NOT NULL))
);
CREATE UNIQUE INDEX ux_run_deliveries ON run_deliveries (shipment_id, target, COALESCE(recipient, ''));
CREATE INDEX ix_run_deliveries_due ON run_deliveries (next_attempt_at) WHERE status IN ('waiting', 'sending');

-- The addresses an organization's people may have results e-mailed to, besides their own.
CREATE TABLE organization_recipients (
    organization_id uuid NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
    address         text NOT NULL CHECK (address = lower(address) AND length(address) BETWEEN 3 AND 254),
    created_by      uuid REFERENCES users (id) ON DELETE SET NULL,
    created_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (organization_id, address)
);

-- A person's run at set times, in their own time zone.
CREATE TABLE task_schedules (
    id           uuid PRIMARY KEY,
    user_id      uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    provider_id  uuid NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    request_type text NOT NULL CHECK (length(request_type) BETWEEN 1 AND 100),
    inputs       jsonb NOT NULL CHECK (jsonb_typeof(inputs) = 'object' AND octet_length(inputs::text) <= 65536),
    deliver      jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(deliver) = 'array'),
    cron         text NOT NULL CHECK (length(cron) BETWEEN 9 AND 200),
    timezone     text NOT NULL CHECK (length(timezone) BETWEEN 1 AND 100),
    -- Null while it is paused.
    next_run_at  timestamptz,
    paused_why   text CHECK (length(paused_why) <= 300),
    -- The person wants it done every time although it cannot be undone.
    confirmed    boolean NOT NULL DEFAULT false,
    -- Starts that were refused one after the other.
    refused      integer NOT NULL DEFAULT 0,
    created_at   timestamptz NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT ck_task_schedules_paused CHECK ((next_run_at IS NULL) = (paused_why IS NOT NULL))
);
CREATE INDEX ix_task_schedules_due ON task_schedules (next_run_at) WHERE next_run_at IS NOT NULL;
CREATE INDEX ix_task_schedules_user ON task_schedules (user_id);

-- What became of each set time: a run, or the reason there is none.
CREATE TABLE task_schedule_times (
    schedule_id uuid NOT NULL REFERENCES task_schedules (id) ON DELETE CASCADE,
    due_at      timestamptz NOT NULL,
    run_id      uuid REFERENCES tracking_requests (id) ON DELETE SET NULL,
    note        text CHECK (length(note) <= 500),
    PRIMARY KEY (schedule_id, due_at)
);
