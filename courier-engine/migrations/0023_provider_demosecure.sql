-- Provider 'demosecure' (Demo Secure Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demosecure/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('440f0e70-1a05-40f1-b96b-b78b6359e9b2', 'demosecure', 'Demo Secure Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '3557d95d-8db6-41d3-bf38-1b9913c84d76', id, 'demosecure', 'scrape', 'adapter.demosecure.jobs'
  FROM providers WHERE code = 'demosecure'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('cb288a1c-371f-4f2a-a6ad-c3515f860f0e', 'booked', 'CREATED'),
    ('d31fe926-9d0d-4f94-80ec-78525178b2f2', 'picked-up', 'PICKED_UP'),
    ('ab02a1d7-b8ac-4c36-86da-90c2b6cbdf2f', 'in-transit', 'IN_TRANSIT'),
    ('f987f498-5c47-420d-bcf4-2f2d3dd71756', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('0f01fade-80ee-4738-9340-350b47e9e878', 'delivered', 'DELIVERED'),
    ('62d1a631-56d3-44fb-a9c1-4de536cee7fb', 'undelivered', 'EXCEPTION'),
    ('e3c82030-8ddb-4e33-94cc-4ec79fa69f20', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demosecure'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demosecure';
