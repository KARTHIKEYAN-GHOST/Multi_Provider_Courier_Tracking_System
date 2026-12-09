-- A user records what a courier told them by phone or at its counter (Phase 7.2): a courier
-- with no online tracking has no other source, and any courier can be late online. Such an
-- event is the recording organization's own: a shipment shared by several organizations
-- (a public one) shows it only inside that organization, and it never changes the shared
-- shipment's status or its polling (the Engine reads courier events only for those).
ALTER TABLE tracking_events
    ADD COLUMN source text NOT NULL DEFAULT 'courier' CHECK (source IN ('courier', 'manual')),
    ADD COLUMN recorded_by uuid REFERENCES users (id) ON DELETE SET NULL,
    ADD COLUMN organization_id uuid REFERENCES organizations (id) ON DELETE CASCADE,
    ADD COLUMN request_id uuid REFERENCES tracking_requests (id) ON DELETE SET NULL,
    ADD CONSTRAINT tracking_events_courier_has_no_recorder
        CHECK (source = 'manual' OR (recorded_by IS NULL AND organization_id IS NULL
                                     AND request_id IS NULL));
CREATE INDEX ix_tracking_events_manual ON tracking_events (shipment_id, organization_id)
    WHERE source = 'manual';
