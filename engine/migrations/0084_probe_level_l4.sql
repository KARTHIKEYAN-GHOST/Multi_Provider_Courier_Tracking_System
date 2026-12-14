-- DAF fix batch (14 §5): probe budget levels follow the spec. L1 is the zero-traffic tap
-- comparison, L2 the in-page shadow, L4 direct; L3 (in-page primary) is a promotion, not a
-- budget. Existing L1 budgets now allow only the tap comparison, which is stricter.
DO $$
DECLARE
    name text;
BEGIN
    SELECT c.conname INTO name FROM pg_constraint c
     WHERE c.conrelid = 'daf_probe_budgets'::regclass AND c.contype = 'c'
       AND pg_get_constraintdef(c.oid) LIKE '%level%L1%L2%';
    IF name IS NULL THEN
        RAISE EXCEPTION 'the probe budget level check is missing';
    END IF;
    EXECUTE format('ALTER TABLE daf_probe_budgets DROP CONSTRAINT %I', name);
END $$;
ALTER TABLE daf_probe_budgets ADD CONSTRAINT daf_probe_budgets_level
    CHECK (level IN ('L1', 'L2', 'L4'));
