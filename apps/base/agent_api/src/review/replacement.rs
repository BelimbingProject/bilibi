//! A predecessor has one successor. Claim it before inserting a new card.
//! Under READ COMMITTED a racing UPDATE waits, then rechecks its predicate.
//! A separate SELECT can then see the winner's committed successor.
use crate::{invalid, Error, Result};
use bilibi_database::Error as Database;
use bilibi_tenancy::Scope;
use serde_json::Value;
use tokio_postgres::Transaction;

pub(super) async fn claim(
    tx: &Transaction<'_>,
    scope: &Scope,
    old: &str,
    new: &str,
    card: &Value,
    operations: &Value,
) -> Result<Option<String>> {
    let agent = scope.agent().ok_or(Error::Forbidden)?;
    let session = agent
        .browser_session_fingerprint()
        .ok_or(Error::Forbidden)?;
    let owner = (scope.tenant(), scope.user(), agent.connection());
    let changed = tx.execute(
        "UPDATE base_agent_api_reviews SET status='replaced',
            outcome=jsonb_build_object('reason','A newer review replaced this one.','replaced_by',$6::text),
            ended_at=clock_timestamp(),card='{}',original_operations='[]',committed_batches='[]'
         WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND browser_session_hash=$5
           AND erased_at IS NULL AND status IN ('open','refused')
           AND committed_batches='[]' AND record_refs='[]'",
        &[&old, &owner.0, &owner.1, &owner.2, &session, &new],
    ).await.map_err(Database::from)?;
    if changed == 1 {
        return Ok(None);
    }

    // Never hydrate a retry from old fields or expose the stored schema.
    // A started successor must reopen through the normal progress reader.
    let row = tx.query_opt(
        "SELECT s.id, s.status IN ('open','refused') AND s.committed_batches='[]'
            AND s.record_refs='[]' AND s.card->>'replaces'=p.id
            AND s.card->'linked'=$6 AND s.card->'workplace'=$7 AND s.original_operations=$8
         FROM base_agent_api_reviews p
         LEFT JOIN base_agent_api_reviews s ON p.status='replaced' AND s.id=p.outcome->>'replaced_by'
            AND s.tenant_id=p.tenant_id AND s.user_id=p.user_id AND s.connection_id=p.connection_id
            AND s.browser_session_hash=p.browser_session_hash AND s.erased_at IS NULL
         WHERE p.id=$1 AND p.tenant_id=$2 AND p.user_id=$3 AND p.connection_id=$4
           AND p.browser_session_hash=$5 AND p.erased_at IS NULL",
        &[&old, &owner.0, &owner.1, &owner.2, &session, &card["linked"], &card["workplace"], operations],
    ).await.map_err(Database::from)?
        .ok_or_else(|| invalid("replaces", "Check the review ID and the AI connection."))?;
    let successor: Option<String> = row.get(0);
    if row.get::<_, Option<bool>>(1) == Some(true) {
        return Ok(successor);
    }
    let origin = card["instance"]["origin"]
        .as_str()
        .ok_or(Error::Forbidden)?;
    let id = successor.as_deref().unwrap_or(old);
    Err(invalid(
        "replaces",
        format!(
            "Check the existing review at {origin}/ai/reviews/{id} before proposing more changes."
        ),
    ))
}
