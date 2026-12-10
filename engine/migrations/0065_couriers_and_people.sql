-- Phase 9, A15: personal data in a courier's text is masked before it is stored. Events stored
-- before are masked once by the maintenance loop (in the Engine, like the number keys), a few
-- hundred at a time; masked_version says which are done.
ALTER TABLE tracking_events ADD COLUMN masked_version smallint NOT NULL DEFAULT 0
    CHECK (masked_version IN (0, 1));
UPDATE tracking_events SET masked_version = 1 WHERE source <> 'courier';
CREATE INDEX ix_tracking_events_unmasked ON tracking_events (id)
    WHERE masked_version = 0 AND source = 'courier';

-- A17: a courier whose site stops answering is left alone for a while (the breaker) instead of
-- being asked again and again: 1 h, then 4 h, then 24 h. A bot wall (A19) pauses it a day at
-- once. A courier that closed its tracking is retired, optionally naming its successor.
ALTER TABLE providers
    ADD COLUMN breaker_until timestamptz,
    ADD COLUMN breaker_level integer NOT NULL DEFAULT 0 CHECK (breaker_level BETWEEN 0 AND 3),
    ADD COLUMN unreachable_since timestamptz,
    ADD COLUMN unreachable_alerted_at timestamptz,
    ADD COLUMN bot_wall_since timestamptz,
    ADD COLUMN retired_at timestamptz,
    ADD COLUMN successor_id uuid REFERENCES providers (id),
    ADD CONSTRAINT ck_providers_successor_not_self CHECK (successor_id IS DISTINCT FROM id);
-- The courier-side failures of the last day: what opens the breaker.
CREATE TABLE courier_failures (
    provider_id  uuid NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    shipment_id  uuid NOT NULL,
    error_class  text NOT NULL CHECK (char_length(error_class) <= 50),
    at           timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_courier_failures_provider ON courier_failures (provider_id, at);

-- A22: a login can say when it expires; the organization is warned once, 7 days before.
ALTER TABLE provider_credentials
    ADD COLUMN expires_at timestamptz,
    ADD COLUMN expiry_warned_at timestamptz;
