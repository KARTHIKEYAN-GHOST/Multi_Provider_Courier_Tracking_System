-- Bug fixes 9b: alerts. Nothing told anyone when something needed a person. Four kinds,
-- kept simple by the owner's choice (2026-12-04):
--   adapter_failing    an adapter keeps failing: a repair was opened for it
--   adapter_repaired   its repair was merged
--   build_failed       a new courier's adapter could not be built
--   challenge_waiting  a CAPTCHA or one-time code waits for a person's answer
--
-- Each is raised by a trigger in the transaction of the change itself, so no code path can
-- forget it (a build is marked failed in four places). Platform admins list them
-- (GET /v1/alerts, `admin list-alerts`); the maintenance pass deletes them after 90 days.
--
-- An alert holds codes and ids only: no courier text, tracking number, login, prompt or
-- failure message.
CREATE TABLE alerts (
    id             uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    kind           text NOT NULL CHECK (kind IN (
                       'adapter_failing', 'adapter_repaired', 'build_failed', 'challenge_waiting')),
    provider_code  text CHECK (length(provider_code) <= 50),
    details        jsonb NOT NULL DEFAULT '{}'::jsonb,
    -- One alert per event: the kind and the id of what it is about.
    dedupe_key     text NOT NULL UNIQUE CHECK (length(dedupe_key) BETWEEN 1 AND 200),
    created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_alerts_created ON alerts (created_at DESC, id DESC);

-- Raises an alert unless one with the same key exists. Never fails the change that raised it:
-- an alert that cannot be stored is logged by PostgreSQL and the change goes on.
CREATE FUNCTION raise_alert(p_kind text, p_provider_code text, p_details jsonb, p_key text)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO alerts (kind, provider_code, details, dedupe_key)
    VALUES (p_kind, p_provider_code, coalesce(p_details, '{}'::jsonb), p_kind || ':' || p_key)
    ON CONFLICT (dedupe_key) DO NOTHING;
EXCEPTION WHEN OTHERS THEN
    RAISE WARNING 'alert % not raised: %', p_kind, SQLERRM;
END;
$$;

-- The courier of an adapter (an alert names the courier, not the adapter).
CREATE FUNCTION adapter_courier(p_adapter_key text) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT coalesce((SELECT p.code FROM adapters a JOIN providers p ON p.id = a.provider_id
                      WHERE a.key = p_adapter_key), p_adapter_key)
$$;

-- An adapter keeps failing: the Engine opened a repair for it.
CREATE FUNCTION alert_adapter_failing() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM raise_alert('adapter_failing', adapter_courier(NEW.adapter_key),
                        jsonb_build_object('task_id', NEW.id, 'adapter_version', NEW.adapter_version),
                        NEW.id::text);
    RETURN NULL;
END;
$$;
CREATE TRIGGER alert_adapter_failing
    AFTER INSERT ON repair_tasks
    FOR EACH ROW WHEN (NEW.kind = 'repair')
    EXECUTE FUNCTION alert_adapter_failing();

-- Its repair was merged.
CREATE FUNCTION alert_adapter_repaired() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM raise_alert('adapter_repaired', adapter_courier(NEW.adapter_key),
                        jsonb_build_object('task_id', NEW.id, 'adapter_version', NEW.adapter_version),
                        NEW.id::text);
    RETURN NULL;
END;
$$;
CREATE TRIGGER alert_adapter_repaired
    AFTER UPDATE OF merged_at ON repair_tasks
    FOR EACH ROW WHEN (NEW.kind = 'repair' AND NEW.merged_at IS NOT NULL AND OLD.merged_at IS NULL)
    EXECUTE FUNCTION alert_adapter_repaired();

-- A courier's build failed (whichever code path marked it).
CREATE FUNCTION alert_build_failed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- A build stopped because the courier refused the stored login says so: the fix is a new
    -- login, not a look at the adapter.
    PERFORM raise_alert('build_failed', NEW.code,
                        jsonb_build_object('login_refused', coalesce(NEW.waiting_for_login, false)),
                        NEW.code || ':' || to_char(clock_timestamp(), 'YYYY-MM-DD"T"HH24:MI:SS.US'));
    RETURN NULL;
END;
$$;
CREATE TRIGGER alert_build_failed
    AFTER UPDATE OF status ON providers
    FOR EACH ROW WHEN (NEW.status = 'failed' AND OLD.status IS DISTINCT FROM 'failed')
    EXECUTE FUNCTION alert_build_failed();

-- A CAPTCHA or one-time code waits for a person's answer.
CREATE FUNCTION alert_challenge_waiting() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM raise_alert('challenge_waiting',
                        (SELECT p.code FROM tracking_jobs j
                           JOIN shipments s ON s.id = j.shipment_id
                           JOIN providers p ON p.id = s.provider_id
                          WHERE j.id = NEW.job_id),
                        jsonb_build_object('intervention_id', NEW.id, 'kind', NEW.kind,
                                           'expires_at', NEW.expires_at),
                        NEW.id::text);
    RETURN NULL;
END;
$$;
CREATE TRIGGER alert_challenge_waiting
    AFTER INSERT ON human_interventions
    FOR EACH ROW EXECUTE FUNCTION alert_challenge_waiting();
