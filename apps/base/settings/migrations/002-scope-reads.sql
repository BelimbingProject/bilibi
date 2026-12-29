-- A page load reads every value of the scopes it uses at once. The unique
-- index starts with the key, so it cannot find a scope's rows.
CREATE INDEX base_settings_scope ON base_settings (tenant_id, scope_type, scope_id);
