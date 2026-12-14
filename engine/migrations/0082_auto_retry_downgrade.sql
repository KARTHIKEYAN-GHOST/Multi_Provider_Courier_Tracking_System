-- DAF fix batch (09 §8): a code routed `auto_retry` whose retry is not allowed (no attempts
-- left, or a person's answer was used) is downgraded to the agent: a FAILED job with such a
-- code stops for review instead of ending as an external failure. Same function otherwise.
CREATE OR REPLACE FUNCTION daf_courier_run_state(old_status execution_status, old_state text,
                                                 new_status execution_status, class error_class)
RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE new_status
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
$$;
