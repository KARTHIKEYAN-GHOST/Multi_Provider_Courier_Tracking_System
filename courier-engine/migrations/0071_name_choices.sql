-- 2026-12-09: a spelling an organization picked a courier for from a "did you mean" list
-- ("Dumy Couer" -> Dummy Courier) finds that courier the next time anyone of the same
-- organization types it, without asking again. Kept per organization (NULL: the platform's
-- admins), so one organization's choice never steers another's lookups; the global
-- provider_aliases (the names couriers were added by) are unchanged. `intake::remember_choice`
-- stores one only when the typed name really offered that courier.
CREATE TABLE provider_name_choices (
    organization_id uuid REFERENCES organizations (id) ON DELETE CASCADE,
    normalized      text NOT NULL CHECK (normalized ~ '^[a-z0-9]{1,100}$'),
    provider_id     uuid NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX ux_provider_name_choices
    ON provider_name_choices (COALESCE(organization_id, '00000000-0000-0000-0000-000000000000'::uuid),
                              normalized);
CREATE INDEX ix_provider_name_choices_provider ON provider_name_choices (provider_id);
