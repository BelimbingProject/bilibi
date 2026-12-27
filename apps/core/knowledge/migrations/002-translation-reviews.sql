-- The article's parent_number records the source used when translating. It
-- cannot establish which translation text an approver saw before this upgrade.
ALTER TABLE core_knowledge_revisions
    ADD COLUMN certified_source_number integer CHECK (certified_source_number > 0);
