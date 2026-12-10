-- Phase 4: the registrable domain of a courier's approved site (services/psl.rs, from the
-- public suffix list). Within it, the AI may reach any host written literally in the code for
-- requests WITHOUT secrets; logins and answers go only to the approved host(s). NULL: the
-- exact hosts only, as before. No backfill: existing couriers keep exact-host behaviour until a
-- platform admin approves their site again.
ALTER TABLE providers ADD COLUMN domain text
    CHECK (domain ~ '^[a-z0-9-]+(\.[a-z0-9-]+)+$' AND domain !~ '(^|\.)xn--' AND length(domain) <= 253);
