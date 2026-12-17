-- Record the durable AI connection ID on both audit ledgers so Record History,
-- Data Mutations and Audit Actions attribute AI writes to both the AI
-- connection and the person it acted on behalf of.
ALTER TABLE base_audit_mutations
    ADD COLUMN agent_connection_id bigint CHECK (agent_connection_id > 0);

ALTER TABLE base_audit_actions
    ADD COLUMN agent_connection_id bigint CHECK (agent_connection_id > 0);

-- The evidence guard of migrations 018 and 019, keeping agent_connection_id
-- immutable on erasure beside agent_permission and actor_tenant_id.
CREATE OR REPLACE FUNCTION base_audit_evidence_v1() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  ledger text := coalesce(TG_ARGV[0], TG_TABLE_NAME);
  moving boolean := false;
BEGIN
  IF ledger IN ('base_audit_mutations', 'base_audit_actions') THEN
    IF TG_OP = 'UPDATE' THEN moving := NEW.partition_month IS DISTINCT FROM OLD.partition_month;
    ELSIF TG_OP = 'DELETE' THEN moving := true;
    ELSIF TG_OP = 'INSERT' THEN moving := NEW.chain_seq IS NOT NULL;
    END IF;
    IF moving THEN
    IF base_audit_within('base_audit_remove_partition', TG_RELID) THEN
      IF TG_OP = 'UPDATE' THEN
        IF NEW.partition_month = 'infinity'::date AND isfinite(OLD.partition_month) THEN
          OLD.partition_month := NEW.partition_month;
          RETURN OLD;
        END IF;
      ELSIF TG_OP = 'DELETE' THEN
        RETURN OLD;
      ELSIF TG_OP = 'INSERT' AND NEW.partition_month = 'infinity'::date AND NEW.chain_seq IS NOT NULL THEN
        RETURN NEW;
      END IF;
    END IF;
    IF base_audit_within('base_audit_toggle_retained', TG_RELID) THEN
      IF TG_OP = 'UPDATE' THEN
        IF OLD.partition_month = 'infinity'::date
           AND NEW.partition_month = date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date THEN
          OLD.partition_month := NEW.partition_month;
          RETURN OLD;
        END IF;
      ELSIF TG_OP = 'DELETE' THEN
        RETURN OLD;
      ELSIF TG_OP = 'INSERT' AND NEW.chain_seq IS NOT NULL THEN
        RETURN NEW;
      END IF;
    END IF;
    END IF;
    IF TG_OP = 'INSERT' THEN
      IF NEW.partition_month <> date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date
         OR NEW.chain_seq IS NOT NULL OR NEW.chain_hash IS NOT NULL THEN
        RAISE EXCEPTION 'new audit evidence belongs to the current recording month and starts unlinked' USING ERRCODE='42501';
      END IF;
    END IF;
  END IF;
  IF TG_OP = 'UPDATE' AND ledger IN ('base_audit_mutations', 'base_audit_actions') THEN
    IF NEW.chain_seq IS NOT NULL AND NEW.chain_hash IS NOT NULL THEN
      IF OLD.chain_seq IS NULL AND base_audit_within('base_audit_chain_commit', TG_RELID) THEN
        OLD.chain_seq := NEW.chain_seq;
        OLD.chain_hash := NEW.chain_hash;
        RETURN OLD;
      END IF;
    END IF;
  END IF;
  IF TG_OP = 'UPDATE' AND ledger = 'base_audit_mutations' THEN
    IF base_audit_within('base_audit_erase_values', TG_RELID)
       AND (NEW.id, NEW.tenant_id, NEW.actor_type, NEW.actor_id, NEW.actor_role,
            NEW.impersonator_id, NEW.system_principal, NEW.ip_address, NEW.url, NEW.user_agent,
            NEW.auditable_type, NEW.auditable_id, NEW.subject_name, NEW.subject_id, NEW.source,
            NEW.event, NEW.trace_id, NEW.occurred_at, NEW.recorded_at,
            NEW.agent_self_report, NEW.client_identity, NEW.actor_tenant_id, NEW.agent_permission,
            NEW.agent_connection_id, NEW.partition_month, NEW.is_retained)
           IS NOT DISTINCT FROM
           (OLD.id, OLD.tenant_id, OLD.actor_type, OLD.actor_id, OLD.actor_role,
            OLD.impersonator_id, OLD.system_principal, OLD.ip_address, OLD.url, OLD.user_agent,
            OLD.auditable_type, OLD.auditable_id, OLD.subject_name, OLD.subject_id, OLD.source,
            OLD.event, OLD.trace_id, OLD.occurred_at, OLD.recorded_at,
            OLD.agent_self_report, OLD.client_identity, OLD.actor_tenant_id, OLD.agent_permission,
            OLD.agent_connection_id, OLD.partition_month, OLD.is_retained)
       AND (NEW.chain_seq, NEW.chain_hash) IS NOT DISTINCT FROM (OLD.chain_seq, OLD.chain_hash) THEN
      RETURN NEW;
    END IF;
  END IF;
  IF TG_OP = 'UPDATE' AND ledger = 'base_audit_actions' THEN
    IF OLD.erased_at IS NULL AND NEW.erased_at IS NOT NULL THEN
      IF base_audit_within('base_audit_erase_actions', TG_RELID) THEN
        OLD.ip_address := NULL;
        OLD.url := NULL;
        OLD.user_agent := NULL;
        OLD.payload := base_audit_erase_json(OLD.payload, ARRAY['*']);
        OLD.erased_at := NEW.erased_at;
        RETURN OLD;
      END IF;
    END IF;
  END IF;
  IF ledger = 'base_audit_chain_heads' THEN
    IF TG_OP = 'INSERT' THEN
      IF NEW.seq = 0 AND NEW.hash = ''::bytea AND base_audit_within('base_audit_chain_commit', TG_RELID) THEN
        RETURN NEW;
      END IF;
    ELSIF TG_OP = 'UPDATE' THEN
      IF (NEW.chain, NEW.tenant_id, NEW.born) IS NOT DISTINCT FROM (OLD.chain, OLD.tenant_id, OLD.born)
         AND NEW.seq > OLD.seq AND base_audit_within('base_audit_chain_commit', TG_RELID) THEN
        RETURN NEW;
      END IF;
    END IF;
    RAISE EXCEPTION 'audit chain heads move only as evidence commits' USING ERRCODE = '42501';
  END IF;
  IF ledger = 'base_audit_erasures' THEN
    IF TG_OP <> 'INSERT' OR NOT base_audit_within('base_audit_erase_values', TG_RELID) THEN
      RAISE EXCEPTION 'the audit erasure ledger is written only by base_audit_erase_values'
        USING ERRCODE = '42501';
    END IF;
  END IF;
  IF ledger = 'base_audit_action_erasures' THEN
    IF TG_OP <> 'INSERT' OR NOT base_audit_within('base_audit_erase_actions', TG_RELID) THEN
      RAISE EXCEPTION 'the action erasure ledger is written only by base_audit_erase_actions'
        USING ERRCODE = '42501';
    END IF;
  END IF;
  IF TG_OP <> 'INSERT' THEN
    RAISE EXCEPTION 'audit evidence is append-only' USING ERRCODE = '42501';
  END IF;
  NEW.recorded_at := clock_timestamp();
  IF ledger <> 'base_audit_capture_failures' THEN
    IF NEW.occurred_at IS NULL THEN
      NEW.occurred_at := date_trunc('second', NEW.recorded_at);
    END IF;
  END IF;
  RETURN NEW;
END;
$$;
