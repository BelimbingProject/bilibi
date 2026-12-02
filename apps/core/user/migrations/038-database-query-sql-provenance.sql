ALTER TABLE user_database_queries
    ADD COLUMN sql_saved_by bigint,
    ADD COLUMN sql_saved_at timestamptz,
    ADD COLUMN sql_saved_via_ai boolean NOT NULL DEFAULT false,
    ADD COLUMN sql_saved_client text,
    ADD CONSTRAINT user_database_queries_sql_provenance CHECK (
        (sql_saved_by IS NULL AND sql_saved_at IS NULL AND NOT sql_saved_via_ai AND sql_saved_client IS NULL)
        OR (sql_saved_by IS NOT NULL AND sql_saved_by = user_id AND sql_saved_at IS NOT NULL
            AND (sql_saved_via_ai OR sql_saved_client IS NULL))
    );
