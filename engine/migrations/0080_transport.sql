-- DAF Phase 7 (M14 passive miner, M15 transport ladder; spec 14, 13 §5 and records 14, 15).
--
-- * daf_run_journals: each result's network journal v2 (names, shapes, per-run fingerprints;
--   never a value), mined once (mined_at) and then emptied (lines = '[]').
-- * daf_endpoints: the values-free endpoint catalogue (14 §4.3), one row per endpoint.
-- * daf_endpoint_runs: per-run endpoint aggregates (13 record 14), append-only.
-- * daf_transport_steps: per task step, the promotion state machine (14 §6.1).
-- * daf_transport_switch: the kill switch (14 §5). No row = probing OFF. Only a person turns
--   probing on or resets a tripped switch.
-- * daf_probe_budgets: the owner's probe budgets (gate T1).
-- * daf_transport_attempts: every transport attempt (13 record 15), append-only.

CREATE TABLE daf_run_journals (
    job_id      uuid NOT NULL REFERENCES tracking_jobs (id) ON DELETE CASCADE,
    attempt     integer NOT NULL CHECK (attempt >= 1),
    task_key    text NOT NULL CHECK (task_key ~ '^[a-z][a-z0-9_]{0,49}$'),
    lines       jsonb NOT NULL CHECK (jsonb_typeof(lines) = 'array'),
    run_params  jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(run_params) = 'object'),
    attempts    jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(attempts) = 'array'),
    created_at  timestamptz NOT NULL DEFAULT now(),
    mined_at    timestamptz,
    PRIMARY KEY (job_id, attempt)
);
CREATE INDEX ix_daf_run_journals_unmined ON daf_run_journals (created_at) WHERE mined_at IS NULL;

CREATE TABLE daf_endpoints (
    endpoint_id           text PRIMARY KEY CHECK (endpoint_id ~ '^ep_[0-9a-f]{8}$'),
    task_key              text NOT NULL,
    stage                 text NOT NULL,
    step                  text NOT NULL,
    method                text NOT NULL,
    origin                text NOT NULL,
    path_template         text NOT NULL,
    field_names           jsonb NOT NULL,
    shape_digest          text NOT NULL,
    -- [{name, in, provenance, shape?}]
    params                jsonb NOT NULL,
    response              jsonb NOT NULL DEFAULT '{}',
    anti_automation       jsonb NOT NULL DEFAULT '{}',
    runs_seen             integer NOT NULL DEFAULT 0,
    template_digest       text NOT NULL,
    template_stable_runs  integer NOT NULL DEFAULT 0,
    explained_runs        integer NOT NULL DEFAULT 0,
    unexplained_params    integer NOT NULL DEFAULT 0,
    status                text NOT NULL DEFAULT 'observed'
                              CHECK (status IN ('observed', 'explained', 'candidate', 'ineligible')),
    -- Why it is not a candidate (a human-input stage, a secret parameter ...).
    blocked_by            text,
    max_transport         text NOT NULL DEFAULT 'browser'
                              CHECK (max_transport IN ('browser', 'hybrid:tap', 'hybrid:inpage', 'direct')),
    first_seen            timestamptz NOT NULL DEFAULT now(),
    last_seen             timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_endpoints_step ON daf_endpoints (task_key, stage, step);

CREATE TABLE daf_endpoint_runs (
    id               bigserial PRIMARY KEY,
    job_id           uuid NOT NULL,
    endpoint_id      text NOT NULL REFERENCES daf_endpoints (endpoint_id),
    calls            integer NOT NULL CHECK (calls >= 1),
    statuses         jsonb NOT NULL,
    template_digest  text NOT NULL,
    explained        boolean NOT NULL,
    at               timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_endpoint_runs_endpoint ON daf_endpoint_runs (endpoint_id, id);

CREATE TABLE daf_transport_steps (
    task_key            text NOT NULL,
    stage               text NOT NULL,
    step                text NOT NULL,
    endpoint_id         text REFERENCES daf_endpoints (endpoint_id),
    state               text NOT NULL DEFAULT 'browser_only'
                            CHECK (state IN ('browser_only', 'candidate', 'approved_shadow', 'shadowing',
                                             'promotable', 'primary_with_fallback', 'promoted', 'demoted',
                                             'rejected', 'banned')),
    -- The rung tried (shadow) or used (primary); the highest one the manifest allows.
    transport           text NOT NULL DEFAULT 'hybrid:inpage'
                            CHECK (transport IN ('hybrid:tap', 'hybrid:inpage', 'direct')),
    shadow_equal        integer NOT NULL DEFAULT 0 CHECK (shadow_equal >= 0),
    variants            jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(variants) = 'array'),
    primary_runs        integer NOT NULL DEFAULT 0 CHECK (primary_runs >= 0),
    -- Runs of the step since promotion (every 10th uses the browser: keep-alive).
    runs_since          integer NOT NULL DEFAULT 0 CHECK (runs_since >= 0),
    demotions           jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(demotions) = 'array'),
    reason              text,
    updated_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (task_key, stage, step)
);

CREATE TABLE daf_transport_switch (
    scope       text PRIMARY KEY CHECK (scope = 'all' OR scope ~ '^[a-z][a-z0-9_]{0,49}$'),
    probing     boolean NOT NULL,
    -- Set when a stop condition tripped it: only a person turns probing on again.
    tripped     text,
    set_by      text NOT NULL,
    set_at      timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE daf_probe_budgets (
    id                        uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    task_key                  text NOT NULL,
    stage                     text NOT NULL,
    step                      text NOT NULL,
    level                     text NOT NULL CHECK (level IN ('L1', 'L2')),
    total                     integer NOT NULL CHECK (total BETWEEN 1 AND 100),
    per_day                   integer NOT NULL CHECK (per_day BETWEEN 1 AND 20),
    used                      integer NOT NULL DEFAULT 0 CHECK (used >= 0 AND used <= total),
    max_consecutive_failures  integer NOT NULL DEFAULT 2 CHECK (max_consecutive_failures BETWEEN 1 AND 5),
    consecutive_failures      integer NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    expires_at                timestamptz NOT NULL,
    approved_by               text NOT NULL,
    approved_at               timestamptz NOT NULL DEFAULT now(),
    revoked                   boolean NOT NULL DEFAULT false
);
CREATE INDEX ix_daf_probe_budgets_step ON daf_probe_budgets (task_key, stage, step) WHERE NOT revoked;

CREATE TABLE daf_transport_attempts (
    id           bigserial PRIMARY KEY,
    job_id       uuid NOT NULL,
    task_key     text NOT NULL,
    stage        text NOT NULL,
    step         text NOT NULL,
    transport    text NOT NULL,
    mode         text NOT NULL,
    outcome      text NOT NULL,
    attempt      jsonb NOT NULL,
    decision     text NOT NULL DEFAULT 'none',
    at           timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_daf_transport_attempts_step ON daf_transport_attempts (task_key, stage, step, id);

CREATE FUNCTION daf_transport_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION '% is append-only', TG_TABLE_NAME USING ERRCODE = 'P0001';
END $$;
CREATE TRIGGER daf_transport_attempts_append_only BEFORE UPDATE OR DELETE ON daf_transport_attempts
    FOR EACH ROW EXECUTE FUNCTION daf_transport_append_only();
CREATE TRIGGER daf_endpoint_runs_append_only BEFORE UPDATE OR DELETE ON daf_endpoint_runs
    FOR EACH ROW EXECUTE FUNCTION daf_transport_append_only();

-- Each plan the Engine handed a worker (one per job attempt and step). A reported attempt is
-- applied only when it matches its plan: a worker cannot report a probe it was not given.
CREATE TABLE daf_transport_plans (
    job_id      uuid NOT NULL,
    attempt     integer NOT NULL,
    stage       text NOT NULL,
    step        text NOT NULL,
    task_key    text NOT NULL,
    mode        text NOT NULL CHECK (mode IN ('browser', 'keepalive_browser', 'shadow', 'primary')),
    transport   text NOT NULL,
    endpoint_id text,
    budget_id   uuid REFERENCES daf_probe_budgets (id),
    applied     boolean NOT NULL DEFAULT false,
    at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (job_id, attempt, stage, step)
);
CREATE INDEX ix_daf_transport_plans_budget ON daf_transport_plans (budget_id, at) WHERE budget_id IS NOT NULL;
