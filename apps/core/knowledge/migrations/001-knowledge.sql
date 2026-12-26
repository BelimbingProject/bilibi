-- Shared tenant knowledge base (`core/knowledge`, ADR 52): categories,
-- languages, articles, immutable revisions, synchronous publish-time passages,
-- private Media attachment bindings, Workflow approval rounds, cross-module
-- record links, usefulness votes and daily views, Markdown templates, and
-- PII-scrubbed unanswered questions.

CREATE FUNCTION core_knowledge_join_text(items text[])
RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT array_to_string(coalesce(items, '{}'::text[]), ' ')
$$;

CREATE FUNCTION core_knowledge_search_terms(
    config regconfig,
    title text,
    questions text,
    summary text,
    body text,
    tags text
) RETURNS tsvector LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT setweight(to_tsvector(config, coalesce(title, '')), 'A')
        || setweight(to_tsvector(config, coalesce(questions, '')), 'A')
        || setweight(to_tsvector(config, coalesce(summary, '')), 'B')
        || setweight(to_tsvector(config, coalesce(tags, '')), 'B')
        || setweight(to_tsvector(config, coalesce(body, '')), 'C')
$$;

CREATE TABLE core_knowledge_categories (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    parent_id bigint,
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 120),
    position integer NOT NULL DEFAULT 0,
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, id),
    FOREIGN KEY (tenant_id, parent_id) REFERENCES core_knowledge_categories(tenant_id, id),
    CHECK (parent_id IS DISTINCT FROM id)
);
CREATE INDEX core_knowledge_categories_tree_idx
    ON core_knowledge_categories(tenant_id, parent_id, position, id);

CREATE TABLE core_knowledge_languages (
    id bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    code text NOT NULL CHECK (code ~ '^[a-z]{2,3}(-[A-Z]{2})?$'),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 60),
    is_base boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, code)
);
CREATE UNIQUE INDEX core_knowledge_languages_base_idx
    ON core_knowledge_languages(tenant_id) WHERE is_base;

CREATE TABLE core_knowledge_articles (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    author_id bigint NOT NULL,
    source_kind text,
    source_id text,
    language text NOT NULL DEFAULT 'en' CHECK (language ~ '^[a-z]{2,3}(-[A-Z]{2})?$'),
    parent_article_id bigint,
    parent_number integer CHECK (parent_number > 0),
    active_revision_id bigint,
    published_revision_id bigint,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    deleted_at timestamptz,
    UNIQUE (tenant_id, id),
    CHECK ((source_kind IS NULL) = (source_id IS NULL)),
    CHECK ((parent_article_id IS NULL) = (parent_number IS NULL)),
    CHECK (parent_article_id IS DISTINCT FROM id),
    FOREIGN KEY (tenant_id, parent_article_id) REFERENCES core_knowledge_articles(tenant_id, id)
);
CREATE INDEX core_knowledge_articles_source_idx
    ON core_knowledge_articles(tenant_id, source_kind, source_id);
CREATE UNIQUE INDEX core_knowledge_articles_localization_idx
    ON core_knowledge_articles(tenant_id, parent_article_id, language)
    WHERE parent_article_id IS NOT NULL AND deleted_at IS NULL;
CREATE INDEX core_knowledge_articles_language_idx
    ON core_knowledge_articles(tenant_id, language) WHERE deleted_at IS NULL;

CREATE TABLE core_knowledge_revisions (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    article_id bigint NOT NULL,
    number integer NOT NULL CHECK (number > 0),
    title text NOT NULL CHECK (length(btrim(title)) BETWEEN 1 AND 255),
    summary text NOT NULL DEFAULT '' CHECK (length(summary) <= 500),
    questions text[] NOT NULL DEFAULT '{}' CHECK (cardinality(questions) <= 10),
    body_markdown text NOT NULL DEFAULT '' CHECK (length(body_markdown) <= 32000),
    audience text NOT NULL CHECK (audience IN ('internal', 'partner', 'external')),
    for_support boolean NOT NULL DEFAULT false,
    category_id bigint,
    tags text[] NOT NULL DEFAULT '{}' CHECK (cardinality(tags) <= 20),
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'in_review', 'approved', 'published', 'expired')),
    approver_id bigint,
    publish_on_approve boolean NOT NULL DEFAULT true,
    verified_at timestamptz,
    review_due_on date,
    publish_at timestamptz,
    expires_at timestamptz,
    published_at timestamptz,
    useful_count integer NOT NULL DEFAULT 0 CHECK (useful_count >= 0),
    not_useful_count integer NOT NULL DEFAULT 0 CHECK (not_useful_count >= 0),
    view_count integer NOT NULL DEFAULT 0 CHECK (view_count >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    deleted_at timestamptz,
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    search_vector tsvector GENERATED ALWAYS AS (
        core_knowledge_search_terms(
            'english',
            title,
            core_knowledge_join_text(questions),
            summary,
            body_markdown,
            core_knowledge_join_text(tags)
        )
    ) STORED,
    simple_search_vector tsvector GENERATED ALWAYS AS (
        core_knowledge_search_terms(
            'simple',
            bilibi_searchable(title),
            bilibi_searchable(core_knowledge_join_text(questions)),
            bilibi_searchable(summary),
            bilibi_searchable(body_markdown),
            bilibi_searchable(core_knowledge_join_text(tags))
        )
    ) STORED,
    UNIQUE (tenant_id, id),
    UNIQUE (tenant_id, article_id, number),
    UNIQUE (tenant_id, article_id, id),
    FOREIGN KEY (tenant_id, article_id) REFERENCES core_knowledge_articles(tenant_id, id),
    FOREIGN KEY (tenant_id, category_id) REFERENCES core_knowledge_categories(tenant_id, id),
    CHECK (publish_at IS NULL OR expires_at IS NULL OR expires_at > publish_at),
    CHECK (status <> 'published' OR published_at IS NOT NULL)
);
CREATE UNIQUE INDEX core_knowledge_one_published_revision_per_article
    ON core_knowledge_revisions(tenant_id, article_id)
    WHERE status = 'published' AND deleted_at IS NULL;
CREATE INDEX core_knowledge_revisions_search_idx
    ON core_knowledge_revisions USING gin(search_vector);
CREATE INDEX core_knowledge_revisions_simple_search_idx
    ON core_knowledge_revisions USING gin(simple_search_vector);
CREATE INDEX core_knowledge_revisions_tags_idx
    ON core_knowledge_revisions USING gin(tags);
CREATE INDEX core_knowledge_revisions_article_idx
    ON core_knowledge_revisions(tenant_id, article_id, number DESC);
CREATE INDEX core_knowledge_revisions_publish_due_idx
    ON core_knowledge_revisions(tenant_id, publish_at)
    WHERE status = 'approved' AND deleted_at IS NULL;
CREATE INDEX core_knowledge_revisions_expire_due_idx
    ON core_knowledge_revisions(tenant_id, expires_at)
    WHERE status = 'published' AND deleted_at IS NULL;
CREATE INDEX core_knowledge_revisions_useful_idx
    ON core_knowledge_revisions(tenant_id, useful_count DESC, view_count DESC)
    WHERE status = 'published' AND deleted_at IS NULL;
CREATE INDEX core_knowledge_revisions_support_idx
    ON core_knowledge_revisions(tenant_id, article_id)
    WHERE for_support AND status = 'published' AND deleted_at IS NULL;

ALTER TABLE core_knowledge_articles
    ADD FOREIGN KEY (tenant_id, id, active_revision_id)
    REFERENCES core_knowledge_revisions(tenant_id, article_id, id);
ALTER TABLE core_knowledge_articles
    ADD FOREIGN KEY (tenant_id, id, published_revision_id)
    REFERENCES core_knowledge_revisions(tenant_id, article_id, id);

CREATE TABLE core_knowledge_passages (
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    article_id bigint NOT NULL,
    revision_id bigint NOT NULL,
    position smallint NOT NULL CHECK (position >= 0),
    heading text NOT NULL DEFAULT '' CHECK (char_length(heading) <= 1000),
    slug text NOT NULL DEFAULT '' CHECK (char_length(slug) <= 200),
    start_offset integer NOT NULL CHECK (start_offset >= 0),
    end_offset integer NOT NULL CHECK (end_offset >= start_offset),
    body text NOT NULL CHECK (char_length(body) BETWEEN 1 AND 2000),
    tsconfig text NOT NULL CHECK (tsconfig ~ '^[a-z]{3,20}$'),
    search_vector tsvector NOT NULL,
    PRIMARY KEY (tenant_id, revision_id, position),
    FOREIGN KEY (tenant_id, article_id, revision_id)
        REFERENCES core_knowledge_revisions(tenant_id, article_id, id) ON DELETE CASCADE
);
CREATE INDEX core_knowledge_passages_search_idx
    ON core_knowledge_passages USING gin(search_vector);
CREATE INDEX core_knowledge_passages_article_idx
    ON core_knowledge_passages(tenant_id, article_id, revision_id);
CREATE INDEX core_knowledge_passages_config_idx
    ON core_knowledge_passages(tenant_id, tsconfig);

CREATE TABLE core_knowledge_files (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    revision_id bigint NOT NULL,
    public_id text NOT NULL CHECK (length(public_id) = 26),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 255),
    position integer NOT NULL CHECK (position BETWEEN 0 AND 19),
    FOREIGN KEY (tenant_id, revision_id) REFERENCES core_knowledge_revisions(tenant_id, id) ON DELETE CASCADE,
    UNIQUE (tenant_id, revision_id, public_id),
    UNIQUE (tenant_id, revision_id, position)
);
CREATE INDEX core_knowledge_files_public_idx
    ON core_knowledge_files(tenant_id, public_id);

CREATE TABLE core_knowledge_reviews (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    revision_id bigint NOT NULL,
    revision_version bigint NOT NULL,
    company_id bigint NOT NULL CHECK (company_id > 0),
    author_id bigint NOT NULL,
    approver_id bigint,
    publish_on_approve boolean NOT NULL DEFAULT true,
    title text NOT NULL,
    request_id bigint,
    status text NOT NULL DEFAULT 'awaiting' CHECK (status IN ('awaiting', 'approved', 'rejected', 'recalled')),
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, id),
    FOREIGN KEY (tenant_id, revision_id) REFERENCES core_knowledge_revisions(tenant_id, id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX core_knowledge_reviews_awaiting_idx
    ON core_knowledge_reviews(tenant_id, revision_id) WHERE status = 'awaiting';
CREATE INDEX core_knowledge_reviews_revision_idx
    ON core_knowledge_reviews(tenant_id, revision_id, id DESC);

CREATE TABLE core_knowledge_links (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    article_id bigint NOT NULL,
    record_kind text NOT NULL CHECK (octet_length(record_kind) BETWEEN 1 AND 100),
    record_id text NOT NULL CHECK (octet_length(record_id) BETWEEN 1 AND 64),
    linked_by bigint NOT NULL DEFAULT 0,
    linked_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, id),
    UNIQUE (tenant_id, article_id, record_kind, record_id),
    FOREIGN KEY (tenant_id, article_id) REFERENCES core_knowledge_articles(tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX core_knowledge_links_record_idx
    ON core_knowledge_links(tenant_id, record_kind, record_id);

CREATE TABLE core_knowledge_votes (
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    article_id bigint NOT NULL,
    revision_id bigint NOT NULL,
    voter_kind text NOT NULL CHECK (voter_kind IN ('user', 'customer')),
    voter_id bigint NOT NULL CHECK (voter_id > 0),
    useful boolean NOT NULL,
    voted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, revision_id, voter_kind, voter_id),
    FOREIGN KEY (tenant_id, article_id, revision_id)
        REFERENCES core_knowledge_revisions(tenant_id, article_id, id) ON DELETE CASCADE
);
CREATE INDEX core_knowledge_votes_voter_idx
    ON core_knowledge_votes(tenant_id, voter_kind, voter_id);

CREATE TABLE core_knowledge_views (
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    article_id bigint NOT NULL,
    revision_id bigint NOT NULL,
    viewer_kind text NOT NULL CHECK (viewer_kind IN ('user', 'customer')),
    viewer_id bigint NOT NULL CHECK (viewer_id > 0),
    day date NOT NULL,
    PRIMARY KEY (tenant_id, revision_id, viewer_kind, viewer_id, day),
    FOREIGN KEY (tenant_id, article_id, revision_id)
        REFERENCES core_knowledge_revisions(tenant_id, article_id, id) ON DELETE CASCADE
);
CREATE INDEX core_knowledge_views_viewer_idx
    ON core_knowledge_views(tenant_id, viewer_kind, viewer_id);

CREATE TABLE core_knowledge_templates (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 120),
    body_markdown text NOT NULL CHECK (length(body_markdown) BETWEEN 1 AND 32000),
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_by bigint NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, id)
);
CREATE UNIQUE INDEX core_knowledge_templates_name_idx
    ON core_knowledge_templates(tenant_id, lower(btrim(name)));

CREATE TABLE core_knowledge_gaps (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    audience text NOT NULL CHECK (audience IN ('internal', 'partner', 'external')),
    language text NOT NULL DEFAULT 'en' CHECK (language ~ '^[a-z]{2,3}(-[A-Z]{2})?$'),
    topic text NOT NULL CHECK (length(btrim(topic)) BETWEEN 1 AND 200),
    topic_hash text NOT NULL CHECK (topic_hash ~ '^[0-9a-f]{64}$'),
    sample_question text NOT NULL CHECK (length(sample_question) BETWEEN 1 AND 500),
    ask_count integer NOT NULL DEFAULT 1 CHECK (ask_count >= 1),
    source_kind text,
    source_id text,
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved', 'dismissed')),
    article_id bigint,
    first_asked_at timestamptz NOT NULL DEFAULT now(),
    last_asked_at timestamptz NOT NULL DEFAULT now(),
    resolved_at timestamptz,
    expires_at timestamptz NOT NULL DEFAULT (now() + interval '90 days'),
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, id),
    CHECK ((source_kind IS NULL) = (source_id IS NULL)),
    FOREIGN KEY (tenant_id, article_id) REFERENCES core_knowledge_articles(tenant_id, id) ON DELETE SET NULL
);
CREATE UNIQUE INDEX core_knowledge_gaps_open_topic_idx
    ON core_knowledge_gaps(tenant_id, audience, language, topic_hash)
    WHERE status = 'open';
CREATE INDEX core_knowledge_gaps_list_idx
    ON core_knowledge_gaps(tenant_id, status, ask_count DESC, last_asked_at DESC, id DESC);
CREATE INDEX core_knowledge_gaps_article_idx
    ON core_knowledge_gaps(tenant_id, article_id) WHERE article_id IS NOT NULL;
CREATE INDEX core_knowledge_gaps_source_idx
    ON core_knowledge_gaps(tenant_id, source_kind, source_id) WHERE source_kind IS NOT NULL;
CREATE INDEX core_knowledge_gaps_expires_idx
    ON core_knowledge_gaps(tenant_id, expires_at);

INSERT INTO base_personal_data_kinds(kind, module, fields, subject_identifier, person) VALUES
    ('core.knowledge.rating', 'core/knowledge', ARRAY[]::text[], false, false),
    ('core.knowledge.gap', 'core/knowledge', ARRAY['sample_question']::text[], false, false);
