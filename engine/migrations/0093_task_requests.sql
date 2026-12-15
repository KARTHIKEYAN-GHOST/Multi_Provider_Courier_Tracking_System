-- DAF Phase 14: a person describes a need, the AI drafts the task, the person approves the draft
-- (its charter), and the AI builds, tries and later repairs the adapter. The work itself is a
-- row of repair_tasks, as for a courier: kind 'draft_task' (the draft), 'new_task' (the
-- adapter) and 'repair'.

CREATE TABLE task_requests (
    id            uuid PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- In the person's own words; emptied when they withdraw the request.
    need          text NOT NULL CHECK (length(need) BETWEEN 1 AND 4000),
    site          text CHECK (length(site) BETWEEN 1 AND 500),
    -- What the person wants changed in the draft they were shown.
    comment       text CHECK (length(comment) BETWEEN 1 AND 2000),
    status        text NOT NULL DEFAULT 'drafting' CHECK (status IN
                      ('drafting', 'waiting_for_approval', 'building', 'ready', 'not_possible',
                       'failed', 'cancelled')),
    -- The task's code once drafted: its adapter, queue and directory carry it.
    code          text CHECK (code ~ '^[a-z][a-z0-9]{0,29}$'),
    -- The AI's draft, and what the Engine read from the task's files made of it: that is what
    -- the person is shown and approves.
    draft         jsonb,
    definition    jsonb,
    -- One example of each thing the task does, given with the approval: the new adapter is
    -- tried with them, and a repaired one again.
    examples      jsonb CHECK (octet_length(examples::text) <= 65536),
    -- What the trial gave for each example, checked against the task's own shape.
    first_results jsonb,
    -- Why it ended, for the person.
    message       text CHECK (length(message) BETWEEN 1 AND 2000),
    approved_at   timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT ck_task_requests_drafted CHECK (
        status NOT IN ('waiting_for_approval', 'building', 'ready')
        OR (code IS NOT NULL AND draft IS NOT NULL AND definition IS NOT NULL)),
    CONSTRAINT ck_task_requests_approved CHECK (
        status <> 'building' OR (approved_at IS NOT NULL AND examples IS NOT NULL))
);
CREATE INDEX ix_task_requests_user ON task_requests (user_id, created_at DESC);
CREATE INDEX ix_task_requests_open ON task_requests (status) WHERE status IN ('drafting', 'building');
-- Two people's drafts never carry the same code.
CREATE UNIQUE INDEX ux_task_requests_code ON task_requests (code)
    WHERE status IN ('waiting_for_approval', 'building', 'ready');

ALTER TABLE repair_tasks
    ADD COLUMN task_request_id uuid REFERENCES task_requests (id) ON DELETE SET NULL;
CREATE INDEX ix_repair_tasks_request ON repair_tasks (task_request_id, created_at DESC)
    WHERE task_request_id IS NOT NULL;
ALTER TABLE repair_tasks DROP CONSTRAINT repair_tasks_kind_check;
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_kind_check
    CHECK (kind IN ('repair', 'new_provider', 'discover', 'draft_task', 'new_task'));
ALTER TABLE repair_tasks DROP CONSTRAINT repair_tasks_done_check;
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_done_check
    CHECK (status <> 'done' OR kind IN ('discover', 'draft_task'));
ALTER TABLE repair_tasks DROP CONSTRAINT repair_tasks_discover_published_check;
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_discover_published_check
    CHECK (kind NOT IN ('discover', 'draft_task') OR status <> 'published');

-- A failed run of a task is remembered without what it was given and what its page said.
ALTER TABLE adapter_failure_samples DROP CONSTRAINT adapter_failure_samples_signal_check;
ALTER TABLE adapter_failure_samples ADD CONSTRAINT adapter_failure_samples_signal_check
    CHECK (signal IN ('timeout', 'moved', 'session_expired', 'run'));
