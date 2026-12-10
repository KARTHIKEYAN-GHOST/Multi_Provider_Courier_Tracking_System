-- A courier for the tests that needs a login: an API courier with a key stored as a
-- credential, a dispatch interval, a polling policy and its own status wording. It is not a
-- test provider (is_test false), so it behaves as a real courier would. No courier of this
-- kind ships with the system any more; the tests need one.
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential, min_dispatch_interval_ms,
                       poll_interval_ms, poll_max_interval_ms)
VALUES ('01900000-0000-7000-8000-000000000901', 'keyed', 'Keyed Courier', 'api',
        20000, 900000, 30000, 4, 5000, 300000, true, 5000, 1800000, 21600000);

INSERT INTO adapters (id, provider_id, key, method, queue_name)
VALUES ('01900000-0000-7000-8000-000000000902', '01900000-0000-7000-8000-000000000901',
        'keyed', 'api', 'adapter.keyed.jobs');

INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
VALUES
    ('01900000-0000-7000-8000-000000000911', '01900000-0000-7000-8000-000000000901', 'pre-transit', 'CREATED'),
    ('01900000-0000-7000-8000-000000000912', '01900000-0000-7000-8000-000000000901', 'transit',     'IN_TRANSIT'),
    ('01900000-0000-7000-8000-000000000913', '01900000-0000-7000-8000-000000000901', 'delivered',   'DELIVERED'),
    ('01900000-0000-7000-8000-000000000914', '01900000-0000-7000-8000-000000000901', 'failure',     'EXCEPTION'),
    ('01900000-0000-7000-8000-000000000915', '01900000-0000-7000-8000-000000000901', 'unknown',     'UNKNOWN');
