-- DAF Phase 9 (09 §13): a run the kill switch stops while it runs ends `disabled`. The class
-- the Engine closes it with (its own migration: a new enum value is usable only after the
-- transaction that adds it).
ALTER TYPE error_class ADD VALUE IF NOT EXISTS 'DISABLED';
