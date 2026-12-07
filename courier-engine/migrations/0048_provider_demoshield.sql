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
VALUES ('d74cbf54-e9b4-4c44-adec-22c5dbd593d9', 'demoshield', 'Demo Shield Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'a8b9a61a-1061-473e-8e4d-033d6ef708ab', id, 'demoshield', 'scrape', 'adapter.demoshield.jobs'
  FROM providers WHERE code = 'demoshield'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('d5d4621a-9922-47d9-86b1-db5376ba8fb6', 'booked', 'CREATED'),
    ('7a570651-e378-49ed-90ed-447c8171ad93', 'picked-up', 'PICKED_UP'),
    ('7e4ba0cf-36e3-41bf-a867-90cefaaa2fa9', 'in-transit', 'IN_TRANSIT'),
    ('757530da-8295-4fd4-b50c-a9f461468c18', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('7af359d8-7bff-4d3d-a709-14908e43592f', 'delivered', 'DELIVERED'),
    ('e0700223-2038-413c-88b6-6ecd4e647703', 'undelivered', 'EXCEPTION'),
    ('99ae1ef2-6aa1-435c-ac2a-41ac0e05c8ec', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoshield'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demoshield';
