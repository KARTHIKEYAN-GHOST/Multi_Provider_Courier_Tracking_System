-- Phase 6: failures that point at a broken adapter without an answer to show (timeouts, a
-- moved address, a sign-in that keeps ending) count toward a repair too.
ALTER TABLE adapter_failure_samples
    ADD COLUMN signal text CHECK (signal IN ('timeout', 'moved', 'session_expired')),
    ALTER COLUMN content_type DROP NOT NULL,
    ALTER COLUMN body DROP NOT NULL,
    ADD CONSTRAINT failure_sample_has_answer_or_signal
        CHECK (signal IS NOT NULL OR (content_type IS NOT NULL AND body IS NOT NULL));
