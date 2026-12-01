-- Provider 'demolocker' (Demo Locker Logistics), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demolocker/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login and recorded permission) and only the adapter is
-- added; elsewhere the row is created here. Either way the courier is live afterwards.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('4e2e920f-9f13-4d87-80d4-d667a277b546', 'demolocker', 'Demo Locker Logistics', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'aaf14510-c71f-49ed-87b7-69b3fd7b6be3', id, 'demolocker', 'scrape', 'adapter.demolocker.jobs'
  FROM providers WHERE code = 'demolocker'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('ec296944-501c-4e9e-91fc-f1f0b9037716', 'booked', 'CREATED'),
    ('df38d7cd-5e0e-4f8a-b007-e1069ca7d893', 'picked-up', 'PICKED_UP'),
    ('a6652cec-7339-43c2-8773-f08d1741aa63', 'in-transit', 'IN_TRANSIT'),
    ('a70ae7d6-ca01-4880-93ea-3f94a13d9e0b', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('0da52853-0bf8-45d6-8a96-787bdebc3adc', 'delivered', 'DELIVERED'),
    ('39d0b482-dd9e-400d-931b-1db6461d05d8', 'undelivered', 'EXCEPTION'),
    ('16f202a3-26f4-44a2-a97e-8f7695c5df18', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demolocker'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', build_failure = NULL, updated_at = now()
 WHERE code = 'demolocker';
