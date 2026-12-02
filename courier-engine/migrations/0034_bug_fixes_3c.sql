-- Bug fixes 3c.
-- Only "unroutable" failures (no queue bound for the message) count toward parking a
-- message; a broker that was unreachable for a while does not.
ALTER TABLE outbox_messages ADD COLUMN unroutable_attempts integer NOT NULL DEFAULT 0;
-- /readyz counts parked messages on every probe: without this it reads the whole table.
CREATE INDEX ix_outbox_parked ON outbox_messages (message_id) WHERE status = 'parked';
-- A parked message an operator sets back to 'pending' gets a fresh count of unroutable
-- tries; otherwise its next unroutable answer would park it again at once.
CREATE FUNCTION outbox_unpark_resets_count() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.unroutable_attempts := 0;
    RETURN NEW;
END $$;
CREATE TRIGGER outbox_unpark_resets_count
    BEFORE UPDATE OF status ON outbox_messages
    FOR EACH ROW WHEN (OLD.status = 'parked' AND NEW.status = 'pending')
    EXECUTE FUNCTION outbox_unpark_resets_count();
