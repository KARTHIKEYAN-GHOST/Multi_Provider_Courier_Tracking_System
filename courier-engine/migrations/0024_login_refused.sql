-- A login the courier refused is remembered, so it is not tried again and again.
--
-- When a lookup ends with AUTH_INVALID, the login it used is marked refused. New lookups and
-- re-polls with that login stop (they would only be refused again, and repeated failed
-- sign-ins can lock the courier account); the user is told to store a new login, which
-- replaces this one. A refused login is never handed to the AI repair service: a wrong
-- password is not a broken adapter.
--
-- The same happens when the AI, while building an adapter, finds the stored login refused:
-- the courier then waits for a new login instead of spending its tries.
ALTER TABLE provider_credentials
    ADD COLUMN refused_at     timestamptz,
    ADD COLUMN refused_reason text CHECK (length(refused_reason) <= 500);

-- A courier whose build stopped because its login was refused; storing a new login starts
-- the build again by itself.
ALTER TABLE providers
    ADD COLUMN waiting_for_login boolean NOT NULL DEFAULT false;
