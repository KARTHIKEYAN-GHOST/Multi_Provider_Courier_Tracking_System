-- Provider 'democargo' (Demo Cargo), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/democargo/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its owner's permission is recorded (admin set-scraping-authorized).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('1938a300-2bfb-4278-819e-95b3ec48d1be', 'democargo', 'Demo Cargo', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '06eb8df0-b6fa-4bf4-bda3-d2c31d226d1e', id, 'democargo', 'scrape', 'adapter.democargo.jobs'
  FROM providers WHERE code = 'democargo'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('b3493945-678a-43ba-9844-4538155bc7c0', 'booked', 'CREATED'),
    ('46ace618-694d-4cd9-be2c-33a6219a3c5b', 'picked-up', 'PICKED_UP'),
    ('523850b1-0d7c-449d-8b46-e14c62ea49a9', 'in-transit', 'IN_TRANSIT'),
    ('2f8870f8-a8f3-4291-b334-b75947339702', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('147c1d23-565e-4455-a2f1-dbcc9af9966b', 'delivered', 'DELIVERED'),
    ('7c7c8af9-9b27-4ee2-84b7-4bbb9d0b6cd8', 'undelivered', 'EXCEPTION'),
    ('9c6e464e-d296-450d-b1b8-d7d61e0bfdf6', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'democargo'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'democargo';
