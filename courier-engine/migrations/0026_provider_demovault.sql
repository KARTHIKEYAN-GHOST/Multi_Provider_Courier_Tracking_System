-- Provider 'demovault' (Demo Vault Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demovault/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('4a49b06d-c9e6-4bfb-b1fd-9aadb38869a9', 'demovault', 'Demo Vault Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '2ddef22e-531e-426a-9648-fed500bae1a7', id, 'demovault', 'scrape', 'adapter.demovault.jobs'
  FROM providers WHERE code = 'demovault'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('dc17ea85-2be9-4e71-8444-3845ad84d05c', 'booked', 'CREATED'),
    ('69f48077-d834-4f12-921f-57ace73f3c41', 'picked-up', 'PICKED_UP'),
    ('fa44eb9a-fdd6-4902-984f-90235ad856a3', 'in-transit', 'IN_TRANSIT'),
    ('6d537dde-cfe0-41d4-84fe-dc851b1aafcc', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('5bc1c976-e9cf-427d-bf2c-4391585003c8', 'delivered', 'DELIVERED'),
    ('d81d3d77-6099-4c2d-9fa9-77a42a9b5501', 'undelivered', 'EXCEPTION'),
    ('d1336f63-9c88-4e25-ab75-5c854f59bd13', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demovault'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demovault';
