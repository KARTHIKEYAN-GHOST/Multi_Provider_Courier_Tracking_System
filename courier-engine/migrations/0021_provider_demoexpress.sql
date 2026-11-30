-- Provider 'demoexpress' (Demo Express), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoexpress/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its owner's permission is recorded (admin set-scraping-authorized).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('1016dfd9-446e-438a-ac5a-9eccf20d9e57', 'demoexpress', 'Demo Express', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'baf673f0-48ab-4090-b31c-c5f6dceaf254', id, 'demoexpress', 'scrape', 'adapter.demoexpress.jobs'
  FROM providers WHERE code = 'demoexpress'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('4b50180a-d7a1-43e8-8dcb-4e6bf1761115', 'booked', 'CREATED'),
    ('623f91a0-94a0-4f70-b2d4-9fbaa352ac3e', 'picked-up', 'PICKED_UP'),
    ('1c0fd1cc-3ddb-4f92-8d82-dd1a8c7530d7', 'in-transit', 'IN_TRANSIT'),
    ('a1f06e44-bf27-44bf-b71f-29e626f48dfc', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('13ffbb4a-9ded-4aec-ad66-783c49c79086', 'delivered', 'DELIVERED'),
    ('349784e5-90ee-4e96-9d7d-4a5ee82bef0a', 'undelivered', 'EXCEPTION'),
    ('003d8b44-302e-4a44-9f58-437783438713', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoexpress'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demoexpress';
