-- DAF Phase 12 (spec 12): the gates of a courier's onboarding read recorded facts, not a typed
-- reference.
--
-- 1. The charter (G0, 12 §2): the checked document the owner signed, written once. A task that
--    passed G0 before this migration has none, and keeps the criteria it was started under.
CREATE TABLE daf_charters (
    task_key   text PRIMARY KEY REFERENCES daf_task_lifecycle (task_key),
    charter    jsonb NOT NULL CHECK (jsonb_typeof(charter) = 'object'
                                     AND octet_length(charter::text) <= 32768),
    digest     text NOT NULL CHECK (digest ~ '^sha256:[0-9a-f]{64}$'),
    signed_by  text NOT NULL CHECK (signed_by ~ '^principal:[0-9a-f-]{36}$'),
    signed_at  timestamptz NOT NULL DEFAULT now()
);
CREATE FUNCTION daf_charters_written_once() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'a signed charter is never changed' USING ERRCODE = 'P0001';
END $$;
CREATE TRIGGER daf_charters_written_once BEFORE UPDATE OR DELETE ON daf_charters
    FOR EACH ROW EXECUTE FUNCTION daf_charters_written_once();

-- 2. What the script-writer's session handed in for a recording (12 §5.2, §7.1): how many
--    procedure steps and recorded actions its coverage map ties to a handler of the adapter.
--    Counts only, checked by the agent's program, decided again by the Engine.
CREATE TABLE daf_syntheses (
    rec_id          text PRIMARY KEY REFERENCES daf_recordings (rec_id),
    task_key        text NOT NULL REFERENCES daf_task_lifecycle (task_key),
    repair_id       uuid REFERENCES repair_tasks (id) ON DELETE SET NULL,
    steps_total     integer NOT NULL CHECK (steps_total >= 0),
    steps_mapped    integer NOT NULL CHECK (steps_mapped BETWEEN 0 AND steps_total),
    actions_total   integer NOT NULL CHECK (actions_total >= 0),
    actions_mapped  integer NOT NULL CHECK (actions_mapped BETWEEN 0 AND actions_total),
    passed          boolean NOT NULL GENERATED ALWAYS AS (
                        steps_total > 0 AND steps_mapped = steps_total
                        AND actions_total > 0 AND actions_mapped = actions_total) STORED,
    at              timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_syntheses_task ON daf_syntheses (task_key, at);

-- 3. The path inventory's missing states (12 §4).
DO $$
DECLARE
    name text;
BEGIN
    SELECT c.conname INTO STRICT name FROM pg_constraint c
     WHERE c.conrelid = 'daf_path_inventory'::regclass AND c.contype = 'c'
       AND pg_get_constraintdef(c.oid) LIKE '%live_proven%';
    EXECUTE format('ALTER TABLE daf_path_inventory DROP CONSTRAINT %I', name);
END $$;
ALTER TABLE daf_path_inventory ADD CONSTRAINT daf_path_inventory_state_check CHECK (state IN (
    'hypothesised', 'approved_to_explore', 'observed', 'scripted', 'live_proven', 'refused',
    'stale', 'banned'));
-- When the path was last seen for real (an observation or a live proof); 180 days without one
-- makes a live-proven path stale.
ALTER TABLE daf_path_inventory ADD COLUMN last_seen_at timestamptz;
UPDATE daf_path_inventory SET last_seen_at = updated_at
 WHERE state IN ('observed', 'scripted', 'live_proven');
CREATE INDEX ix_daf_path_inventory_seen ON daf_path_inventory (last_seen_at)
    WHERE state = 'live_proven';

-- 4. Probation (G5, 12 §8): when a promoted task left it. NULL: still on probation.
ALTER TABLE daf_task_lifecycle ADD COLUMN probation_passed_at timestamptz;
