-- Provider 'demoexpress' (Demo Express), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoexpress/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its owner's permission is recorded (admin set-scraping-authorized).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('34549f69-1710-4c5c-9966-69d83b18cf58', 'demoexpress', 'Demo Express', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'a7135ac9-256a-435d-91ae-4a8895156981', id, 'demoexpress', 'scrape', 'adapter.demoexpress.jobs'
  FROM providers WHERE code = 'demoexpress'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('f68af3cc-5eaf-412c-8651-7788fa8c8a24', 'booked', 'CREATED'),
    ('eb613ac8-f066-468d-8a7b-971b201d567b', 'picked-up', 'PICKED_UP'),
    ('61db8e58-20a9-48ce-ae85-c98bccc2d2f0', 'in-transit', 'IN_TRANSIT'),
    ('d82b88e9-83ef-4bd8-928a-fc1ddf9a9e5e', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('abb45253-cb37-40ae-96c4-f0b372a43bd9', 'delivered', 'DELIVERED'),
    ('ee145d62-19f4-4e35-adc5-feddec0b9c63', 'undelivered', 'EXCEPTION'),
    ('74be7d3c-276a-4d83-9c49-4e13afbfdadc', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoexpress'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demoexpress';
