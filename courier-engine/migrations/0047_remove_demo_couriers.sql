-- The owner's choice (2026-12-07): nine demo couriers the AI built in live tests are removed
-- with their adapters. Their migrations (0022, 0025-0027, 0030-0032, 0045, 0046) stay, since
-- databases have applied them; this one deletes what they added and everything recorded for
-- those couriers since (test data only). democargo and demosecure stay: the manual test uses
-- them. The audit log is append-only and keeps its entries.

CREATE TEMP TABLE removed_couriers ON COMMIT DROP AS
SELECT id, code FROM providers
 WHERE code IN ('demoexpress', 'demofreight', 'demoguard', 'demolocker', 'demoparcel',
                'demopost', 'demoswift', 'demotrans', 'demovault');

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
DELETE FROM providers WHERE id IN (SELECT id FROM removed_couriers);
