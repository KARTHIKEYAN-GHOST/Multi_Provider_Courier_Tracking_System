-- Provider 'allcargologisticslimited' (ALLCARGO LOGISTICS LIMITED), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/allcargologisticslimited/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- (api): nobody had to know it when the courier was added.
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       credential_mode, credential_kinds, min_dispatch_interval_ms)
VALUES ('0b5657fb-d036-48ba-8b69-722758aeace5', 'allcargologisticslimited', 'ALLCARGO LOGISTICS LIMITED', 'api',
        20000, 900000, 30000, 3, 5000, 300000, false,
        'none', ARRAY[]::text[], 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT 'f55ff579-911b-4b1e-a617-339c310678ab', id, 'allcargologisticslimited', 'api', 'adapter.allcargologisticslimited.jobs'
  FROM providers WHERE code = 'allcargologisticslimited'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
    ('be480815-d84b-4d0e-9570-75fc75281889', 'booked', 'CREATED'),
    ('1b2ea963-f0d4-4f43-9be1-85e18e3dd9e1', 'picked-up', 'PICKED_UP'),
    ('42f8470b-de27-4c28-b1d2-8e35538eb65d', 'in-transit', 'IN_TRANSIT'),
    ('0901421d-83d1-48b4-a655-33dfc1cbb978', 'out-for-delivery', 'OUT_FOR_DELIVERY'),
    ('f6bf597c-f49b-4556-86cf-febb7358a84b', 'delivered', 'DELIVERED'),
    ('93d2625d-1f72-44f8-b377-1251a7900794', 'undelivered', 'EXCEPTION'),
    ('33810306-8ba0-4290-97d4-aa4d17800ff1', 'returned', 'RETURNED')
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = 'allcargologisticslimited'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

-- A courier nobody set a polling interval for is checked by itself every 2 hours, slowing to
-- 12 hours, for up to 45 days (Phase 9, A2); one somebody set keeps it. (Every expression of
-- an UPDATE reads the row as it was, so all three test the old interval.)
UPDATE providers SET status = 'live', tracking_method = 'api', build_failure = NULL,
       requires_credential = false, credential_mode = 'none',
       credential_kinds = ARRAY[]::text[], number_examples = ARRAY['100000001', '200000002']::text[],
       poll_interval_ms = CASE WHEN poll_interval_ms = 0 THEN 7200000 ELSE poll_interval_ms END,
       poll_max_interval_ms = CASE WHEN poll_interval_ms = 0 THEN 43200000
                                   ELSE poll_max_interval_ms END,
       poll_give_up_days = CASE WHEN poll_interval_ms = 0 THEN 45 ELSE poll_give_up_days END,
       updated_at = now()
 WHERE code = 'allcargologisticslimited';
