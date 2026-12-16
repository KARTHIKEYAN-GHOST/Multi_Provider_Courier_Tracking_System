-- DAF v3 Phase 18 (spec 09 §15): the secrets broker.

-- 1. A login that was replaced or taken back is erased at that moment. Its row stays (who had
-- which login when), and so does everything in audit_log; only the encrypted value goes. It was
-- kept for ever before, readable by whoever held the database and the master key.
ALTER TABLE provider_credentials
    ALTER COLUMN wrapped_key DROP NOT NULL,
    ALTER COLUMN key_nonce DROP NOT NULL,
    ALTER COLUMN ciphertext DROP NOT NULL,
    ALTER COLUMN nonce DROP NOT NULL,
    -- The Engine could not decrypt it with the master key it has (cleared when it can again).
    ADD COLUMN unreadable_at timestamptz;

CREATE FUNCTION erase_revoked_credential() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.wrapped_key := NULL;
    NEW.key_nonce := NULL;
    NEW.ciphertext := NULL;
    NEW.nonce := NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER erase_revoked_credential
    BEFORE INSERT OR UPDATE ON provider_credentials
    FOR EACH ROW WHEN (NEW.revoked_at IS NOT NULL) EXECUTE FUNCTION erase_revoked_credential();

-- Those replaced before this migration.
UPDATE provider_credentials SET ciphertext = NULL WHERE revoked_at IS NOT NULL;

-- A login that may still be used always has its value.
ALTER TABLE provider_credentials ADD CONSTRAINT ck_credentials_in_use_has_its_value CHECK (
    revoked_at IS NOT NULL
    OR (wrapped_key IS NOT NULL AND key_nonce IS NOT NULL AND ciphertext IS NOT NULL
        AND nonce IS NOT NULL));

-- 2. What a general task asked a person for when its site wanted a sign-in: the values' names
-- only. An organization's admin may then store them once (`courier login <task>`).
ALTER TABLE providers ADD COLUMN login_fields jsonb
    CHECK (login_fields IS NULL
           OR (jsonb_typeof(login_fields) = 'array' AND octet_length(login_fields::text) <= 8192));

-- 3. When a login was last handed out, and who stored it.
CREATE INDEX ix_audit_log_credential ON audit_log (credential_id, occurred_at DESC)
    WHERE credential_id IS NOT NULL;
