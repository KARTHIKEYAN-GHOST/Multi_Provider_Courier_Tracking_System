-- The owner's choice (2026-12-07): demo couriers never run on a production server. 'democargo'
-- and 'demosecure', demo couriers of the demo website that the AI built in earlier tests, become
-- test providers like 'dummy' and 'demosite': the Engine offers them only with
-- ENABLE_DUMMY_PROVIDER=true (tests), and their workers start only with the Compose profile
-- "test". Their rows and history are kept. The Engine applies the switch at its next start.
UPDATE providers SET is_test = true, updated_at = now()
 WHERE code IN ('democargo', 'demosecure') AND NOT is_test;
