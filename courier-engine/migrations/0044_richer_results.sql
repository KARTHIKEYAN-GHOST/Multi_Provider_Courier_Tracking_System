-- Review_1 part 3c: richer results, and status mappings the AI proposes for a person to accept.

-- What the courier says about the parcel itself: when it expects to deliver, where it comes
-- from and goes to, and its weight. Nothing about the recipient. A field a lookup leaves out
-- keeps what an earlier lookup read.
ALTER TABLE shipments
    ADD COLUMN eta          timestamptz,
    ADD COLUMN origin       jsonb CHECK (origin IS NULL OR jsonb_typeof(origin) = 'object'),
    ADD COLUMN destination  jsonb CHECK (destination IS NULL OR jsonb_typeof(destination) = 'object'),
    ADD COLUMN weight_value numeric(14, 4) CHECK (weight_value > 0 AND weight_value <= 1000000),
    ADD COLUMN weight_unit  text CHECK (weight_unit IN ('kg', 'g', 'lb', 'oz')),
    ADD CONSTRAINT ck_shipments_weight CHECK ((weight_value IS NULL) = (weight_unit IS NULL));

-- A wording no mapping covers, and the status the AI thinks it means. A platform admin accepts
-- it (it becomes a mapping, source 'ai') or rejects it (the AI does not propose it again).
-- 'unsure': the AI could not tell; it is asked again a week later.
CREATE TABLE status_mapping_proposals (
    id                 uuid PRIMARY KEY,
    provider_id        uuid NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    raw_status         text NOT NULL CHECK (char_length(raw_status) BETWEEN 1 AND 200),
    normalized_status  shipment_status CHECK (normalized_status <> 'UNKNOWN'),
    -- The AI's words: untrusted, shown to the admin as such.
    reason             text CHECK (char_length(reason) <= 300),
    model              text CHECK (char_length(model) <= 200),
    status             text NOT NULL DEFAULT 'proposed'
                       CHECK (status IN ('proposed', 'accepted', 'rejected', 'unsure')),
    created_at         timestamptz NOT NULL DEFAULT now(),
    decided_at         timestamptz,
    decided_by         text,
    CONSTRAINT ck_mapping_proposals_status CHECK (
        (status = 'unsure') = (normalized_status IS NULL)
        AND (status IN ('proposed', 'unsure')) = (decided_at IS NULL))
);
CREATE UNIQUE INDEX ux_mapping_proposals_open ON status_mapping_proposals (provider_id, raw_status)
    WHERE status = 'proposed';
CREATE INDEX ix_mapping_proposals_wording ON status_mapping_proposals (provider_id, raw_status, created_at);
