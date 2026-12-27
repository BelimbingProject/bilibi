-- Match the Help query without indexing staff questions or tags for customers.
CREATE INDEX core_knowledge_help_english_idx ON core_knowledge_revisions
    USING gin (core_knowledge_search_terms('english', title, '', summary, body_markdown, ''))
    WHERE status = 'published' AND audience = 'external' AND deleted_at IS NULL;

CREATE INDEX core_knowledge_help_simple_idx ON core_knowledge_revisions
    USING gin (core_knowledge_search_terms('simple', bilibi_searchable(title), '',
        bilibi_searchable(summary), bilibi_searchable(body_markdown), ''))
    WHERE status = 'published' AND audience = 'external' AND deleted_at IS NULL;
