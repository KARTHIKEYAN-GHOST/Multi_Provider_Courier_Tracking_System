-- A requester's secret that holds only the link they were given (`link_full`) is no login:
-- the worker gets a login without the link, so releasing it would start lookups with an empty
-- login and block the organization's real login later. Such a row stays held; only the build
-- reads its link (`link_for_repair`), and a later secret with a login takes the link over.
ALTER TABLE provider_credentials ADD COLUMN link_only boolean NOT NULL DEFAULT false;
