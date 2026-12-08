-- Notices about a courier (Phase 7.6): an organization whose users wait on a courier is told,
-- on its webhook, when the courier goes live, fails, or turns out to have no online tracking;
-- the platform's webhook is told of every such change. They are made by a trigger on the
-- courier's status, so every path (the AI's report, discovery, an admin, automatic rounds, a
-- deploy) sends them. A notice carries identifiers and a fixed reason word only: never the
-- courier's name, a tracking number or the free-text failure (it can hold a page's text).
ALTER TABLE webhook_deliveries ALTER COLUMN intervention_id DROP NOT NULL;
ALTER TABLE webhook_deliveries
    ADD COLUMN event text NOT NULL DEFAULT 'challenge.waiting' CHECK (event IN
        ('challenge.waiting', 'courier.failed', 'courier.no_online_tracking', 'courier.live')),
    ADD COLUMN provider_id uuid REFERENCES providers (id) ON DELETE CASCADE,
    ADD COLUMN reason text CHECK (reason IN ('site_not_found', 'build_failed', 'needs_login',
        'login_refused', 'no_online_tracking', 'live')),
    ADD COLUMN notice_key text CHECK (char_length(notice_key) <= 200);
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_one_subject CHECK (
    (event = 'challenge.waiting') = (intervention_id IS NOT NULL)
    AND (event <> 'challenge.waiting') = (provider_id IS NOT NULL AND notice_key IS NOT NULL
                                          AND reason IS NOT NULL));
-- One notice per change and webhook.
CREATE UNIQUE INDEX ux_webhook_deliveries_notice ON webhook_deliveries
    (notice_key, COALESCE(organization_id, '00000000-0000-0000-0000-000000000000'))
    WHERE notice_key IS NOT NULL;

CREATE FUNCTION queue_courier_notice() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_reason text;
    v_key    text;
BEGIN
    -- The reason word, from where the courier stands (the Engine's fixed texts begin so).
    v_reason := CASE
        WHEN NEW.status = 'live' THEN 'live'
        WHEN NEW.status = 'no_online_tracking' THEN 'no_online_tracking'
        WHEN NEW.build_failure LIKE 'the courier needs a login%' THEN 'needs_login'
        WHEN NEW.waiting_for_login THEN 'login_refused'
        WHEN NEW.discovery IN ('searching', 'waiting') THEN 'site_not_found'
        ELSE 'build_failed'
    END;
    v_key := NEW.id::text || ':' || NEW.status || ':'
             || (extract(epoch FROM clock_timestamp()) * 1000000)::bigint::text;
    -- The platform's webhook (sent only when one is set; dropped otherwise).
    INSERT INTO webhook_deliveries (id, event, provider_id, reason, notice_key, organization_id)
    VALUES (gen_random_uuid(), 'courier.' || NEW.status, NEW.id, v_reason, v_key, NULL)
    ON CONFLICT DO NOTHING;
    -- Each organization with a webhook whose users wait on the courier: nobody else is told
    -- the courier exists.
    INSERT INTO webhook_deliveries (id, event, provider_id, reason, notice_key, organization_id)
    SELECT gen_random_uuid(), 'courier.' || NEW.status, NEW.id, v_reason, v_key, o.organization_id
      FROM (SELECT DISTINCT u.organization_id
              FROM tracking_requests r
              JOIN shipments s ON s.id = r.shipment_id
              JOIN users u ON u.id = r.user_id
             WHERE s.provider_id = NEW.id AND r.status = 'active'
               AND u.organization_id IS NOT NULL) o
     WHERE EXISTS (SELECT 1 FROM organization_webhooks w
                    WHERE w.organization_id = o.organization_id)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;
CREATE TRIGGER courier_notice AFTER UPDATE OF status ON providers FOR EACH ROW
    WHEN (OLD.status IS DISTINCT FROM NEW.status
          AND NEW.status IN ('failed', 'no_online_tracking', 'live'))
    EXECUTE FUNCTION queue_courier_notice();
