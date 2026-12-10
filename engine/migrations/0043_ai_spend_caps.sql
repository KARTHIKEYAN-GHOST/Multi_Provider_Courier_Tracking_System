-- Review_1 part 3b: the AI's tokens are counted, and capped per day for the platform and for
-- each organization.

-- The tokens each AI task used, as the AI repair service reports them (its model's own
-- counts). A repair is the platform's; a new courier's build is its adder's organization's.
CREATE TABLE ai_usage (
    id               uuid PRIMARY KEY,
    task_id          uuid REFERENCES repair_tasks (id) ON DELETE SET NULL,
    organization_id  uuid REFERENCES organizations (id) ON DELETE SET NULL,
    input_tokens     bigint NOT NULL CHECK (input_tokens BETWEEN 0 AND 100000000),
    output_tokens    bigint NOT NULL CHECK (output_tokens BETWEEN 0 AND 100000000),
    recorded_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_ai_usage_recorded ON ai_usage (recorded_at);
CREATE INDEX ix_ai_usage_organization ON ai_usage (organization_id, recorded_at)
    WHERE organization_id IS NOT NULL;

-- A task waiting because a day's tokens are used up says so (shown to admins; a person is
-- told by a `needs_person` alert). Cleared when it is handed out.
ALTER TABLE repair_tasks
    ADD COLUMN held_reason text CHECK (held_reason IN ('platform_tokens', 'organization_tokens'));
