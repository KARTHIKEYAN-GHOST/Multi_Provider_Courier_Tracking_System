-- DAF Phase 10 (03 §9.2-9.3, 13 record 9, 12 G6): the fix brief on every handoff and the
-- repair record a published repair writes.
--
-- 1. The fix brief: built by the monitor when it hands a lookup over, at zero tokens (13 §8).
--    Identifiers, codes, digests and counts only.
ALTER TABLE daf_handoffs ADD COLUMN brief jsonb
    CHECK (brief IS NULL OR (jsonb_typeof(brief) = 'object' AND octet_length(brief::text) <= 16384));

-- 2. A root cause (13 record 9): category, statement, confidence and, when unproven, why.
CREATE FUNCTION daf_root_cause_ok(rc jsonb) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$
    SELECT jsonb_typeof(rc) = 'object'
       AND rc->>'category' IN ('selector_drift', 'timing', 'external_render', 'classification',
                               'env', 'config', 'platform_drift', 'logic', 'validation',
                               'delivery', 'unknown')
       AND jsonb_typeof(rc->'statement') = 'string'
       AND char_length(rc->>'statement') BETWEEN 1 AND 200
       AND rc->>'confidence' IN ('proven', 'probable', 'unproven')
       AND (CASE WHEN rc->>'confidence' = 'unproven'
                 THEN rc->>'unprovenBecause' IN ('no_dom_snapshot', 'no_network_detail',
                                                 'not_reproducible', 'external', 'no_time')
                 ELSE NOT rc ? 'unprovenBecause' END)
       AND (NOT rc ? 'evidenceRefs' OR jsonb_typeof(rc->'evidenceRefs') = 'array')
$$;

-- 3. The repair record: written once when a repair is published; activatedAt is the merge
--    (repair_tasks.merged_at); later only firstLiveProofRunId is added, once. Kept
--    indefinitely (13 record 9): a removed repair task (a courier taken out) only unlinks it.
CREATE TABLE daf_repair_records (
    id                      uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    repair_id               uuid UNIQUE REFERENCES repair_tasks (id) ON DELETE SET NULL,
    adapter_key             text NOT NULL,
    stage                   text NOT NULL DEFAULT 'lookup',
    handoff_keys            text[] NOT NULL,
    fingerprint             text CHECK (fingerprint ~ '^sha256:[0-9a-f]{12,64}$'),
    root_cause              jsonb NOT NULL CHECK (daf_root_cause_ok(root_cause)),
    commit_sha              text NOT NULL CHECK (commit_sha ~ '^[0-9a-f]{7,64}$'),
    script_digest_before    text CHECK (script_digest_before ~ '^sha256:[0-9a-f]{64}$'),
    script_digest_after     text CHECK (script_digest_after ~ '^sha256:[0-9a-f]{64}$'),
    regression_tests        text[] NOT NULL DEFAULT '{}',
    -- The fixed adapter read, live, the numbers the old one failed on (12 G6, real data).
    fail_before_pass_after  boolean NOT NULL,
    suite_result            text NOT NULL CHECK (suite_result IN ('pass', 'fail', 'not_run')),
    path_id                 text CHECK (path_id ~ '^P-[A-Za-z0-9_-]{1,64}$'),
    -- V: verified before and after; N: not verified. (L, live-proven, is read from
    -- first_live_proof_run_id.)
    prevention_status       text NOT NULL CHECK (prevention_status IN ('V', 'L', 'N')),
    first_live_proof_run_id uuid,
    created_at              timestamptz NOT NULL DEFAULT now(),
    -- "Proven" needs the failure reproduced and fixed.
    CHECK (root_cause->>'confidence' <> 'proven' OR fail_before_pass_after),
    CHECK ((prevention_status = 'V') = fail_before_pass_after OR prevention_status = 'L')
);
CREATE INDEX ix_daf_repair_records_adapter ON daf_repair_records (adapter_key, created_at DESC);

CREATE FUNCTION daf_repair_records_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'a repair record is never deleted' USING ERRCODE = 'P0001';
    END IF;
    IF OLD.first_live_proof_run_id IS NULL AND NEW.first_live_proof_run_id IS NOT NULL
       AND (to_jsonb(NEW) - 'first_live_proof_run_id') = (to_jsonb(OLD) - 'first_live_proof_run_id') THEN
        RETURN NEW;
    END IF;
    -- Its repair task removed: the foreign key's own SET NULL, and nothing else.
    IF OLD.repair_id IS NOT NULL AND NEW.repair_id IS NULL AND pg_trigger_depth() > 1
       AND (to_jsonb(NEW) - 'repair_id') = (to_jsonb(OLD) - 'repair_id') THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'a repair record is written once' USING ERRCODE = 'P0001';
END;
$$;
CREATE TRIGGER daf_repair_records_guard BEFORE UPDATE OR DELETE ON daf_repair_records
    FOR EACH ROW EXECUTE FUNCTION daf_repair_records_guard();
CREATE FUNCTION daf_repair_records_no_truncate() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'a repair record is never deleted' USING ERRCODE = 'P0001';
END;
$$;
CREATE TRIGGER daf_repair_records_no_truncate BEFORE TRUNCATE ON daf_repair_records
    FOR EACH STATEMENT EXECUTE FUNCTION daf_repair_records_no_truncate();
