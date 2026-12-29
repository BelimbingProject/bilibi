-- A replaced grant, a credential reset or a lost cleanup task could leave
-- reviews waiting for a connection that can never approve them.
SELECT base_agent_api_end_reviews(ARRAY(
    SELECT DISTINCT r.connection_id
    FROM base_agent_api_reviews r JOIN core_agent_connections c ON c.id=r.connection_id
    WHERE r.status IN ('open','refused') AND c.revoked_at IS NOT NULL
), 'The AI connection was revoked.');
