//! Resolved-name search support for Data Mutations: bounded principal candidate
//! discovery and parameterized SQL search clauses that match what the page shows
//! while respecting withheld name fields.
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use std::time::SystemTime;
use tokio_postgres::{error::SqlState, types::ToSql, Client};

const READ_BOUNDS: &str = "SET LOCAL statement_timeout = '5s'";
const MAX_CANDIDATE_CEILING: i64 = 10_000;

/// Additional matches resolved above `base/audit` (principal directory,
/// `base/records`, roles, vocabulary and settings definitions) so Data Mutations
/// search finds the human names shown on screen, without `base/audit` depending
/// on Authz, Records or Core.
#[derive(Clone, Debug, Default)]
pub struct MutationSearchMatches {
    /// User IDs whose displayed name matches (actors, impersonators, or
    /// referenced users in role assignments and user settings).
    pub user_ids: Vec<i64>,
    /// AI Connect connection IDs whose displayed name matches.
    pub connection_ids: Vec<i64>,
    /// Live `(auditable_type, auditable_id)` records whose name matches.
    pub records: Vec<(String, String)>,
    /// Live role IDs (as decimal strings) whose name or code matches.
    pub role_ids: Vec<String>,
    /// Recorded `auditable_type` values whose human kind label matches.
    pub auditable_types: Vec<String>,
    /// Capability keys whose human phrase matches.
    pub capabilities: Vec<String>,
    /// Setting keys whose human label matches.
    pub setting_keys: Vec<String>,
    /// Record kinds whose `name`, `title`, or `label` field is withheld from
    /// this reader (never matched in SQL JSON search).
    pub withheld_name: Vec<String>,
    pub withheld_title: Vec<String>,
    pub withheld_label: Vec<String>,
}

/// Distinct positive principal IDs referenced by mutations in one tenant period,
/// bounded for `PrincipalDirectory::rank`.
#[derive(Clone, Debug, Default)]
pub struct MutationPrincipalCandidates {
    pub user_ids: Vec<i64>,
    pub connection_ids: Vec<i64>,
}

/// Lists distinct positive user and AI-connection IDs appearing as actors or
/// referenced principals on `base_audit_mutations` in `[since, until)` for
/// `scope.tenant()`, capped at `ceiling` each. Returns empty on timeout so the
/// caller can proceed without failing the screen.
pub async fn mutation_principal_candidates(
    client: &mut Client,
    scope: &Scope,
    since: SystemTime,
    until: SystemTime,
    ceiling: i64,
) -> Result<MutationPrincipalCandidates> {
    if !(1..=MAX_CANDIDATE_CEILING).contains(&ceiling) {
        return Err(Error::Invalid);
    }
    let tenant = scope.tenant();
    let tx = client.build_transaction().read_only(true).start().await?;
    tx.batch_execute(READ_BOUNDS).await?;
    let read = async {
        let user_rows = tx
            .query(
                "SELECT DISTINCT id FROM ( \
                   SELECT actor_id AS id FROM base_audit_mutations \
                    WHERE tenant_id=$1 AND occurred_at>=$2 AND occurred_at<$3 \
                      AND actor_type IN ('user','agent') AND actor_id > 0 \
                   UNION \
                   SELECT impersonator_id AS id FROM base_audit_mutations \
                    WHERE tenant_id=$1 AND occurred_at>=$2 AND occurred_at<$3 \
                      AND impersonator_id IS NOT NULL AND impersonator_id > 0 \
                   UNION \
                   SELECT auditable_id::bigint AS id FROM base_audit_mutations \
                    WHERE tenant_id=$1 AND occurred_at>=$2 AND occurred_at<$3 \
                      AND auditable_type IN ('user','authz.principal_capability') \
                      AND auditable_id ~ '^[1-9][0-9]{0,17}$' \
                   UNION \
                   SELECT coalesce( \
                     CASE WHEN new_values->>'user_id' ~ '^[1-9][0-9]{0,17}$' THEN (new_values->>'user_id')::bigint END, \
                     CASE WHEN old_values->>'user_id' ~ '^[1-9][0-9]{0,17}$' THEN (old_values->>'user_id')::bigint END, \
                     CASE WHEN new_values->>'user' ~ '^[1-9][0-9]{0,17}$' THEN (new_values->>'user')::bigint END, \
                     CASE WHEN old_values->>'user' ~ '^[1-9][0-9]{0,17}$' THEN (old_values->>'user')::bigint END \
                   ) AS id FROM base_audit_mutations \
                    WHERE tenant_id=$1 AND occurred_at>=$2 AND occurred_at<$3 \
                      AND auditable_type IN ('authz.principal_role','authz.identity_role') \
                   UNION \
                   SELECT coalesce( \
                     CASE WHEN new_values->>'scope'='user' AND new_values->>'scope_id' ~ '^[1-9][0-9]{0,17}$' THEN (new_values->>'scope_id')::bigint END, \
                     CASE WHEN old_values->>'scope'='user' AND old_values->>'scope_id' ~ '^[1-9][0-9]{0,17}$' THEN (old_values->>'scope_id')::bigint END \
                   ) AS id FROM base_audit_mutations \
                    WHERE tenant_id=$1 AND occurred_at>=$2 AND occurred_at<$3 \
                      AND auditable_type = 'base/settings' \
                 ) u WHERE id IS NOT NULL ORDER BY id LIMIT $4",
                &[&tenant, &since, &until, &ceiling],
            )
            .await?;
        let conn_rows = tx
            .query(
                "SELECT DISTINCT agent_connection_id FROM base_audit_mutations \
                 WHERE tenant_id=$1 AND occurred_at>=$2 AND occurred_at<$3 \
                   AND agent_connection_id IS NOT NULL AND agent_connection_id > 0 \
                 ORDER BY agent_connection_id LIMIT $4",
                &[&tenant, &since, &until, &ceiling],
            )
            .await?;
        Ok::<_, tokio_postgres::Error>((
            user_rows
                .into_iter()
                .map(|row| row.get::<_, i64>(0))
                .collect(),
            conn_rows
                .into_iter()
                .map(|row| row.get::<_, i64>(0))
                .collect(),
        ))
    }
    .await;
    match read {
        Ok((user_ids, connection_ids)) => {
            tx.commit().await?;
            Ok(MutationPrincipalCandidates {
                user_ids,
                connection_ids,
            })
        }
        Err(error) if error.code() == Some(&SqlState::QUERY_CANCELED) => {
            tx.rollback().await?;
            Ok(MutationPrincipalCandidates::default())
        }
        Err(error) => Err(error.into()),
    }
}

/// Owned parameter buffers for a mutation search clause so `list_mutations`
/// can bind every slice by reference without extra allocations per statement.
pub(crate) struct PreparedSearch<'a> {
    pattern: String,
    review_label: String,
    skip_label: String,
    full_label: String,
    matches: &'a MutationSearchMatches,
    user_id_texts: Vec<String>,
    record_kinds: Vec<String>,
    record_ids: Vec<String>,
    company_ids: Vec<String>,
}

impl<'a> PreparedSearch<'a> {
    pub(crate) fn new(pattern: String, matches: &'a MutationSearchMatches) -> Self {
        let user_id_texts = matches.user_ids.iter().map(i64::to_string).collect();
        let mut record_kinds = Vec::with_capacity(matches.records.len());
        let mut record_ids = Vec::with_capacity(matches.records.len());
        let mut company_ids = Vec::new();
        for (kind, id) in &matches.records {
            record_kinds.push(kind.clone());
            record_ids.push(id.clone());
            if kind == "company" {
                company_ids.push(id.clone());
            }
        }
        Self {
            pattern,
            review_label: format!(
                "AI Connect · {}",
                bilibi_tenancy::AgentPermission::Review.saved_label()
            ),
            skip_label: format!(
                "AI Connect · {}",
                bilibi_tenancy::AgentPermission::SkipReview.label()
            ),
            full_label: format!(
                "AI Connect · {}",
                bilibi_tenancy::AgentPermission::Full.label()
            ),
            matches,
            user_id_texts,
            record_kinds,
            record_ids,
            company_ids,
        }
    }

    /// Appends the parameterized search predicate to `filters` and `params`.
    pub(crate) fn push_filter(
        &'a self,
        filters: &mut Vec<String>,
        params: &mut Vec<&'a (dyn ToSql + Sync)>,
    ) {
        params.push(&self.pattern);
        let n = params.len();
        params.push(&self.review_label);
        let review = params.len();
        params.push(&self.skip_label);
        let skip = params.len();
        params.push(&self.full_label);
        let full = params.len();
        let mut terms = vec![format!(
            "m.auditable_type ILIKE ${n} OR m.event ILIKE ${n} \
             OR coalesce(m.subject_name,'') ILIKE ${n} OR coalesce(m.subject_identifier,'') ILIKE ${n} \
             OR m.auditable_id ILIKE ${n} OR coalesce(m.subject_id,'') ILIKE ${n} \
             OR coalesce(m.trace_id,'') ILIKE ${n} OR coalesce(m.agent_self_report,'') ILIKE ${n} \
             OR coalesce(m.client_identity,'') ILIKE ${n} OR coalesce(m.agent_permission,'') ILIKE ${n} \
             OR (m.agent_permission='review' AND ${review}::text ILIKE ${n}) \
             OR (m.agent_permission='skip_review' AND ${skip}::text ILIKE ${n}) \
             OR (m.agent_permission='full' AND ${full}::text ILIKE ${n}) \
             OR coalesce(m.actor_role,'') ILIKE ${n} OR m.actor_type ILIKE ${n} \
             OR coalesce(m.system_principal,'') ILIKE ${n} \
             OR replace(replace(replace(coalesce(m.system_principal,''),'-',' '),'_',' '),'.',' ') ILIKE ${n} \
             OR coalesce(m.new_values->>'role_name','') ILIKE ${n} OR coalesce(m.old_values->>'role_name','') ILIKE ${n} \
             OR coalesce(m.new_values->>'principal','') ILIKE ${n} OR coalesce(m.old_values->>'principal','') ILIKE ${n} \
             OR replace(replace(replace(coalesce(m.new_values->>'principal',m.old_values->>'principal',''),'-',' '),'_',' '),'.',' ') ILIKE ${n} \
             OR coalesce(m.new_values->>'capability','') ILIKE ${n} OR coalesce(m.old_values->>'capability','') ILIKE ${n} \
             OR coalesce(m.new_values->>'key','') ILIKE ${n} OR coalesce(m.old_values->>'key','') ILIKE ${n}"
        )];
        for (field, withheld) in [
            ("name", &self.matches.withheld_name),
            ("title", &self.matches.withheld_title),
            ("label", &self.matches.withheld_label),
        ] {
            if withheld.is_empty() {
                terms.push(format!(
                    "coalesce(m.new_values->>'{field}','') ILIKE ${n} OR coalesce(m.old_values->>'{field}','') ILIKE ${n}"
                ));
            } else {
                params.push(withheld);
                let w = params.len();
                terms.push(format!(
                    "(NOT (m.auditable_type = ANY(${w}::text[])) AND (coalesce(m.new_values->>'{field}','') ILIKE ${n} OR coalesce(m.old_values->>'{field}','') ILIKE ${n}))"
                ));
            }
        }
        if !self.matches.user_ids.is_empty() {
            params.push(&self.matches.user_ids);
            let u = params.len();
            params.push(&self.user_id_texts);
            let ut = params.len();
            terms.push(format!(
                "(m.actor_type IN ('user','agent') AND m.actor_id = ANY(${u}::bigint[])) \
                 OR m.impersonator_id = ANY(${u}::bigint[]) \
                 OR (m.auditable_type IN ('user','authz.principal_capability') AND m.auditable_id = ANY(${ut}::text[])) \
                 OR (m.auditable_type IN ('authz.principal_role','authz.identity_role') AND ( \
                      m.new_values->>'user_id' = ANY(${ut}::text[]) OR m.old_values->>'user_id' = ANY(${ut}::text[]) \
                   OR m.new_values->>'user' = ANY(${ut}::text[]) OR m.old_values->>'user' = ANY(${ut}::text[]))) \
                 OR (m.auditable_type = 'base/settings' AND ( \
                      (m.new_values->>'scope'='user' AND m.new_values->>'scope_id' = ANY(${ut}::text[])) \
                   OR (m.old_values->>'scope'='user' AND m.old_values->>'scope_id' = ANY(${ut}::text[]))))"
            ));
        }
        if !self.matches.connection_ids.is_empty() {
            params.push(&self.matches.connection_ids);
            let c = params.len();
            terms.push(format!("m.agent_connection_id = ANY(${c}::bigint[])"));
        }
        if !self.record_kinds.is_empty() {
            params.push(&self.record_kinds);
            let rk = params.len();
            params.push(&self.record_ids);
            let ri = params.len();
            terms.push(format!(
                "EXISTS (SELECT 1 FROM unnest(${rk}::text[], ${ri}::text[]) AS r(kind, id) WHERE m.auditable_type = r.kind AND m.auditable_id = r.id)"
            ));
        }
        if !self.company_ids.is_empty() {
            params.push(&self.company_ids);
            let co = params.len();
            terms.push(format!(
                "(m.auditable_type = 'base/settings' AND ( \
                   (m.new_values->>'scope'='company' AND m.new_values->>'scope_id' = ANY(${co}::text[])) \
                OR (m.old_values->>'scope'='company' AND m.old_values->>'scope_id' = ANY(${co}::text[]))))"
            ));
        }
        if !self.matches.role_ids.is_empty() {
            params.push(&self.matches.role_ids);
            let rids = params.len();
            terms.push(format!(
                "(m.auditable_type IN ('authz.role','authz.principal_role','authz.role_capability','authz.field_restriction','authz.identity_role') AND m.auditable_id = ANY(${rids}::text[]))"
            ));
        }
        if !self.matches.auditable_types.is_empty() {
            params.push(&self.matches.auditable_types);
            let at = params.len();
            terms.push(format!("m.auditable_type = ANY(${at}::text[])"));
        }
        if !self.matches.capabilities.is_empty() {
            params.push(&self.matches.capabilities);
            let caps = params.len();
            terms.push(format!(
                "(m.auditable_type IN ('authz.role_capability','authz.system_principal','authz.principal_capability') AND ( \
                   m.new_values->>'capability' = ANY(${caps}::text[]) OR m.old_values->>'capability' = ANY(${caps}::text[])))"
            ));
        }
        if !self.matches.setting_keys.is_empty() {
            params.push(&self.matches.setting_keys);
            let sk = params.len();
            terms.push(format!(
                "(m.auditable_type = 'base/settings' AND ( \
                   m.new_values->>'key' = ANY(${sk}::text[]) OR m.old_values->>'key' = ANY(${sk}::text[])))"
            ));
        }
        filters.push(format!("({})", terms.join(" OR ")));
    }
}
