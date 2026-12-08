-- Phase 6: how a courier is reached and whether it needs a login, as the build's trial proved.
ALTER TABLE providers
    ADD COLUMN credential_mode text NOT NULL DEFAULT 'optional'
        CHECK (credential_mode IN ('none', 'optional', 'required')),
    ADD COLUMN credential_kinds text[] NOT NULL DEFAULT '{}'
        CHECK (credential_kinds <@ ARRAY['api_key','token','username','password','client_id',
                                         'client_secret','account_code']::text[]),
    -- A build paused for a login since (needs_login); failed after 7 days (retention).
    ADD COLUMN needs_login_since timestamptz,
    -- A host outside the domain waiting for one platform admin's approval.
    ADD COLUMN pending_host text CHECK (pending_host ~ '^[a-z0-9-]+(\.[a-z0-9-]+)+$'),
    ADD COLUMN pending_host_source text CHECK (pending_host_source IN ('user_link', 'agent')),
    -- Hosts outside the domain a platform admin approved for READING ONLY: one GET each, as
    -- plain text, never with a secret, never written into an adapter.
    ADD COLUMN doc_hosts text[] NOT NULL DEFAULT '{}' CHECK (cardinality(doc_hosts) <= 5),
    -- The query and fragment of an admin's tracking address, encrypted (critique: tracking_url
    -- with its query was stored plain and sent to the model).
    ADD COLUMN tracking_url_rest bytea, ADD COLUMN tracking_url_rest_nonce bytea,
    ADD COLUMN tracking_url_rest_key bytea, ADD COLUMN tracking_url_rest_key_nonce bytea,
    ADD COLUMN tracking_url_rest_key_version integer;
-- An organization's own login is verified by its first lookup (SUCCESS or NOT_FOUND).
ALTER TABLE provider_credentials ADD COLUMN verified_at timestamptz;
UPDATE providers SET credential_mode = CASE WHEN requires_credential THEN 'required' ELSE 'optional' END;

-- requires_credential stays (every reader uses it) and always equals credential_mode =
-- 'required'. A writer that sets only one of the two (an adapter migration written by the
-- templates before Phase 6, an older test, a hand-written UPDATE) gets the other set to match
-- here, so such a migration still applies; a writer that sets both to disagreeing values is
-- refused by the check below.
CREATE FUNCTION providers_mirror_credential_mode() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        -- Before Phase 6 an insert said only requires_credential; the mode is its default.
        IF NEW.requires_credential AND NEW.credential_mode = 'optional' THEN
            NEW.credential_mode := 'required';
        ELSIF NEW.credential_mode = 'required' AND NOT NEW.requires_credential THEN
            NEW.requires_credential := true;
        END IF;
    ELSIF NEW.credential_mode IS DISTINCT FROM OLD.credential_mode
          AND NEW.requires_credential IS NOT DISTINCT FROM OLD.requires_credential THEN
        NEW.requires_credential := NEW.credential_mode = 'required';
    ELSIF NEW.requires_credential IS DISTINCT FROM OLD.requires_credential
          AND NEW.credential_mode IS NOT DISTINCT FROM OLD.credential_mode THEN
        NEW.credential_mode := CASE
            WHEN NEW.requires_credential THEN 'required'
            WHEN OLD.credential_mode = 'required' THEN 'optional'
            ELSE OLD.credential_mode END;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER providers_mirror_credential_mode
    BEFORE INSERT OR UPDATE OF requires_credential, credential_mode ON providers
    FOR EACH ROW EXECUTE FUNCTION providers_mirror_credential_mode();
ALTER TABLE providers ADD CONSTRAINT providers_credential_mode_matches
    CHECK (requires_credential = (credential_mode = 'required'));

-- Stored before this migration: the query of a tracking address cannot be moved into the
-- encrypted column in SQL. Cut it off; whoever needs it gives the full link again.
UPDATE providers SET tracking_url = regexp_replace(tracking_url, '[?#].*$', '')
 WHERE tracking_url ~ '[?#]';
UPDATE providers SET notes = regexp_replace(notes, '(https?://[^\s?#]+)[?#]\S*', '\1', 'g')
 WHERE notes ~ 'https?://[^\s?#]+[?#]';
