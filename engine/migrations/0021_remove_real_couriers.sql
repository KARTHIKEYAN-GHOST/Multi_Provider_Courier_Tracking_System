-- The adapters of the real couriers are removed from the system: DHL, Delhivery, Safexpress,
-- ABT Parcel Service, Balaji Roadlines and The Professional Couriers. Only the test couriers
-- (dummy, demo site) ship with it now; any other courier is added as 'building' and the AI
-- repair service writes its adapter (Phase 12).
--
-- Their rows go with them. A courier that already has shipments on record cannot vanish
-- without losing their history; such an installation keeps its rows, switched off, and
-- nothing is sent to it any more (as for SkyKing in 0019).
DO $$
DECLARE
    gone constant text[] := ARRAY['dhl', 'delhivery', 'safexpress', 'abt', 'balaji', 'professional'];
    courier record;
BEGIN
    FOR courier IN SELECT id, code FROM providers WHERE code = ANY (gone) LOOP
        IF EXISTS (SELECT 1 FROM shipments WHERE provider_id = courier.id) THEN
            UPDATE adapters SET enabled = false, updated_at = now() WHERE provider_id = courier.id;
            UPDATE providers SET enabled = false, scraping_authorized = false, updated_at = now()
             WHERE id = courier.id;
        ELSE
            DELETE FROM worker_tokens
             WHERE adapter_id IN (SELECT id FROM adapters WHERE provider_id = courier.id);
            DELETE FROM adapter_versions
             WHERE adapter_id IN (SELECT id FROM adapters WHERE provider_id = courier.id);
            DELETE FROM adapter_failure_samples WHERE provider_id = courier.id;
            DELETE FROM provider_credentials WHERE provider_id = courier.id;
            DELETE FROM provider_status_mappings WHERE provider_id = courier.id;
            DELETE FROM adapters WHERE provider_id = courier.id;
            DELETE FROM providers WHERE id = courier.id;
        END IF;
    END LOOP;
    -- Repair work for an adapter that no longer exists has nothing left to do.
    DELETE FROM repair_tasks WHERE adapter_key = ANY (gone) AND status IN ('pending', 'running');
END
$$;
