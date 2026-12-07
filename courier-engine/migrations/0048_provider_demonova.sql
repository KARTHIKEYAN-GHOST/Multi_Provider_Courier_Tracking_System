-- Provider 'demonova' (Demo Nova), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demonova/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (scrape): nobody had to know it when the courier was added.
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('ed0b88fd-35bf-4875-b3ac-49cfa00e8964', 'demonova', 'Demo Nova', 'scrape',
        20000, 900000, 30000, 3, 5000, 300000, false, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'ce4d827a-49dc-4020-980b-47d9970efec8', id, 'demonova', 'scrape', 'adapter.demonova.jobs'
  FROM providers WHERE code = 'demonova'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('6549da89-d888-4a96-b49e-28fa821b79e8', 'booked', 'CREATED'),
    ('e13b6610-177e-4b66-8546-f23cfff4f3cd', 'picked-up', 'PICKED_UP'),
    ('d3f1a282-1fbd-489e-b979-5f3dda0bfb95', 'in-transit', 'IN_TRANSIT'),
    ('416c94f6-9b92-47ee-b6c3-aa837d0bfa95', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('38947705-877e-49da-8dd6-64e504bf3f2b', 'delivered', 'DELIVERED'),
    ('8063cb7d-6654-490c-91c2-9928adf34baf', 'undelivered', 'EXCEPTION'),
    ('0b4ac4c4-df43-4418-b560-a8a3a108c3d1', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demonova'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'scrape', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demonova';
