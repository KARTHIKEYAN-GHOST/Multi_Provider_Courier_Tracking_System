-- Bug fixes 4c1: logins and access.
--
-- An attempt the Engine closes itself, without a result: when the courier refuses a login,
-- the other lookups already queued with it are closed before a worker signs in with it again.
ALTER TYPE attempt_closed_by ADD VALUE 'engine';

-- An organization's admin: like org_user, and may also add couriers (which every organization
-- shares). Named by a platform admin: admin set-role --email ... --role org-admin
-- --organization ...
ALTER TYPE user_role ADD VALUE 'org_admin' AFTER 'org_user';
