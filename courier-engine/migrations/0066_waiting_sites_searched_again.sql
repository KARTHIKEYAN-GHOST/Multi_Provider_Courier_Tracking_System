-- Review of Phase 9: a courier left waiting for an admin's approval of its site (discovery =
-- 'waiting', from before Phase 9) was never moved on: Phase 9 builds only couriers whose site
-- is chosen ('approved') and searches only 'searching' ones, and raises no domain_waiting
-- alert any more. Such couriers are searched for again by themselves. The address found for
-- them stays only as a hint: a candidate of its domain the search finds and an independent
-- source names is put first (discovery::found); it is never chosen on its own.
UPDATE providers
   SET discovery = 'searching',
       discovery_evidence = jsonb_build_object('source', 'waiting_before_phase_9'),
       updated_at = now()
 WHERE discovery = 'waiting' AND status = 'building';
