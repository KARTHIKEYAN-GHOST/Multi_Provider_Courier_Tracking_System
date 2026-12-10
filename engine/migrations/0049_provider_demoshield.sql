-- Provider 'demoshield' (Demo Shield Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoshield/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (scrape): nobody had to know it when the courier was added.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('62830677-c863-42e1-938a-c3043605f001', 'demoshield', 'Demo Shield Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '530c0e38-d393-48b8-ad6b-2921b40430ce', id, 'demoshield', 'scrape', 'adapter.demoshield.jobs'
  FROM providers WHERE code = 'demoshield'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('dda81557-4c90-4161-880f-db6b3f5aa16b', 'booked', 'CREATED'),
    ('a1845aac-c539-41d5-8fac-881edb498442', 'picked-up', 'PICKED_UP'),
    ('f54e25e1-d805-48db-8ba3-ea753ac7485a', 'in-transit', 'IN_TRANSIT'),
    ('3dcf1b9a-b911-4498-b13d-20fa0d380b8a', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('b68fafa0-2814-4751-b372-8fe80dead4f5', 'delivered', 'DELIVERED'),
    ('8dd67d57-164b-4814-a27b-9abba8400439', 'undelivered', 'EXCEPTION'),
    ('c3f81024-13a7-4f00-8c6e-8b068ca03ae9', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoshield'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demoshield';
