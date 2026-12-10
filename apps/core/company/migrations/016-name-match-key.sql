-- The exact name lookup compares a stored key instead of folding every
-- company's name on every call (issue #1276). The key is the same fold the
-- caller uses: letters and digits only, upper case, with Sdn Bhd in its short
-- spelling. It is generated from the row's own name, so existing rows get it
-- without a rewrite.
ALTER TABLE companies
    ADD COLUMN name_key text GENERATED ALWAYS AS (
        replace(
            replace(upper(regexp_replace(COALESCE(name, ''), '[^[:alnum:]]', '', 'g')), 'SENDIRIAN', 'SDN'),
            'BERHAD', 'BHD'
        )
    ) STORED;
CREATE INDEX companies_name_key ON companies(tenant_id,name_key) WHERE deleted_at IS NULL AND name_key <> '';
