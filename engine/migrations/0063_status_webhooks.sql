-- Phase 9, A10: an organization's webhook is told when a shipment its users wait on changes
-- status, and (A22) when a login is refused or about to expire. A notice carries identifiers
-- and status words only: never a number, a courier's wording or a name. (The table's own
-- `status` column is the delivery's state, so the shipment's statuses get their own names.)
ALTER TABLE webhook_deliveries
    ADD COLUMN shipment_id uuid REFERENCES shipments (id) ON DELETE CASCADE,
    ADD COLUMN shipment_status text,
    ADD COLUMN previous_status text;
ALTER TABLE webhook_deliveries DROP CONSTRAINT webhook_deliveries_event_check;
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_event_check CHECK (event IN (
    'challenge.waiting', 'courier.failed', 'courier.no_online_tracking', 'courier.live',
    'shipment.status_changed', 'login.refused', 'login.expiring'));
-- Each event names exactly its own subject.
ALTER TABLE webhook_deliveries DROP CONSTRAINT webhook_deliveries_one_subject;
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_one_subject CHECK (
    CASE
        WHEN event = 'challenge.waiting'
            THEN intervention_id IS NOT NULL AND provider_id IS NULL AND shipment_id IS NULL
        WHEN event LIKE 'courier.%'
            THEN intervention_id IS NULL AND provider_id IS NOT NULL AND notice_key IS NOT NULL
                 AND reason IS NOT NULL AND shipment_id IS NULL
        WHEN event LIKE 'login.%'
            THEN intervention_id IS NULL AND provider_id IS NOT NULL AND notice_key IS NOT NULL
                 AND shipment_id IS NULL
        ELSE intervention_id IS NULL AND provider_id IS NULL AND shipment_id IS NOT NULL
             AND notice_key IS NOT NULL AND shipment_status IS NOT NULL
    END);

-- One notice per organization with an active request on the shipment and a webhook. Only
-- the courier's answers change `current_status` (an update a user records never does, D6), so
-- a manual update sends nothing.
CREATE FUNCTION queue_status_notice() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_key text;
BEGIN
    v_key := NEW.id::text || ':' || NEW.current_status::text || ':'
             || (extract(epoch FROM clock_timestamp()) * 1000000)::bigint::text;
    INSERT INTO webhook_deliveries
        (id, event, shipment_id, shipment_status, previous_status, notice_key, organization_id)
    SELECT gen_random_uuid(), 'shipment.status_changed', NEW.id, NEW.current_status::text,
           OLD.current_status::text, v_key, o.organization_id
      FROM (SELECT DISTINCT u.organization_id
              FROM tracking_requests r
              JOIN users u ON u.id = r.user_id
             WHERE r.shipment_id = NEW.id AND r.status = 'active'
               AND u.organization_id IS NOT NULL) o
     WHERE EXISTS (SELECT 1 FROM organization_webhooks w
                    WHERE w.organization_id = o.organization_id)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;
CREATE TRIGGER shipment_status_notice AFTER UPDATE OF current_status ON shipments
    FOR EACH ROW WHEN (OLD.current_status IS DISTINCT FROM NEW.current_status)
    EXECUTE FUNCTION queue_status_notice();

-- A20: the user whose lookup raised a CAPTCHA on a public shipment may answer it, so
-- their organization's webhook is told too (the platform's still is).
CREATE OR REPLACE FUNCTION queue_challenge_webhook() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_requester_org uuid;
BEGIN
    IF NEW.organization_id IS NULL THEN
        INSERT INTO webhook_deliveries (id, intervention_id, organization_id)
        VALUES (gen_random_uuid(), NEW.id, NULL);
        IF NEW.kind = 'captcha' AND NEW.requester_id IS NOT NULL THEN
            SELECT u.organization_id INTO v_requester_org FROM users u WHERE u.id = NEW.requester_id;
            IF v_requester_org IS NOT NULL AND EXISTS (
                SELECT 1 FROM organization_webhooks w WHERE w.organization_id = v_requester_org)
            THEN
                INSERT INTO webhook_deliveries (id, intervention_id, organization_id)
                VALUES (gen_random_uuid(), NEW.id, v_requester_org)
                ON CONFLICT DO NOTHING;
            END IF;
        END IF;
    ELSIF EXISTS (SELECT 1 FROM organization_webhooks w WHERE w.organization_id = NEW.organization_id) THEN
        INSERT INTO webhook_deliveries (id, intervention_id, organization_id)
        VALUES (gen_random_uuid(), NEW.id, NEW.organization_id);
    END IF;
    RETURN NULL;
END;
$$;
