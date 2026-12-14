-- DAF Phase 9: the operator is told (02 §13.7, 03 §2.5: "a handoff never silently stops"), and
-- a run the kill switch stops ends `disabled` (09 §13).
--
-- 1. One alert kind, `needs_attention`, with a reason word, and one platform webhook event,
--    `operator.attention`: an escalated handoff, a code that keeps coming back, a lookup only a
--    person can settle, a held result that ran out, a transport stop, repeated rejected input.
--    Identifiers and the reason word only.
ALTER TABLE alerts DROP CONSTRAINT alerts_kind_check;
ALTER TABLE alerts ADD CONSTRAINT alerts_kind_check CHECK (kind IN (
    'adapter_failing', 'adapter_repaired', 'build_failed', 'challenge_waiting', 'domain_waiting',
    'adapter_degraded', 'needs_person', 'site_chosen', 'courier_unreachable', 'login_refused',
    'login_expiring', 'needs_attention'));

ALTER TABLE webhook_deliveries DROP CONSTRAINT webhook_deliveries_event_check;
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_event_check CHECK (event IN (
    'challenge.waiting', 'courier.failed', 'courier.no_online_tracking', 'courier.live',
    'shipment.status_changed', 'login.refused', 'login.expiring', 'operator.attention'));
DO $$
DECLARE
    name text;
BEGIN
    SELECT c.conname INTO STRICT name FROM pg_constraint c
     WHERE c.conrelid = 'webhook_deliveries'::regclass AND c.contype = 'c'
       AND pg_get_constraintdef(c.oid) LIKE '%site_not_found%';
    EXECUTE format('ALTER TABLE webhook_deliveries DROP CONSTRAINT %I', name);
END $$;
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_reason_check CHECK (reason IN (
    'site_not_found', 'build_failed', 'needs_login', 'login_refused', 'no_online_tracking', 'live',
    'handoff_escalated', 'handoff_recurring', 'person_needed', 'hold_timeout', 'transport_stopped',
    'input_repeating'));
ALTER TABLE webhook_deliveries DROP CONSTRAINT webhook_deliveries_one_subject;
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_one_subject CHECK (
    CASE
        WHEN event = 'challenge.waiting'
            THEN intervention_id IS NOT NULL AND provider_id IS NULL AND shipment_id IS NULL
        WHEN event LIKE 'courier.%' OR event = 'operator.attention'
            THEN intervention_id IS NULL AND provider_id IS NOT NULL AND notice_key IS NOT NULL
                 AND reason IS NOT NULL AND shipment_id IS NULL
        WHEN event LIKE 'login.%'
            THEN intervention_id IS NULL AND provider_id IS NOT NULL AND notice_key IS NOT NULL
                 AND shipment_id IS NULL
        ELSE intervention_id IS NULL AND provider_id IS NULL AND shipment_id IS NOT NULL
             AND notice_key IS NOT NULL AND shipment_status IS NOT NULL
    END);

-- Tells the operator: an alert for the platform admins and the platform's webhook (sent only
-- when one is set). `p_key` makes it once per event. Never fails the change that calls it.
CREATE FUNCTION daf_attention(p_reason text, p_provider uuid, p_details jsonb, p_key text)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM raise_alert('needs_attention', (SELECT code FROM providers WHERE id = p_provider),
                        coalesce(p_details, '{}'::jsonb) || jsonb_build_object('reason', p_reason),
                        p_reason || ':' || p_key);
    IF p_provider IS NOT NULL THEN
        INSERT INTO webhook_deliveries (id, event, provider_id, reason, notice_key, organization_id)
        VALUES (gen_random_uuid(), 'operator.attention', p_provider, p_reason,
                left(p_reason || ':' || p_key, 200), NULL)
        ON CONFLICT DO NOTHING;
    END IF;
EXCEPTION WHEN OTHERS THEN
    RAISE WARNING 'attention % not raised: %', p_reason, SQLERRM;
END;
$$;

-- The courier (provider) of a job.
CREATE FUNCTION daf_job_provider(p_job uuid) RETURNS uuid LANGUAGE sql STABLE AS $$
    SELECT s.provider_id FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
     WHERE j.id = p_job
$$;

-- 2. The kill switch: a run it stops ends `disabled`, from every state it may stop in.
ALTER TABLE tracking_jobs DROP CONSTRAINT ck_tracking_jobs_run_state;
ALTER TABLE tracking_jobs ADD CONSTRAINT ck_tracking_jobs_run_state CHECK (
    run_state IN ('created', 'running:queue', 'running:lookup', 'waiting_input:lookup', 'complete',
                  'cleared', 'agent_review_required', 'held_aborted', 'held_timeout', 'disabled')
    OR run_state ~ '^ended_external:[A-Z][A-Z0-9_]*$'
    OR run_state ~ '^held:[a-z][a-z0-9_]*$');
INSERT INTO daf_run_transitions (task_id, from_state, to_state, guard) VALUES
    ('courier-tracking', 'created', 'disabled', NULL),
    ('courier-tracking', 'running:queue', 'disabled', NULL),
    ('courier-tracking', 'running:lookup', 'disabled', NULL),
    ('courier-tracking', 'waiting_input:lookup', 'disabled', NULL),
    ('courier-tracking', 'held:before_delivery', 'disabled', NULL)
ON CONFLICT DO NOTHING;

-- The run state: as in 0082, and a run the Engine closed with DISABLED is `disabled`.
CREATE OR REPLACE FUNCTION daf_courier_run_state(old_status execution_status, old_state text,
                                                 new_status execution_status, class error_class)
RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE WHEN new_status = 'FAILED' AND class::text = 'DISABLED' THEN 'disabled'
    ELSE CASE new_status
        WHEN 'PENDING' THEN 'created'
        WHEN 'QUEUED' THEN CASE
            WHEN old_status IN ('WAITING_FOR_OTP', 'WAITING_FOR_CAPTCHA') THEN 'running:lookup'
            WHEN old_status = 'QUEUED' THEN old_state
            ELSE 'running:queue' END
        WHEN 'PROCESSING' THEN 'running:lookup'
        WHEN 'WAITING_FOR_OTP' THEN 'waiting_input:lookup'
        WHEN 'WAITING_FOR_CAPTCHA' THEN 'waiting_input:lookup'
        WHEN 'RETRYING' THEN 'running:queue'
        WHEN 'COMPLETED' THEN 'complete'
        WHEN 'CANCELLED' THEN 'cleared'
        ELSE CASE
            -- The code's own route, else (an AMBIGUOUS_ code without one) the AMBIGUOUS_* route.
            WHEN COALESCE(
                    (SELECT r.disposition FROM daf_routes r
                      WHERE r.task_id = 'courier-tracking' AND r.code = COALESCE(class::text, 'UNKNOWN')),
                    (SELECT r.disposition FROM daf_routes r
                      WHERE r.task_id = 'courier-tracking' AND r.code = 'AMBIGUOUS_*'
                        AND class::text LIKE 'AMBIGUOUS\_%')) IN ('agent', 'auto_retry')
                THEN 'agent_review_required'
            ELSE 'ended_external:' || COALESCE(class::text, 'UNKNOWN') END
        END
    END
$$;

-- The route of the new code, as task.json writes it.
INSERT INTO daf_routes (task_id, code, disposition) VALUES ('courier-tracking', 'DISABLED', 'message_only')
ON CONFLICT DO NOTHING;
