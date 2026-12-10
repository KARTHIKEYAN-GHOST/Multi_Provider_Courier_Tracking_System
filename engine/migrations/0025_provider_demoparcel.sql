-- Provider 'demoparcel' (Demo Parcel), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoparcel/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its owner's permission is recorded (admin set-scraping-authorized).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('11610bae-1b9b-47dc-9eac-d2b3a568422c', 'demoparcel', 'Demo Parcel', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '41707eaf-758c-41be-a7bf-d4ac8bbaced7', id, 'demoparcel', 'scrape', 'adapter.demoparcel.jobs'
  FROM providers WHERE code = 'demoparcel'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('5286d63c-d322-4143-a115-1af5f8c907ce', 'booked', 'CREATED'),
    ('46362f92-3eb1-447e-b51e-2cf2e7f2a137', 'picked-up', 'PICKED_UP'),
    ('92e88f28-440d-4bd2-88ee-fb293b469d44', 'in-transit', 'IN_TRANSIT'),
    ('a1cd1797-8fc0-4ce3-894a-627d1128cdf2', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('ab7b3dfb-30a7-4252-b825-0bbc4adbccfd', 'delivered', 'DELIVERED'),
    ('877ccb21-9c61-4d39-bfcc-e39b1628411b', 'undelivered', 'EXCEPTION'),
    ('013aa51c-5f52-4ab0-8858-46ceeec92548', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoparcel'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demoparcel';
