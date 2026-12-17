-- A system principal's allow may name the companies it may file under.
-- An empty list names none: the capability decision is unchanged (a standing
-- or tenant-wide allow still holds), and a filing path that asks
-- `system_grant_names_company` refuses. A deny stores no companies. Ids are
-- checked in the grant write; this only keeps a zero or a deny-with-companies
-- out of the table.
ALTER TABLE authz_system_grants
    ADD COLUMN company_ids bigint[] NOT NULL DEFAULT '{}';
ALTER TABLE authz_system_grants
    ADD CONSTRAINT authz_system_grants_companies CHECK (
        company_ids = '{}'
        OR (is_allowed AND 0 <> ALL (company_ids))
    );
