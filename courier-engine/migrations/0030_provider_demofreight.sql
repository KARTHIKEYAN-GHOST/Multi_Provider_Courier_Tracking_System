-- Provider 'demofreight' (Demo Freight), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demofreight/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (api): nobody had to know it when the courier was added.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('f17a70cd-0d24-4878-8a71-d2af809b0757', 'demofreight', 'Demo Freight', 'api',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '4579af0c-5b94-4053-ab25-3f8e96bf8916', id, 'demofreight', 'api', 'adapter.demofreight.jobs'
  FROM providers WHERE code = 'demofreight'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('f6590cae-3512-4ac6-b86e-b91af0bfa91c', 'booked', 'CREATED'),
    ('4b1309c0-3c13-444e-a6f6-3fb428bc8a64', 'picked-up', 'PICKED_UP'),
    ('60f4ed4d-4866-413c-9abd-9a85baf2b509', 'in-transit', 'IN_TRANSIT'),
    ('2585d17c-9d5f-4fb8-ae36-c92e9f2b900d', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('4fca1fe5-f51a-42a0-8df9-8cea5d3208e8', 'delivered', 'DELIVERED'),
    ('07624873-6eb8-4452-bdbe-408ce1e7ca99', 'undelivered', 'EXCEPTION'),
    ('9a9de271-0186-450e-8936-154cdf1ba4b9', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demofreight'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'api', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demofreight';
