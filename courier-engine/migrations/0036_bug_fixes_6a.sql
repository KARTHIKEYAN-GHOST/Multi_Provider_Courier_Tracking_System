-- Bug fixes 6a: whose login a repair task is given, chosen when the task is claimed.
--
-- 'public' (the platform's login), 'org:<id>' (that organization's), or 'none' (no login it may
-- use). The claim's failure samples and trial numbers are only shared shipments and those of
-- this owner; the login handed out later must be this owner's. NULL: claimed before this
-- migration (the login is chosen as before).
ALTER TABLE repair_tasks ADD COLUMN login_scope text
    CONSTRAINT repair_tasks_login_scope_check CHECK (
        login_scope IS NULL OR login_scope IN ('public', 'none')
        OR login_scope ~ '^org:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$');
