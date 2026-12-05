-- Phase 1 (Review_1 features): a courier added by its name only. Nobody gave its tracking
-- address, so it is found first (discovery), approved by a platform admin, and then built as
-- before.
--
-- The courier stays 'building' all along: its tracking requests wait, it counts toward the
-- same tries and fails the same way. `discovery` says where it is:
--   searching  the repair service searches the web for the courier's official site
--              (a task of kind 'discover'; a failed one counts as a failed try)
--   waiting    a site was found (discovered_url, with discovery_evidence: what the checks
--              saw); a platform admin approves it or rejects it. It becomes the only host
--              the AI and the adapter may contact, so a person decides, once.
--   approved   tracking_url and hosts are set from it; the adapter is built.
-- NULL: the address was given when the courier was added (as before this phase).
ALTER TABLE providers
    ADD COLUMN discovery            text CHECK (discovery IN ('searching', 'waiting', 'approved')),
    ADD COLUMN discovered_url       text CHECK (length(discovered_url) <= 500),
    ADD COLUMN discovery_evidence   jsonb CHECK (pg_column_size(discovery_evidence) <= 65536),
    -- Hosts a platform admin rejected; never proposed again for this courier.
    ADD COLUMN discovery_rejected   text[] NOT NULL DEFAULT '{}',
    ADD COLUMN discovery_decided_by uuid REFERENCES users (id) ON DELETE SET NULL,
    ADD COLUMN discovery_decided_at timestamptz,
    ADD CONSTRAINT providers_discovery_waiting_check
        CHECK (discovery IS DISTINCT FROM 'waiting' OR discovered_url IS NOT NULL);

-- The timers a courier added through the API gets, for a row inserted by hand with its name
-- only (Review_1: a raw row needed six timer columns).
ALTER TABLE providers
    ALTER COLUMN timeout_ms        SET DEFAULT 20000,
    ALTER COLUMN queue_wait_max_ms SET DEFAULT 900000,
    ALTER COLUMN result_grace_ms   SET DEFAULT 30000,
    ALTER COLUMN max_attempts      SET DEFAULT 3,
    ALTER COLUMN retry_base_ms     SET DEFAULT 5000,
    ALTER COLUMN retry_max_ms      SET DEFAULT 300000;

-- The repair service's task for discovery. It writes no code: it ends 'done' with the site it
-- found, never 'published' (which means a pull request), so none of the pull-request handling
-- ever sees it.
ALTER TABLE repair_tasks DROP CONSTRAINT repair_tasks_kind_check;
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_kind_check
    CHECK (kind IN ('repair', 'new_provider', 'discover'));
ALTER TABLE repair_tasks DROP CONSTRAINT repair_tasks_status_check;
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_status_check
    CHECK (status IN ('pending', 'running', 'published', 'failed', 'done'));
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_done_check
    CHECK (status <> 'done' OR kind = 'discover');
ALTER TABLE repair_tasks ADD CONSTRAINT repair_tasks_discover_published_check
    CHECK (kind <> 'discover' OR status <> 'published');

-- A fifth alert: a found site waits for a platform admin's approval.
ALTER TABLE alerts DROP CONSTRAINT alerts_kind_check;
ALTER TABLE alerts ADD CONSTRAINT alerts_kind_check CHECK (kind IN (
    'adapter_failing', 'adapter_repaired', 'build_failed', 'challenge_waiting', 'domain_waiting'));

CREATE FUNCTION alert_domain_waiting() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- The host only (codes and ids only in an alert, 0038): the address may carry a query.
    PERFORM raise_alert('domain_waiting', NEW.code,
                        jsonb_build_object('host', substring(NEW.discovered_url from '^https?://([^/:?#]+)')),
                        NEW.code || ':' || to_char(clock_timestamp(), 'YYYY-MM-DD"T"HH24:MI:SS.US'));
    RETURN NULL;
END;
$$;
CREATE TRIGGER alert_domain_waiting
    AFTER UPDATE OF discovery ON providers
    FOR EACH ROW WHEN (NEW.discovery = 'waiting' AND OLD.discovery IS DISTINCT FROM 'waiting')
    EXECUTE FUNCTION alert_domain_waiting();
