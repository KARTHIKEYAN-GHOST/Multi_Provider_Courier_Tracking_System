-- More details behind the customer's own details (2026-12-10, the owner's live test of
-- Delhivery): a courier shows the basic tracking to anyone and more (the full history) only
-- after the mobile number or e-mail given at booking and a code it then sends there, or the
-- customer's sign-in. The basic result comes first; the more is asked for afterwards, by the
-- person, as a lookup of its own.

-- What the courier wants before it shows more, as the adapter last said: the mobile number
-- given at booking, the e-mail, or the customer's sign-in at the courier. NULL: nothing more.
ALTER TABLE shipments
    ADD COLUMN more_details text CHECK (more_details IN ('mobile', 'email', 'login'));

-- A lookup a person started for those details: only it may ask them for them.
ALTER TABLE tracking_jobs
    ADD COLUMN wants_details boolean NOT NULL DEFAULT false;

-- What that lookup found is the requester's alone (review, 2026-12-10): it is behind their
-- mobile number and code, so it is kept on their request, never on the shipment every user of
-- the number shares. The newest replaces the one before; NULL: none fetched.
ALTER TABLE tracking_requests
    ADD COLUMN details_events jsonb,
    ADD COLUMN details_at timestamptz;

-- The kinds a number was already looked up as ("LR", "AWB", ...): sending it again with a
-- kind not tried looks it up again; one tried before does not (review, 2026-12-10).
ALTER TABLE shipments
    ADD COLUMN kinds_tried text[] NOT NULL DEFAULT '{}';
