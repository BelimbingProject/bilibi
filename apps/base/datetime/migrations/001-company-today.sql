-- The zone a company's calendar days are read in: its own localization.timezone,
-- else its tenant's, else UTC, the order Settings resolves. No company means the
-- tenant's. A zone this database's own time zone data does not know is passed
-- over, so one odd value never fails every page that asks for today.
CREATE FUNCTION base_company_zone(target_tenant bigint, target_company bigint) RETURNS text
LANGUAGE sql STABLE PARALLEL SAFE AS $$
  SELECT coalesce((
    SELECT s.value #>> '{}' FROM base_settings s
    WHERE s.key = 'localization.timezone' AND s.tenant_id = target_tenant
      AND ((s.scope_type = 'company' AND s.scope_id = target_company)
        OR (s.scope_type = 'tenant' AND s.scope_id = target_tenant))
      AND pg_input_is_valid('2000-01-01 ' || (s.value #>> '{}'), 'timestamptz')
    ORDER BY s.scope_type = 'company' DESC
    LIMIT 1), 'UTC')
$$;

-- Today where the company works. In a statement over many rows, ask once:
-- (SELECT base_company_today($1, $2)).
CREATE FUNCTION base_company_today(target_tenant bigint, target_company bigint) RETURNS date
LANGUAGE sql STABLE PARALLEL SAFE AS $$
  SELECT (statement_timestamp() AT TIME ZONE base_company_zone(target_tenant, target_company))::date
$$;
