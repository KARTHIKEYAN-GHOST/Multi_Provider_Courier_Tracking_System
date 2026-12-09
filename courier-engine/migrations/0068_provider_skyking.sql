-- Provider 'skyking' (SkyKing), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/skyking/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (scrape): nobody had to know it when the courier was added.
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       credential_mode, credential_kinds, min_dispatch_interval_ms)
VALUES ('abf88d26-9c80-42b1-a279-93522b690483', 'skyking', 'SkyKing', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false,
        'none', ARRAY[]::text[], 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '7ca06c69-dfb3-47dc-83a9-b60e94341712', id, 'skyking', 'scrape', 'adapter.skyking.jobs'
  FROM providers WHERE code = 'skyking'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('e4ea2c78-b407-42a0-a1b4-beae7a5ac1c4', 'booked', 'CREATED'),
    ('2f760016-0e5d-4ef4-8f64-db3727f2c5ff', 'picked-up', 'PICKED_UP'),
    ('535d4cfa-103d-4374-8b26-71161e566f73', 'in-transit', 'IN_TRANSIT'),
    ('754bd123-921f-4264-9cac-6a1956a762a0', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('0ccb7a72-c382-4171-ad8b-2e0a6faef1cf', 'delivered', 'DELIVERED'),
    ('3824aaf4-8639-429a-b597-829ea2d6efdf', 'undelivered', 'EXCEPTION'),
    ('7717d893-89ad-4097-9f04-2c867e778714', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'skyking'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

-- A courier nobody set a polling interval for is checked by itself every 2 hours, slowing to
-- 12 hours, for up to 45 days (Phase 9, A2); one somebody set keeps it. (Every expression of
-- an UPDATE reads the row as it was, so all three test the old interval.)
UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       requires_credential = false, credential_mode = 'none',
       credential_kinds = ARRAY[]::text[], number_examples = ARRAY['512903784', '730158264']::text[],
       poll_interval_ms = CASE WHEN poll_interval_ms = 0 THEN 7200000 ELSE poll_interval_ms END,
       poll_max_interval_ms = CASE WHEN poll_interval_ms = 0 THEN 43200000
                                   ELSE poll_max_interval_ms END,
       poll_give_up_days = CASE WHEN poll_interval_ms = 0 THEN 45 ELSE poll_give_up_days END,
       updated_at = now()
 WHERE code = 'skyking';
