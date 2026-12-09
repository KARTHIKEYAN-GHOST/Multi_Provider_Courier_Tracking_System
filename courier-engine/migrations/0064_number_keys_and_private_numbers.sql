-- Phase 9, A12: the key that finds a shipment from any spelling of its number now also folds
-- letters that look Latin (a Cyrillic "Е"), digits of other scripts and symbols ("AB/12" is
-- "AB12"). The Engine computes it (domain/tracking_number.rs); rows stored before keep their
-- version 1 key until the maintenance loop rewrites them (no SQL copy of the Unicode rules).
-- A row written without a key (the trigger below) gets the old ASCII key and version 1.
ALTER TABLE shipments ADD COLUMN number_key_version smallint NOT NULL DEFAULT 1
    CHECK (number_key_version IN (1, 2));
ALTER TABLE shipments ALTER COLUMN number_key_version SET DEFAULT 2;
CREATE OR REPLACE FUNCTION shipments_fill_number_key() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.number_key IS NULL THEN
        NEW.number_key := lower(regexp_replace(NEW.tracking_number, '[[:space:]-]', '', 'g'));
        NEW.number_key_version := 1;
    END IF;
    RETURN NEW;
END $$;

-- A12, zero padding: a courier whose numbers are all digits of one length may know "4521" only
-- as "000004521". One lookup with left zeros is tried (padding_tried); a success makes that
-- spelling the one every later lookup sends (lookup_number). The job remembers what it asked.
ALTER TABLE shipments
    ADD COLUMN lookup_number text
        CHECK (lookup_number IS NULL OR char_length(lookup_number) BETWEEN 1 AND 100),
    ADD COLUMN padding_tried boolean NOT NULL DEFAULT false;
ALTER TABLE tracking_jobs ADD COLUMN lookup_number text
    CHECK (lookup_number IS NULL OR char_length(lookup_number) BETWEEN 1 AND 100);

-- A16: a phone number or an e-mail address given as the tracking number. It is a person's,
-- so its shipment is private to the organization (or the user without one) that gave it:
-- `priv:org:<id>` / `priv:user:<id>`, never shared and never used to prove a courier's site.
ALTER TABLE shipments DROP CONSTRAINT shipments_number_type_check;
ALTER TABLE shipments ADD CONSTRAINT shipments_number_type_check CHECK (number_type IN
    ('LR', 'AWB', 'DOCKET', 'CONSIGNMENT', 'CNOTE', 'WAYBILL', 'GR', 'BILTY', 'PHONE', 'EMAIL'));
ALTER TABLE tracking_requests DROP CONSTRAINT tracking_requests_number_type_check;
ALTER TABLE tracking_requests ADD CONSTRAINT tracking_requests_number_type_check CHECK (number_type IN
    ('LR', 'AWB', 'DOCKET', 'CONSIGNMENT', 'CNOTE', 'WAYBILL', 'GR', 'BILTY', 'PHONE', 'EMAIL'));
ALTER TABLE shipments DROP CONSTRAINT ck_shipments_access_scope;
ALTER TABLE shipments ADD CONSTRAINT ck_shipments_access_scope CHECK (
    access_scope = 'public'
    OR access_scope ~ '^(cred|verifier|org):[A-Za-z0-9_-]{1,100}$'
    OR access_scope ~ '^priv:(org|user):[0-9a-f-]{36}$');
