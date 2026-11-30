-- Provider 'demosecure' (Demo Secure Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demosecure/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('d1224af2-2ea2-4824-b317-599edb5ec6b4', 'demosecure', 'Demo Secure Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'be443a9d-a77c-43c5-b20f-4b3b1ae203c9', id, 'demosecure', 'scrape', 'adapter.demosecure.jobs'
  FROM providers WHERE code = 'demosecure'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('e99d9228-d7e6-46df-9fb2-3f3ea6f458f0', 'booked', 'CREATED'),
    ('696951ed-e990-4092-8e1b-b6fa6ff845c6', 'picked-up', 'PICKED_UP'),
    ('3891ec48-8acf-41c9-8d86-e7acbbdfcbbb', 'in-transit', 'IN_TRANSIT'),
    ('501af162-934b-43f5-9c83-9602c73d5179', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('9cdc7faf-a044-44ea-8305-fabb945d484d', 'delivered', 'DELIVERED'),
    ('0668f6b7-8546-405f-9e94-8ac620ba5ec8', 'undelivered', 'EXCEPTION'),
    ('c5d4890a-6bc1-4775-b8ea-dc2bc615aefc', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demosecure'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demosecure';
