-- Provider 'demosecure' (Demo Secure Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demosecure/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('37313c64-bf41-451d-94e1-fea18dc9659e', 'demosecure', 'Demo Secure Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'a2dd5ec6-3b70-4199-922c-1782c3706d10', id, 'demosecure', 'scrape', 'adapter.demosecure.jobs'
  FROM providers WHERE code = 'demosecure'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('4d0fd7ab-baa3-4ed5-98fd-11f0864607ee', 'booked', 'CREATED'),
    ('45c680db-4bca-42c8-a2b6-371af035ab3e', 'picked-up', 'PICKED_UP'),
    ('c13f3a45-683b-44be-9362-7171c34643e0', 'in-transit', 'IN_TRANSIT'),
    ('c0b32a27-1af2-429c-aeb2-b62677b43193', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('33d574d0-9365-485e-8293-c8eb54df66e0', 'delivered', 'DELIVERED'),
    ('9e32d55d-8c45-4ac8-aa3c-3491ab7fc6e7', 'undelivered', 'EXCEPTION'),
    ('41a047d9-ba87-44fe-bcef-ed56bc60254e', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demosecure'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demosecure';
