-- Audit 2026-12-04 M16: a repair the AI service checked in dry run (nothing pushed) was stored
-- as an ordinary failure, so a dry run looked like a broken repair. The task still ends
-- 'failed' (no fix was deployed, and the repair waits as after any task without a fix); this
-- marks it as a dry run, which the listings show instead of a failure.
ALTER TABLE repair_tasks ADD COLUMN dry_run boolean NOT NULL DEFAULT false;

-- Audit 2026-12-04 L4: a dead letter that is no readable job message has no message id, so a
-- redelivery (the record was stored, the acknowledgement lost) stored it again. It is now
-- known by its queue and the hash of its body. And dead letters were never deleted: they hold
-- the tracking numbers of their messages, and are now deleted with the shipments' retention.
ALTER TABLE dead_letters ADD COLUMN body_sha256 bytea;
CREATE UNIQUE INDEX ux_dead_letters_unreadable ON dead_letters (source_queue, body_sha256)
    WHERE body_sha256 IS NOT NULL;
CREATE INDEX ix_dead_letters_created ON dead_letters (created_at);
