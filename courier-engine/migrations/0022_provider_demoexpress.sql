-- Provider 'demoexpress' (Demo Express), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoexpress/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its owner's permission is recorded (admin set-scraping-authorized).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('edb0cbd6-6b42-4ccd-a379-7b01e65c50dc', 'demoexpress', 'Demo Express', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '78d76eab-0c4f-4a95-9428-fbc78f7d6b90', id, 'demoexpress', 'scrape', 'adapter.demoexpress.jobs'
  FROM providers WHERE code = 'demoexpress'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('a231f2e7-514b-4dee-a2fe-fe071ce89563', 'booked', 'CREATED'),
    ('2ea57e8e-ed52-4af9-8764-f0a93a12060d', 'picked-up', 'PICKED_UP'),
    ('d812a806-f79e-4f1d-a3de-d3fce50467eb', 'in-transit', 'IN_TRANSIT'),
    ('5f710c34-9e63-45e7-b2a2-4e8bd7bb02e9', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('57426cbd-679a-4808-a66c-1d2a276db015', 'delivered', 'DELIVERED'),
    ('71360105-146f-499f-8ceb-ae776438f888', 'undelivered', 'EXCEPTION'),
    ('cdbe23d1-09bc-4523-9729-402c7ee08774', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoexpress'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demoexpress';
