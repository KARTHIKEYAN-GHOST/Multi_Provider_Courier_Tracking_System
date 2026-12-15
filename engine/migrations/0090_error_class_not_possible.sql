-- DAF Phase 13: what was asked cannot be done, and the adapter says why (its own migration: a
-- new enum value is usable only after the transaction that adds it).
ALTER TYPE error_class ADD VALUE IF NOT EXISTS 'NOT_POSSIBLE';
