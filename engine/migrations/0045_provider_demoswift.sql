-- Provider 'demoswift' (Demo Swift), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoswift/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (scrape): nobody had to know it when the courier was added.
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('be35181f-ddd4-4f2a-9c20-43a0c3623cb4', 'demoswift', 'Demo Swift', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '0a6ede74-3933-4b2d-b9c3-645499985b67', id, 'demoswift', 'scrape', 'adapter.demoswift.jobs'
  FROM providers WHERE code = 'demoswift'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('56305ca4-4b9a-4d79-b209-d26327167425', 'booked', 'CREATED'),
    ('3dfce385-7005-44be-a05e-6b79e7901723', 'picked-up', 'PICKED_UP'),
    ('d9fe5dff-738d-4a7c-a18e-e599214c690b', 'in-transit', 'IN_TRANSIT'),
    ('a7a0129c-dd43-48f8-a448-e1810d69e0c3', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('7feb690b-2fdc-482c-89ea-cced00d0e0ef', 'delivered', 'DELIVERED'),
    ('4fb419df-a678-4e6b-992f-d15241dcba52', 'undelivered', 'EXCEPTION'),
    ('3b0038de-c2ea-4f75-8f86-fb2fac561f78', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoswift'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demoswift';
