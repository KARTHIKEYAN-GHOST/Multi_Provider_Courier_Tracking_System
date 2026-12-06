-- Provider 'demoguard' (Demo Guard Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demoguard/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (scrape): nobody had to know it when the courier was added.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('24826e3d-0d8f-484a-990b-a7cd60ab04de', 'demoguard', 'Demo Guard Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '80e9d438-8629-49a3-960c-b05761a48f24', id, 'demoguard', 'scrape', 'adapter.demoguard.jobs'
  FROM providers WHERE code = 'demoguard'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('07923f38-93f3-4bbd-91cd-656309ae1071', 'booked', 'CREATED'),
    ('3bd4809a-c6e6-440d-8b73-a12c2b1d88b6', 'picked-up', 'PICKED_UP'),
    ('e3a583fc-cff2-4775-b0ff-486e22d76249', 'in-transit', 'IN_TRANSIT'),
    ('dd5e2ad4-0f4c-4385-9857-fd0c236be685', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('5ed97f9c-5b06-4d77-be2e-b1ecab9f7bb7', 'delivered', 'DELIVERED'),
    ('1fc95152-b23e-4b8f-a420-800a35ac2c84', 'undelivered', 'EXCEPTION'),
    ('1aa7ef98-0629-414b-bbe4-c9125c737c08', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demoguard'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demoguard';
