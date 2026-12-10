-- Provider 'demotrans' (Demo Trans), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/demotrans/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (api): nobody had to know it when the courier was added.
-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential).
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       min_dispatch_interval_ms)
VALUES ('0d6ebfb8-1c44-409b-9322-a21fca56d4ea', 'demotrans', 'Demo Trans', 'api',
        20000, 900000, 30000, 3, 5000, 300000, true, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '08698e97-0e6e-456c-b8a4-bbc162e102a7', id, 'demotrans', 'api', 'adapter.demotrans.jobs'
  FROM providers WHERE code = 'demotrans'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('953a8863-6da9-4a1a-8d3b-ef9b2f1bf2b6', 'booked', 'CREATED'),
    ('0c4929cc-56cf-4e56-9031-d4de8ca36a7b', 'picked-up', 'PICKED_UP'),
    ('33634dbb-789e-41b9-837e-f44597c52b9a', 'in-transit', 'IN_TRANSIT'),
    ('e7323fe5-3956-453f-9d42-aa56db110ab6', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('75e57622-103c-487b-9e61-245a48c940b3', 'delivered', 'DELIVERED'),
    ('6451dddf-ae7a-4487-ba8d-c8d6e90cf330', 'undelivered', 'EXCEPTION'),
    ('4e29caca-e617-472b-86a7-fe62c9b234ec', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'demotrans'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = 'api', build_failure = NULL,
       updated_at = now()
 WHERE code = 'demotrans';
