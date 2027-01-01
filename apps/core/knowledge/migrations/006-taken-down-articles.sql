-- Taking an article down changes nobody's access. While a draft in another
-- category waits and either category is limited, the text taken down goes on
-- deciding who may open the article, until something is published again or the
-- draft is deleted.
ALTER TABLE core_knowledge_articles ADD COLUMN taken_down_revision_id bigint;
ALTER TABLE core_knowledge_articles
    ADD FOREIGN KEY (tenant_id, id, taken_down_revision_id)
    REFERENCES core_knowledge_revisions(tenant_id, article_id, id);
