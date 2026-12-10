-- Review_1, part 2: people in the loop.
--
-- 1. Challenges that take a JSON answer: login, relogin and session. The adapter says which
--    values it asks for (answer_fields); the answer is a JSON object of those, checked by the
--    Engine and stored encrypted like any other answer.
-- 2. Challenges belong to the organization whose login they are for (organization_id; NULL:
--    the platform's own login). Its admins, and the user whose lookup hit it (requester_id),
--    see and answer it, besides the platform admins.
-- 3. The AI build may ask a person too: such a challenge belongs to a repair task instead of a
--    tracking job, and has no attempt, session or execution.
-- 4. Webhooks: an organization's own, and deliveries of "a challenge waits" to it or to the
--    platform's (set in the Engine's settings).

ALTER TABLE human_interventions DROP CONSTRAINT human_interventions_kind_check;
ALTER TABLE human_interventions ADD CONSTRAINT human_interventions_kind_check
    CHECK (kind IN ('otp', 'captcha', 'login', 'relogin', 'session'));

ALTER TABLE human_interventions
    ADD COLUMN answer_fields   jsonb,
    ADD COLUMN organization_id uuid REFERENCES organizations (id) ON DELETE CASCADE,
    ADD COLUMN requester_id    uuid REFERENCES users (id) ON DELETE SET NULL,
    ADD COLUMN repair_task_id  uuid REFERENCES repair_tasks (id) ON DELETE CASCADE,
    ALTER COLUMN job_id DROP NOT NULL,
    ALTER COLUMN attempt DROP NOT NULL,
    ALTER COLUMN sequence DROP NOT NULL,
    ALTER COLUMN session_ref DROP NOT NULL,
    ALTER COLUMN execution_id DROP NOT NULL,
    -- A challenge is a lookup's (with everything a lookup's has) or a build's, never both.
    ADD CONSTRAINT ck_interventions_lookup_or_build CHECK (
        (job_id IS NOT NULL AND repair_task_id IS NULL
         AND attempt IS NOT NULL AND sequence IS NOT NULL
         AND session_ref IS NOT NULL AND execution_id IS NOT NULL)
        OR (job_id IS NULL AND repair_task_id IS NOT NULL
            AND attempt IS NULL AND sequence IS NULL
            AND session_ref IS NULL AND execution_id IS NULL
            AND requester_id IS NULL)),
    -- A text answer for otp and captcha, fields for the others; a picture only for a text one.
    ADD CONSTRAINT ck_interventions_fields_by_kind CHECK (
        CASE WHEN kind IN ('login', 'relogin', 'session')
             THEN answer_fields IS NOT NULL AND jsonb_typeof(answer_fields) = 'array'
                  AND response_format IS NULL AND image IS NULL
             ELSE answer_fields IS NULL END),
    ADD CONSTRAINT ck_interventions_answer_fields_size CHECK (
        answer_fields IS NULL OR octet_length(answer_fields::text) <= 8192);

-- At most one open question per build task, like one open challenge per job.
CREATE UNIQUE INDEX ux_interventions_one_open_per_task ON human_interventions (repair_task_id)
    WHERE status IN ('pending', 'answered') AND repair_task_id IS NOT NULL;
CREATE INDEX ix_interventions_repair_task ON human_interventions (repair_task_id, created_at)
    WHERE repair_task_id IS NOT NULL;
CREATE INDEX ix_interventions_organization_pending ON human_interventions (organization_id, created_at, id)
    WHERE status = 'pending';

-- The alert names the courier of a build's question too (its task's adapter).
CREATE OR REPLACE FUNCTION alert_challenge_waiting() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM raise_alert('challenge_waiting',
                        CASE WHEN NEW.job_id IS NOT NULL THEN
                            (SELECT p.code FROM tracking_jobs j
                               JOIN shipments s ON s.id = j.shipment_id
                               JOIN providers p ON p.id = s.provider_id
                              WHERE j.id = NEW.job_id)
                        ELSE
                            (SELECT adapter_courier(t.adapter_key) FROM repair_tasks t
                              WHERE t.id = NEW.repair_task_id)
                        END,
                        jsonb_build_object('intervention_id', NEW.id, 'kind', NEW.kind,
                                           'expires_at', NEW.expires_at),
                        NEW.id::text);
    RETURN NULL;
END;
$$;

-- ----------------------------------------------------------------------------- webhooks

-- An organization's webhook. The signing secret is envelope-encrypted with the master key
-- (bound to the organization), like a courier login; it is shown once, when it is made.
CREATE TABLE organization_webhooks (
    organization_id uuid PRIMARY KEY REFERENCES organizations (id) ON DELETE CASCADE,
    url             text NOT NULL CHECK (url ~ '^https://' AND char_length(url) <= 500),
    wrapped_key     bytea NOT NULL,
    key_nonce       bytea NOT NULL,
    ciphertext      bytea NOT NULL,
    nonce           bytea NOT NULL,
    key_version     integer NOT NULL,
    created_by      uuid REFERENCES users (id) ON DELETE SET NULL,
    created_at      timestamptz NOT NULL DEFAULT now()
);

-- "A challenge waits", to be sent to one webhook: the organization's (organization_id) or the
-- platform's (NULL). Made with the challenge, in the same transaction; the Engine sends it.
CREATE TABLE webhook_deliveries (
    id               uuid PRIMARY KEY,
    intervention_id  uuid NOT NULL REFERENCES human_interventions (id) ON DELETE CASCADE,
    organization_id  uuid REFERENCES organizations (id) ON DELETE CASCADE,
    status           text NOT NULL DEFAULT 'pending'
                     CHECK (status IN ('pending', 'sent', 'failed', 'dropped')),
    attempts         integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at  timestamptz NOT NULL DEFAULT now(),
    last_error       text CHECK (char_length(last_error) <= 200),
    sent_at          timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (intervention_id, organization_id)
);
CREATE INDEX ix_webhook_deliveries_due ON webhook_deliveries (next_attempt_at)
    WHERE status = 'pending';

-- An organization's login: its webhook, if it has one. The platform's: the platform's webhook
-- (whether one is set is the Engine's setting; without one the delivery is dropped).
CREATE FUNCTION queue_challenge_webhook() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.organization_id IS NULL THEN
        INSERT INTO webhook_deliveries (id, intervention_id, organization_id)
        VALUES (gen_random_uuid(), NEW.id, NULL);
    ELSIF EXISTS (SELECT 1 FROM organization_webhooks w WHERE w.organization_id = NEW.organization_id) THEN
        INSERT INTO webhook_deliveries (id, intervention_id, organization_id)
        VALUES (gen_random_uuid(), NEW.id, NEW.organization_id);
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER queue_challenge_webhook
    AFTER INSERT ON human_interventions
    FOR EACH ROW EXECUTE FUNCTION queue_challenge_webhook();
