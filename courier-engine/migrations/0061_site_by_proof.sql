-- Phase 9, item 0 (the owner, 2026-12-08): the system finds a courier's site by itself and
-- approves it by proof, with no person in the normal flow. The repair service sends up to five
-- candidates; the Engine checks each again from its address alone and chooses the first that
-- passes. The build then proves it: a made-up number is "not found" (asked first and last) and
-- the requester's own number gives events. Admins can still approve or reject (overrides).
ALTER TABLE providers
    -- The candidates that passed the Engine's checks, best first (no page text).
    ADD COLUMN site_candidates jsonb NOT NULL DEFAULT '[]'
        CHECK (jsonb_typeof(site_candidates) = 'array' AND jsonb_array_length(site_candidates) <= 5),
    -- The chosen site passed the strong checks under which a requester's login may be sent to
    -- it before any public proof (name and Wikidata match, name on the page, a tracking or
    -- login form, no bot wall).
    ADD COLUMN site_secret_safe boolean NOT NULL DEFAULT false,
    -- The build proved the chosen site (the made-up number not found, the requester's found).
    ADD COLUMN site_proven_at timestamptz,
    -- Numbers of requesters the chosen site does not know: they cannot prove it, so the build
    -- waits for another number instead of trying them again.
    ADD COLUMN proof_numbers text[] NOT NULL DEFAULT '{}' CHECK (cardinality(proof_numbers) <= 50),
    -- Item 0b: one rebuild after a closed pull request, with the reviewer's notes.
    ADD COLUMN review_rebuilds integer NOT NULL DEFAULT 0 CHECK (review_rebuilds BETWEEN 0 AND 1),
    ADD COLUMN review_notes text CHECK (char_length(review_notes) <= 4000);

-- Sites approved automatically before keep working: one with an adapter counts as proven.
UPDATE providers p SET site_proven_at = now()
 WHERE site_approved_by = 'auto' AND EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id);

-- New alert kinds of Phase 9 (P18). site_chosen tells the admins which site the system chose
-- and proved; the other three are raised by later Phase 9 items and allowed here once.
ALTER TABLE alerts DROP CONSTRAINT alerts_kind_check;
ALTER TABLE alerts ADD CONSTRAINT alerts_kind_check CHECK (kind IN (
    'adapter_failing', 'adapter_repaired', 'build_failed', 'challenge_waiting', 'domain_waiting',
    'adapter_degraded', 'needs_person', 'site_chosen', 'courier_unreachable', 'login_refused',
    'login_expiring'));

-- Item 0b: the user sees the build's first result at once. The trial's events for the
-- requester's own number are stored as courier events marked as coming from the build; the
-- shipment remembers when (automatic refreshes start only once the reviewed adapter runs).
ALTER TABLE shipments ADD COLUMN first_result_at timestamptz;
ALTER TABLE tracking_events
    ADD COLUMN origin text NOT NULL DEFAULT 'worker' CHECK (origin IN ('worker', 'build_trial'));
