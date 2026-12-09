-- The owner's choice (2026-12-09): 'skyking', a real courier the AI built in a live test (pull
-- request #33 into the temporary live-test branch), reached main when live-test was merged
-- (pull request #34). It is removed with its adapter, so the system holds no real couriers and
-- the next request for SkyKing builds it from nothing again. Its migration (0068) stays, since
-- databases have applied it; this one deletes what it added and everything recorded for that
-- courier since (test data only), the same way as 0047 and 0050. Tables added since then point at
-- a courier with ON DELETE CASCADE (aliases, failures, webhook deliveries, mapping proposals),
-- except a successor link, which is cleared first. The audit log keeps its entries.

CREATE TEMP TABLE removed_couriers ON COMMIT DROP AS
SELECT id, code FROM providers WHERE code = 'skyking';

CREATE TEMP TABLE removed_adapters ON COMMIT DROP AS
SELECT a.id FROM adapters a WHERE a.provider_id IN (SELECT id FROM removed_couriers);

CREATE TEMP TABLE removed_shipments ON COMMIT DROP AS
SELECT s.id FROM shipments s WHERE s.provider_id IN (SELECT id FROM removed_couriers);

CREATE TEMP TABLE removed_jobs ON COMMIT DROP AS
SELECT j.id FROM tracking_jobs j
 WHERE j.shipment_id IN (SELECT id FROM removed_shipments)
    OR j.adapter_id IN (SELECT id FROM removed_adapters);

-- What was found for those shipments, then the lookups (their attempts, logs, failure samples
-- and challenges go with them: ON DELETE CASCADE).
DELETE FROM tracking_events WHERE shipment_id IN (SELECT id FROM removed_shipments);
DELETE FROM raw_tracking_responses
 WHERE shipment_id IN (SELECT id FROM removed_shipments) OR job_id IN (SELECT id FROM removed_jobs);
DELETE FROM dead_letters WHERE job_id IN (SELECT id FROM removed_jobs);
DELETE FROM tracking_jobs WHERE id IN (SELECT id FROM removed_jobs);
DELETE FROM tracking_requests WHERE shipment_id IN (SELECT id FROM removed_shipments);
DELETE FROM shipments WHERE id IN (SELECT id FROM removed_shipments);

-- Messages not sent yet would go to queues that no longer exist.
DELETE FROM outbox_messages o
 USING removed_couriers c
 WHERE o.routing_key IN ('job.track.v1.' || c.code, 'job.resume.v1.' || c.code);

-- The adapters and what belongs to the couriers themselves.
DELETE FROM adapter_versions WHERE adapter_id IN (SELECT id FROM removed_adapters);
DELETE FROM worker_tokens WHERE adapter_id IN (SELECT id FROM removed_adapters);
DELETE FROM adapters WHERE id IN (SELECT id FROM removed_adapters);
DELETE FROM adapter_failure_samples
 WHERE provider_id IN (SELECT id FROM removed_couriers)
    OR adapter_key IN (SELECT code FROM removed_couriers);
DELETE FROM provider_credentials WHERE provider_id IN (SELECT id FROM removed_couriers);
DELETE FROM provider_status_mappings WHERE provider_id IN (SELECT id FROM removed_couriers);
DELETE FROM repair_tasks WHERE adapter_key IN (SELECT code FROM removed_couriers);
DELETE FROM alerts WHERE provider_code IN (SELECT code FROM removed_couriers);
UPDATE providers SET successor_id = NULL WHERE successor_id IN (SELECT id FROM removed_couriers);
DELETE FROM providers WHERE id IN (SELECT id FROM removed_couriers);
