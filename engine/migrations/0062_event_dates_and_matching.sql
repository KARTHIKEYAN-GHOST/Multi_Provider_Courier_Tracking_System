-- Phase 9, A3 + A4: couriers print dates without a time ("25 Nov") or no date at all (only a
-- current status). An event says how precise its time is: exact, the day only, or none.
ALTER TABLE tracking_events ADD COLUMN time_precision text NOT NULL DEFAULT 'exact'
    CHECK (time_precision IN ('exact', 'date', 'none'));

-- When an event counts as having happened, for ordering and the "latest" status:
--   none:  when the Engine first stored it (the courier gave no time);
--   date:  the end of its day, but never after the Engine saw it (so a date-only "Delivered"
--          after a timed "Out for delivery" of the same day is still the latest);
--   exact: as before (bug fixes 4c2b): a time more than a day after it was stored is a
--          misread date and counts as when it was stored.
CREATE FUNCTION event_rank_time(occurred_at timestamptz, created_at timestamptz,
                                time_precision text)
RETURNS timestamptz LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE time_precision
        WHEN 'none' THEN created_at
        WHEN 'date' THEN LEAST(occurred_at + interval '23 hours 59 minutes', created_at)
        ELSE CASE WHEN occurred_at > created_at + interval '1 day' THEN created_at
                  ELSE occurred_at END
    END
$$;

-- The dedupe key by precision. An exact event keeps exactly its old key (stored rows keep
-- theirs); a date-only one is keyed on its minute; an undated one on the word "undated", so one
-- undated wording is stored once however many lookups repeat it (its time is the lookup's).
CREATE FUNCTION tracking_event_key_v2(raw_status text, occurred_at timestamptz,
                                      raw_description text, location jsonb,
                                      time_precision text)
RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE time_precision
        WHEN 'exact' THEN tracking_event_key(raw_status, occurred_at, raw_description, location)
        ELSE encode(sha256(convert_to(
            raw_status || chr(31)
            || CASE WHEN time_precision = 'date'
                    THEN to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI')
                    ELSE 'undated' END
            || chr(31) || coalesce(raw_description, '') || chr(31) || coalesce(location::text, ''),
            'UTF8')), 'hex')
    END
$$;

-- A6: the same event reworded by the courier ("Out for Delivery." / "OUT FOR DELIVERY") or
-- moved by seconds is one event: the match key holds only its letters and digits, lower case,
-- and its time to the minute (the day for date-only, "undated" for undated). Events with other
-- words at the same minute keep different keys, so they are never merged.
CREATE FUNCTION event_match_key(raw_status text, raw_description text, occurred_at timestamptz,
                                time_precision text)
RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT md5(lower(regexp_replace(raw_status || ' ' || coalesce(raw_description, ''),
                                    '[^[:alnum:]]+', '', 'g'))
               || chr(31)
               || CASE time_precision
                      WHEN 'none' THEN 'undated'
                      WHEN 'date' THEN to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')
                      ELSE to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI')
                  END)
$$;

-- A6: an event the courier stops showing is withdrawn after two answers without it (it stays
-- visible, marked, and no longer sets the status). Origin (build_trial) came with 0061.
ALTER TABLE tracking_events
    ADD COLUMN match_key text,
    ADD COLUMN last_seen_at timestamptz,
    ADD COLUMN missing_answers integer NOT NULL DEFAULT 0 CHECK (missing_answers >= 0),
    ADD COLUMN withdrawn_at timestamptz;
UPDATE tracking_events
   SET match_key = event_match_key(raw_status, raw_description, occurred_at, time_precision)
 WHERE source = 'courier';
CREATE INDEX ix_tracking_events_match ON tracking_events (shipment_id, match_key)
    WHERE source = 'courier' AND withdrawn_at IS NULL;

-- A2: a courier the AI built without a polling interval was never checked again by itself. Live
-- AI-built couriers get the default (2 h, slowing to 12 h, giving up after 45 days); the
-- hand-written ones keep theirs.
UPDATE providers p
   SET poll_interval_ms = 7200000, poll_max_interval_ms = 43200000, poll_give_up_days = 45
 WHERE p.poll_interval_ms = 0 AND p.status = 'live'
   AND p.code NOT IN ('dummy', 'demosite', 'democargo', 'demosecure')
   AND EXISTS (SELECT 1 FROM repair_tasks t
                WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                  AND t.merged_at IS NOT NULL);
