-- Daily (UTC) system-principal AI call count per tenant, bounded by
-- ai.system_calls_per_day; the first spend of a new UTC day restarts it.
CREATE TABLE base_ai_system_budget (
    tenant_id bigint PRIMARY KEY REFERENCES tenants(id),
    day date NOT NULL,
    used integer NOT NULL CHECK (used >= 0)
);

-- Allow budget_exhausted as an unavailable reason in the interaction log.
ALTER TABLE base_ai_interactions DROP CONSTRAINT base_ai_interactions_reason_check;
ALTER TABLE base_ai_interactions ADD CONSTRAINT base_ai_interactions_reason_check
    CHECK (reason IN ('disabled', 'not_configured', 'timeout', 'provider_error', 'budget_exhausted'));
