-- Couriers print numbers with spaces, brackets, symbols and in other scripts ("IND-67101
-- (LR)", "AB 12/34#56"), so a number may hold any printable text (the owner, 2026-12-08).
-- The Engine's domain/tracking_number.rs is the authority; this CHECK is the last guard
-- against what can hide or reorder text: control, invisible and direction characters, line
-- breaks, a space at either end or two in a row. Lower-case a-z stays refused because the
-- Engine upper-cases ASCII letters (every adapter relies on it). The length stays 100
-- characters, so no stored number is refused.
ALTER TABLE shipments DROP CONSTRAINT shipments_tracking_number_check;
ALTER TABLE shipments ADD CONSTRAINT shipments_tracking_number_check CHECK (
    char_length(tracking_number) BETWEEN 1 AND 100
    AND tracking_number = btrim(tracking_number, ' ')
    AND tracking_number !~ '[a-z\x01-\x1f\x7f-\x9f­؜​-‏ -‮⁠-⁯﻿]'
    AND position('  ' IN tracking_number) = 0);

-- "AB 12" and "ab-12" are one shipment: number_key (NFKC, lower case, no spaces or dashes)
-- is how the Engine finds an existing row. It is only compared, never sent anywhere. Every
-- stored number is [A-Z0-9._/-] today, so this backfill equals the Engine's key.
ALTER TABLE shipments ADD COLUMN number_key text;
UPDATE shipments SET number_key = lower(regexp_replace(tracking_number, '[[:space:]-]', '', 'g'));
ALTER TABLE shipments ALTER COLUMN number_key SET NOT NULL,
    ADD CONSTRAINT shipments_number_key_check CHECK (char_length(number_key) BETWEEN 1 AND 400);
CREATE INDEX ix_shipments_number_key ON shipments (provider_id, number_key, access_scope)
    WHERE archived_at IS NULL;

-- A row written without a key (seed scripts, an older Engine during a rolling start) gets the
-- same ASCII key the backfill uses, so it is still found; the Engine always writes its own.
CREATE FUNCTION shipments_fill_number_key() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.number_key IS NULL THEN
        NEW.number_key := lower(regexp_replace(NEW.tracking_number, '[[:space:]-]', '', 'g'));
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER shipments_fill_number_key BEFORE INSERT ON shipments
    FOR EACH ROW EXECUTE FUNCTION shipments_fill_number_key();

-- The label the user gave with the number ("IND-67101 (LR)", "AWB 1234"), taken off the
-- number itself. The shipment keeps the first one given; each request keeps its own.
ALTER TABLE shipments ADD COLUMN number_type text CHECK (number_type IN
    ('LR', 'AWB', 'DOCKET', 'CONSIGNMENT', 'CNOTE', 'WAYBILL', 'GR', 'BILTY'));
ALTER TABLE tracking_requests ADD COLUMN number_type text CHECK (number_type IN
    ('LR', 'AWB', 'DOCKET', 'CONSIGNMENT', 'CNOTE', 'WAYBILL', 'GR', 'BILTY'));

-- A number the courier does not know is looked up again a few times (a new consignment can
-- appear hours after booking: 2 h, 6 h, 24 h), then no more until the user asks.
ALTER TABLE shipments ADD COLUMN not_found_checks integer NOT NULL DEFAULT 0
        CHECK (not_found_checks >= 0),
    ADD COLUMN number_not_found_at timestamptz;

-- Up to five invented numbers in the courier's format, written by the adapter's build. A
-- number of another shape is asked about (409 number_format) before it is sent; empty means
-- no check. A soft check only: the user can send it anyway.
ALTER TABLE providers ADD COLUMN number_examples text[] NOT NULL DEFAULT '{}'
    CHECK (cardinality(number_examples) <= 5);
