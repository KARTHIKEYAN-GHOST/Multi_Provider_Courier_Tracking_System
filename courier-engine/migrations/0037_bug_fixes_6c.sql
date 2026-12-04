-- Bug fixes 6c, item 11: the login the Engine handed out for an attempt.
--
-- A refused login (AUTH_INVALID) used to be found by time: the one in use that was stored
-- before the attempt was dispatched. A new login whose transaction began before the dispatch
-- and ended after it passed that test, and was marked refused for the old one's failure;
-- lookups then stopped until a third login was stored. Now the attempt records the first
-- login resolved for it (the one the adapter signed in with), and exactly that one is marked.
ALTER TABLE job_attempts
    ADD COLUMN credential_id uuid REFERENCES provider_credentials (id) ON DELETE SET NULL;
