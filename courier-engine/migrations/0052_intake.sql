-- Phase 3: one intake. A user gives only a courier's name, a tracking number and whatever the
-- courier gave them (a key, a password, a link); the Engine finds the courier or starts it.

-- Names a courier is also known by, normalised (a-z and 0-9 only, `intake::normalise`): the
-- name a user typed when the courier was started from a tracking request. Code and name are
-- matched directly, so they are not repeated here.
CREATE TABLE provider_aliases (
    normalized  text PRIMARY KEY CHECK (normalized ~ '^[a-z0-9]{1,100}$'),
    provider_id uuid NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_provider_aliases_provider ON provider_aliases (provider_id);

INSERT INTO provider_aliases (normalized, provider_id)
SELECT lower(regexp_replace(name, '[^A-Za-z0-9]', '', 'g')), id
  FROM providers
 WHERE length(lower(regexp_replace(name, '[^A-Za-z0-9]', '', 'g'))) BETWEEN 1 AND 100
ORDER BY created_at, id
ON CONFLICT DO NOTHING;

-- Secrets a requester typed are stored encrypted at once, but held: no lookup, build or worker
-- can use them until a platform admin approves (or confirms) the courier's site. 'admin': stored
-- by an admin through PUT login or the command line, as every login before this migration.
ALTER TABLE provider_credentials
    ADD COLUMN origin  text NOT NULL DEFAULT 'admin' CHECK (origin IN ('admin', 'requester')),
    ADD COLUMN held_at timestamptz;
DROP INDEX ux_provider_credentials_one_active;
CREATE UNIQUE INDEX ux_provider_credentials_one_active
    ON provider_credentials (provider_id, COALESCE(organization_id, '00000000-0000-0000-0000-000000000000'))
    WHERE revoked_at IS NULL AND held_at IS NULL;
CREATE UNIQUE INDEX ux_provider_credentials_one_held
    ON provider_credentials (provider_id, COALESCE(organization_id, '00000000-0000-0000-0000-000000000000'))
    WHERE revoked_at IS NULL AND held_at IS NOT NULL;

-- Who approved the site the courier is reached at: a platform admin, the adder's own address,
-- or the automatic rule (Phase 4). Held secrets are released only on 'admin'.
ALTER TABLE providers ADD COLUMN site_approved_by text
    CHECK (site_approved_by IN ('admin', 'adder', 'auto'));
UPDATE providers SET site_approved_by = 'admin' WHERE discovery = 'approved';
UPDATE providers
   SET site_approved_by = CASE WHEN added_by_organization IS NULL THEN 'admin' ELSE 'adder' END
 WHERE site_approved_by IS NULL AND (tracking_url IS NOT NULL OR cardinality(hosts) > 0);
