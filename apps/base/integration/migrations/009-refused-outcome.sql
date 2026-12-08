-- An MCP tool error or JSON-RPC error is HTTP 200 with an application refusal,
-- which is not a connection failure. Existing rows keep their outcome.
ALTER TABLE base_integration_exchanges
 DROP CONSTRAINT base_integration_exchanges_outcome_check;
ALTER TABLE base_integration_exchanges
 ADD CONSTRAINT base_integration_exchanges_outcome_check CHECK (
  outcome IN ('success', 'refused', 'http_error', 'connection_error', 'unknown')
 );
