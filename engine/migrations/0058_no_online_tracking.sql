-- Some couriers have no online tracking at all: no website of their own, or a website with no
-- way to track a consignment (the owner, 2026-12-08). Such a courier is no failure to retry:
-- it gets a status of its own, tells the waiting users plainly, and is looked at again by
-- itself after 60 days (ENGINE_NO_TRACKING_RECHECK_DAYS), only while somebody waits on it.
-- A new status rather than 'failed' with a flag: every 'failed' branch (retry, 409, retention,
-- logins) would otherwise need an exception.
ALTER TABLE providers DROP CONSTRAINT providers_status_check;
ALTER TABLE providers ADD CONSTRAINT providers_status_check
    CHECK (status IN ('building', 'live', 'failed', 'no_online_tracking'));
ALTER TABLE providers
    -- Who said so, why (a fixed sentence, shown to platform admins only), since when, and when
    -- it is looked at again. Kept through a re-check round: they mark it as one.
    ADD COLUMN no_tracking_reason text CHECK (char_length(no_tracking_reason) <= 500),
    ADD COLUMN no_tracking_by text CHECK (no_tracking_by IN ('discovery', 'agent', 'admin')),
    ADD COLUMN no_tracking_since timestamptz,
    ADD COLUMN recheck_at timestamptz,
    -- Phase 7.4: a failed build starts again by itself after 1, 3 and 7 days (rounds 2-4).
    ADD COLUMN build_round integer NOT NULL DEFAULT 1 CHECK (build_round BETWEEN 1 AND 100),
    ADD COLUMN next_round_at timestamptz,
    ADD CONSTRAINT providers_no_tracking_reason CHECK
        (status <> 'no_online_tracking' OR (no_tracking_reason IS NOT NULL
                                             AND no_tracking_since IS NOT NULL));
CREATE INDEX ix_providers_due_rounds ON providers (next_round_at) WHERE status = 'failed';
CREATE INDEX ix_providers_recheck ON providers (recheck_at) WHERE status = 'no_online_tracking';

-- A discovery or a build may end with this verdict; such a try is not counted as a failure.
ALTER TABLE repair_tasks ADD COLUMN no_online_tracking boolean NOT NULL DEFAULT false;
