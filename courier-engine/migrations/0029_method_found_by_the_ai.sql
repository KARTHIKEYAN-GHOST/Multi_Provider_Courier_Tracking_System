-- Phase 13: whoever adds a courier gives its name, an address and the login or API key they
-- have; they no longer say whether it is tracked through an API or a website, and no
-- permission is recorded. The AI finds out how the courier is tracked; the migration that
-- comes with its adapter records the method. Until then it is unknown (NULL).
ALTER TABLE providers ALTER COLUMN tracking_method DROP NOT NULL;

COMMENT ON COLUMN providers.tracking_method IS
    'api or scrape, as the adapter does it; NULL while the AI has not built the adapter yet';
COMMENT ON COLUMN providers.scraping_authorized IS
    'No longer used (Phase 13): lookups do not wait for a recorded permission';
