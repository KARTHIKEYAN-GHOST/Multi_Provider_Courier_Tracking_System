-- DAF v3 Phase 2c: a person's answer was handed to a worker (the submission journal's
-- intent) and no outcome of it was ever observed (no completion). The submission is
-- ambiguous: it is never retried (spec 09 §3.4). Assigned only by the Engine.
--
-- On its own: a new enum value cannot be used in the transaction that adds it, and 0075
-- uses it.
ALTER TYPE error_class ADD VALUE 'AMBIGUOUS_LOOKUP';
