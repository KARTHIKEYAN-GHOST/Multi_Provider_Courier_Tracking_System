-- DAF Phase 16 (spec 14): the transport ladder for any task.
--
-- * rungs: what the task's own definition allows the step (the miner writes it); an approval for
--   another rung is refused.
-- * param_sets: short digests of the different inputs the shadow runs had: equal results for one
--   input only prove nothing for the next (14 §6.1).
-- * adapter_version: the adapter whose cheaper way was compared: its version and, after a +, a
--   digest of its files. Another one starts again. A plan says which one it was made for.
ALTER TABLE daf_transport_steps
    ADD COLUMN rungs           jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(rungs) = 'array'),
    ADD COLUMN param_sets      jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(param_sets) = 'array'),
    ADD COLUMN adapter_version text;
ALTER TABLE daf_transport_plans ADD COLUMN adapter_version text;
