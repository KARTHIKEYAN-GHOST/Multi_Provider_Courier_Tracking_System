-- DAF Phase 6 (M13, spec 12): how a task is born. Per courier task (its adapter key):
--
-- * daf_task_lifecycle: its state (proposed .. retired); written only by the Engine (the broker),
--   one state change at a time, each with a line in daf_lifecycle_events (append-only).
-- * daf_recordings: the G1 summary of every recorded agentic run (the bundle itself stays on the
--   agent's machine): purpose, outcome, the G1 criteria, counts. Never a value.
-- * daf_path_inventory: the task's known paths. A recovery's bundle adds an "observed" path; G6
--   (a fix accepted) needs one and makes it "scripted".
-- * daf_explorations: G2 requests, with a decision TTL (no answer = refused) and an action
--   budget the Engine enforces.
-- * daf_supervised_runs: the evidence G4 counts (N clean supervised runs per request type).
--
-- A courier without a lifecycle row behaves as before this migration.

CREATE TABLE daf_task_lifecycle (
    task_key           text PRIMARY KEY CHECK (task_key ~ '^[a-z][a-z0-9_]{0,49}$'),
    state              text NOT NULL CHECK (state IN ('proposed', 'recording', 'synthesising',
                           'exploring', 'offline_replay', 'supervised', 'production', 'degraded',
                           'blocked', 'retired')),
    risk_class         text NOT NULL DEFAULT 'B' CHECK (risk_class IN ('A', 'B', 'C')),
    -- Failed recordings in a row (3 = blocked, spec 12 §1).
    failed_recordings  integer NOT NULL DEFAULT 0 CHECK (failed_recordings >= 0),
    since              timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE daf_lifecycle_events (
    id           bigserial PRIMARY KEY,
    task_key     text NOT NULL REFERENCES daf_task_lifecycle (task_key),
    from_state   text,
    to_state     text NOT NULL,
    gate         text CHECK (gate ~ '^G[0-6]$'),
    criteria     jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(criteria) = 'array'),
    approved_by  text NOT NULL CHECK (approved_by ~ '^(program|principal:[0-9a-f-]{36})$'),
    ref          text CHECK (char_length(ref) <= 200),
    at           timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_lifecycle_events_task ON daf_lifecycle_events (task_key, id);

CREATE FUNCTION daf_lifecycle_events_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'daf_lifecycle_events is append-only' USING ERRCODE = 'P0001';
END $$;
CREATE TRIGGER daf_lifecycle_events_append_only
    BEFORE UPDATE OR DELETE ON daf_lifecycle_events
    FOR EACH ROW EXECUTE FUNCTION daf_lifecycle_events_append_only();

CREATE TABLE daf_explorations (
    id             uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    task_key       text NOT NULL REFERENCES daf_task_lifecycle (task_key),
    repair_id      uuid REFERENCES repair_tasks (id) ON DELETE SET NULL,
    -- [{pathId, question, why}], names and sentences only.
    items          jsonb NOT NULL CHECK (jsonb_typeof(items) = 'array'
                                         AND jsonb_array_length(items) BETWEEN 1 AND 10),
    approved_items jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(approved_items) = 'array'),
    max_actions    integer NOT NULL CHECK (max_actions BETWEEN 1 AND 50),
    actions_used   integer NOT NULL DEFAULT 0 CHECK (actions_used >= 0 AND actions_used <= max_actions),
    state          text NOT NULL DEFAULT 'requested'
                       CHECK (state IN ('requested', 'approved', 'refused', 'expired', 'done')),
    requested_at   timestamptz NOT NULL DEFAULT now(),
    decide_by      timestamptz NOT NULL,
    -- An approved budget ends here too.
    expires_at     timestamptz NOT NULL,
    decided_by     text,
    decided_at     timestamptz,
    CHECK (decide_by > requested_at AND expires_at >= decide_by)
);
CREATE INDEX ix_daf_explorations_open ON daf_explorations (decide_by) WHERE state = 'requested';

CREATE TABLE daf_recordings (
    rec_id          text PRIMARY KEY CHECK (rec_id ~ '^rec_[a-z0-9_]{1,60}$'),
    task_key        text NOT NULL REFERENCES daf_task_lifecycle (task_key),
    repair_id       uuid REFERENCES repair_tasks (id) ON DELETE SET NULL,
    exploration_id  uuid REFERENCES daf_explorations (id),
    purpose         text NOT NULL CHECK (purpose IN ('first_run', 'exploration', 'recovery')),
    outcome         text NOT NULL CHECK (outcome IN ('success', 'failure')),
    g1_passed       boolean NOT NULL,
    criteria        jsonb NOT NULL CHECK (jsonb_typeof(criteria) = 'array'),
    counts          jsonb NOT NULL CHECK (jsonb_typeof(counts) = 'object'),
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_recordings_task ON daf_recordings (task_key, created_at);

CREATE TABLE daf_path_inventory (
    task_key    text NOT NULL REFERENCES daf_task_lifecycle (task_key),
    path_id     text NOT NULL CHECK (path_id ~ '^P-[A-Za-z0-9_-]{1,64}$'),
    state       text NOT NULL CHECK (state IN ('observed', 'scripted', 'live_proven', 'refused')),
    -- first_run | exploration:<id> | recovery:<repair id>
    origin      text NOT NULL CHECK (char_length(origin) <= 80),
    rec_id      text REFERENCES daf_recordings (rec_id),
    repair_id   uuid REFERENCES repair_tasks (id) ON DELETE SET NULL,
    updated_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (task_key, path_id)
);

CREATE TABLE daf_supervised_runs (
    job_id           uuid PRIMARY KEY REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    task_key         text NOT NULL REFERENCES daf_task_lifecycle (task_key),
    request_type     text NOT NULL DEFAULT 'track' CHECK (request_type ~ '^[a-z][a-z0-9_]{0,31}$'),
    agent_actions    integer NOT NULL CHECK (agent_actions >= 0),
    human_override   boolean NOT NULL,
    logout_verified  boolean NOT NULL,
    accepted         boolean NOT NULL,
    recorded_by      text NOT NULL,
    at               timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_supervised_runs_task ON daf_supervised_runs (task_key, request_type, at DESC);
