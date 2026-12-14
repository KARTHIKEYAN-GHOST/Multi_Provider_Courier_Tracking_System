-- DAF Phase 8 (M8, 02 §7): a handoff the agent may only inspect (its route allows neither
-- finishing nor a change: an answer whose result is unknown, an unconfirmed input) waits for a
-- person to look again. The monitor writes its `waiting_user` disposition (no follow-ups, no
-- escalation; superseded when a later lookup finishes). Every other disposition stays the
-- agent's, and every other event the monitor's.
DO $$
DECLARE
    name text;
BEGIN
    SELECT c.conname INTO name FROM pg_constraint c
     WHERE c.conrelid = 'daf_handoffs'::regclass AND c.contype = 'c'
       AND pg_get_constraintdef(c.oid) LIKE '%written_by = ''agent''%';
    IF name IS NULL THEN
        RAISE EXCEPTION 'the handoff writer check is missing';
    END IF;
    EXECUTE format('ALTER TABLE daf_handoffs DROP CONSTRAINT %I', name);
END $$;
ALTER TABLE daf_handoffs ADD CONSTRAINT daf_handoffs_writer CHECK (
    (event = 'disposition' AND (written_by = 'agent'
                                OR (written_by = 'monitor' AND disposition = 'waiting_user')))
    OR (event <> 'disposition' AND written_by = 'monitor')
);
