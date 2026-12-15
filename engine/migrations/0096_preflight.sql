-- DAF Phase 17 (M5; spec 02 §8, 09 §18): what each worker proved before it took work.
--
-- * daf_attestations: one line per adapter and environment (the digests of its program and
--   packages, its Python and browser): the checks that really ran, and when all of them last
--   passed. Another environment, another set of stored logins, or a pass that is too old asks
--   for the full checks again.
-- * daf_site_looks: what the site's public start page said after that change. Shown to platform
--   admins; it stops nothing.
CREATE TABLE daf_attestations (
    adapter_id        uuid NOT NULL REFERENCES adapters (id) ON DELETE CASCADE,
    identity          text NOT NULL CHECK (identity ~ '^sha256:[0-9a-f]{12}$'),
    environment       jsonb NOT NULL CHECK (jsonb_typeof(environment) = 'object'),
    credential_digest text NOT NULL,
    passed            boolean NOT NULL,
    mode              text NOT NULL CHECK (mode IN ('fast', 'full')),
    suites            jsonb NOT NULL CHECK (jsonb_typeof(suites) = 'array'),
    worker_id         text NOT NULL CHECK (length(worker_id) BETWEEN 1 AND 100),
    first_seen_at     timestamptz NOT NULL DEFAULT now(),
    full_passed_at    timestamptz,
    failing_since     timestamptz,
    checked_at        timestamptz NOT NULL DEFAULT now(),
    -- A worker that passed says every few minutes that it still works.
    working_at        timestamptz,
    PRIMARY KEY (adapter_id, identity)
);
CREATE INDEX ix_daf_attestations_newest ON daf_attestations (adapter_id, checked_at DESC);

CREATE TABLE daf_site_looks (
    adapter_id  uuid NOT NULL,
    identity    text NOT NULL,
    look        jsonb NOT NULL CHECK (jsonb_typeof(look) = 'object'),
    at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (adapter_id, identity),
    FOREIGN KEY (adapter_id, identity) REFERENCES daf_attestations ON DELETE CASCADE
);
