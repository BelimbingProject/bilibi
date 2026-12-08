INSERT INTO role_capabilities (tenant_id, role_id, capability)
SELECT tenant_id, id, 'agent.chat.view'
  FROM roles
 WHERE is_system AND NOT grant_all AND code IN ('staff', 'tenant_owner')
ON CONFLICT DO NOTHING;
