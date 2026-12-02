-- Bug fixes 2 (docs/safety.md): what the review's open findings needed in the database.

-- Item 3 and 4: a repair or new courier proposed in a pull request (S4) is known to be merged
-- when the repair service reports it. Before S4 the service pushed straight to main, so every
-- task published until now counts as merged when it was published.
ALTER TABLE repair_tasks ADD COLUMN merged_at timestamptz;
UPDATE repair_tasks SET merged_at = finished_at WHERE status = 'published';

-- Item 9: each claim of a task gets its own token; only the holder of the current claim may
-- report the task's result or fetch its login.
ALTER TABLE repair_tasks ADD COLUMN claim_token uuid;

-- Item 5: an event is identified by its status, time, description and location, so two
-- different events at the same time (two hubs, two scans) are both kept. The key is computed
-- here, by the database, for every insert and for the events already stored, so both are
-- always computed the same way (jsonb's text form does not depend on key order).
CREATE FUNCTION tracking_event_key(raw_status text, occurred_at timestamptz,
                                   raw_description text, location jsonb)
RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT encode(sha256(convert_to(
        raw_status || chr(31) || extract(epoch FROM occurred_at)::text || chr(31)
        || coalesce(raw_description, '') || chr(31) || coalesce(location::text, ''),
        'UTF8')), 'hex')
$$;
UPDATE tracking_events
   SET dedupe_key = tracking_event_key(raw_status, occurred_at, raw_description, location);

-- Item 8: a message the broker cannot route (no queue bound) is parked after a few tries
-- instead of being retried for ever; /readyz counts parked messages.
ALTER TYPE outbox_status ADD VALUE 'parked';
