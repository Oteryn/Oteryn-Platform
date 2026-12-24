-- The Game catalogue may carry a ninth capability, `town`. Both checks only widen,
-- so every stored row still satisfies them.
ALTER TABLE world_catalog_records DROP CONSTRAINT world_catalog_records_capability_id_check;
ALTER TABLE world_catalog_records ADD CONSTRAINT world_catalog_records_capability_id_check
    CHECK (capability_id IN ('item','creature','creature_loot','npc','npc_shop','spell','quest','achievement','town'));
ALTER TABLE world_catalog_versions DROP CONSTRAINT world_catalog_versions_capabilities_check;
ALTER TABLE world_catalog_versions ADD CONSTRAINT world_catalog_versions_capabilities_check
    CHECK (cardinality(capabilities) BETWEEN 1 AND 8 AND
        capabilities <@ ARRAY['achievement','creature','creature_loot','item','npc','quest','spell','town']::text[]);
