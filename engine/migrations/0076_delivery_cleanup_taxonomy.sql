-- DAF Phase 3 (M6): the kill switch, and webhook deliveries that never send twice.

-- The kill switch (02 §13.1, 09 §13): 'all' stops every lookup, a courier's code stops its
-- lookups. Checked at entry (a new request or a refresh), at launch (the relay holds a job's
-- message, polling makes no job) and before the irreversible stage (an answer is not handed
-- to the courier). Set and cleared by a platform admin; each change is in the audit log.
CREATE TABLE daf_kill_switch (
    scope   text PRIMARY KEY CHECK (scope ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    reason  text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 200),
    set_by  uuid,
    set_at  timestamptz NOT NULL DEFAULT clock_timestamp()
);

-- Why lookups of a courier are stopped (the global switch first), or NULL when they are not.
CREATE FUNCTION daf_paused(code text) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT reason FROM daf_kill_switch
     WHERE scope = 'all' OR scope = code
     ORDER BY scope = 'all' DESC
     LIMIT 1
$$;

-- The framework code INPUT_CHALLENGE_UNAVAILABLE now has a route of its own in task.json
-- (DAF Phase 3, M7: its class and reason); the table follows the manifest.
INSERT INTO daf_routes (task_id, code, disposition)
VALUES ('courier-tracking', 'INPUT_CHALLENGE_UNAVAILABLE', 'message_only');

-- One outbox for webhooks (M6): intent (the claim, committed before the send) -> send ->
-- receipt. `sending_since` is set with the claim and cleared with the outcome. A delivery
-- found still claimed after its claim ran out was sent by an Engine that stopped before it
-- wrote the outcome: the receiver may have it, so it is not sent again ('uncertain',
-- DELIVERY_UNCERTAIN), never resent blindly.
ALTER TABLE webhook_deliveries ADD COLUMN sending_since timestamptz;
ALTER TABLE webhook_deliveries DROP CONSTRAINT webhook_deliveries_status_check;
ALTER TABLE webhook_deliveries ADD CONSTRAINT webhook_deliveries_status_check
    CHECK (status IN ('pending', 'sent', 'failed', 'dropped', 'uncertain'));
