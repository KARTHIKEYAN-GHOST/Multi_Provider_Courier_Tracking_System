-- 2026-12-09: an early first result. While the AI service explores a new courier's site, an
-- answer of the site's own hosts may already hold the scans of the number a user waits for.
-- They are shown at once, before the adapter is written and proven, but only to the
-- requesting organization (or the requesting user without one), as an update recorded by hand
-- is: an event of source 'early' carries its owner like a manual one. It never moves the shared
-- shipment's status, is removed when the site's proof fails, and is replaced by the build's
-- own first result.
ALTER TABLE tracking_events
    DROP CONSTRAINT tracking_events_source_check,
    ADD CONSTRAINT tracking_events_source_check CHECK (source IN ('courier', 'manual', 'early')),
    DROP CONSTRAINT tracking_events_courier_has_no_recorder,
    ADD CONSTRAINT tracking_events_courier_has_no_recorder
        CHECK (source IN ('manual', 'early') OR (recorded_by IS NULL AND organization_id IS NULL
                                                 AND request_id IS NULL));
CREATE INDEX ix_tracking_events_early ON tracking_events (shipment_id) WHERE source = 'early';
