-- DAF fix batch (13 §3): an event's lifecyclePhase is its courier task's lifecycle state
-- (daf_task_lifecycle, Phase 6), not always 'production'. A courier without a lifecycle row
-- (one that was never onboarded through it) is in production, as before. Same function
-- otherwise.
CREATE OR REPLACE FUNCTION telemetry_append(p_at timestamptz, p_run uuid, p_writer text, p_type text,
                                 p_attempt integer, p_launch uuid, p_stage text, p_transport text,
                                 p_data jsonb) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    v_started  timestamptz;
    v_seq      bigint;
    v_version  text;
    v_script   jsonb;
    v_env      text := current_setting('daf.env_digest', true);
    v_task     text := current_setting('daf.task_version', true);
    v_id       uuid := gen_random_uuid();
    v_event    jsonb;
BEGIN
    IF p_run IS NOT NULL THEN
        SELECT started_at INTO v_started FROM telemetry_runs WHERE run_id = p_run;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'telemetry: run % has no run state', p_run;
        END IF;
        IF NOT telemetry_run_open(p_run) THEN
            RAISE EXCEPTION 'telemetry: run % has ended', p_run;
        END IF;
        SELECT l.adapter_version INTO v_version
          FROM adapter_execution_logs l
         WHERE l.job_id = p_run
         ORDER BY l.created_at DESC, l.execution_id DESC LIMIT 1;
        v_script := CASE WHEN v_version IS NULL THEN telemetry_missing('not_applicable')
                         ELSE to_jsonb(telemetry_digest12(telemetry_adapter_key(p_run) || '@' || v_version)) END;
    ELSE
        v_script := telemetry_missing('not_applicable');
    END IF;
    INSERT INTO telemetry_seq AS s (run_key, writer, last_seq)
         VALUES (coalesce(p_run, '00000000-0000-0000-0000-000000000000'), p_writer, 1)
    ON CONFLICT (run_key, writer) DO UPDATE SET last_seq = s.last_seq + 1
    RETURNING last_seq INTO v_seq;
    v_event := jsonb_build_object(
        'v', 1,
        'id', v_id,
        'at', telemetry_ts(p_at),
        'monoMs', telemetry_ms(v_started, p_at),
        'writer', p_writer,
        'seq', v_seq,
        'taskId', 'courier-tracking',
        'runId', p_run,
        'launchId', p_launch,
        'lifecyclePhase', COALESCE((SELECT l.state FROM daf_task_lifecycle l WHERE p_run IS NOT NULL AND l.task_key = telemetry_adapter_key(p_run)), 'production'),
        'scriptDigest', v_script,
        'taskVersion', CASE WHEN v_task ~ '^[A-Za-z0-9][A-Za-z0-9_.:+-]{0,63}$' THEN to_jsonb(v_task)
                            ELSE telemetry_missing('not_supported_by_host') END,
        'envDigest', CASE WHEN v_env ~ '^sha256:[0-9a-f]{12}$' THEN to_jsonb(v_env)
                          ELSE telemetry_missing('not_supported_by_host') END,
        'type', p_type,
        'stage', p_stage,
        'step', NULL,
        'attempt', p_attempt,
        'transport', p_transport,
        'data', p_data);
    INSERT INTO telemetry_events (id, run_id, writer, seq, at, mono_ms, type, event)
         VALUES (v_id, p_run, p_writer, v_seq, p_at, telemetry_ms(v_started, p_at), p_type, v_event);
END $$;
