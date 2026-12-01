-- Provider 'demopost' (Demo Post), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demopost/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (scrape): nobody had to know it when the courier was added.
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('55775357-5254-48bc-9c36-18228c1a5508', 'demopost', 'Demo Post', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'fc3a94a4-11b9-48b3-9e7d-040c693645e7', id, 'demopost', 'scrape', 'adapter.demopost.jobs'
  FROM providers WHERE code = 'demopost'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('0cf83377-5a24-4877-9d5b-4f1dd895b9f4', 'booked', 'CREATED'),
    ('401dcc64-1520-4a92-8d5e-74222b6e7cb3', 'picked-up', 'PICKED_UP'),
    ('2d6b68c1-f910-4d38-9b31-1d9b842e5c6d', 'in-transit', 'IN_TRANSIT'),
    ('a1cb3d39-8f4a-423e-a95e-16763a79e757', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('8a602db9-10fe-4c5f-9958-2153957148cc', 'delivered', 'DELIVERED'),
    ('a9358588-c483-4111-b02d-4b2928d39834', 'undelivered', 'EXCEPTION'),
    ('6b18dcce-de91-40cc-adc6-da1a9517a80b', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demopost'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demopost';
