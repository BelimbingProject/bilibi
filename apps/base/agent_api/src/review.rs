//! Shared MCP Apps review editor. This is a caller
//! of operation contracts, never a write handler or a consent authority.
use crate::{
    mcp::Session, plans::Plans, App, AppSource, DoorError, Error, MissingCapability, Registry,
    Result, APPS,
};
use bilibi_database::Db;
use bilibi_module_registry::{Contribution, Provenance};
use serde_json::{json, Value};
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::broadcast;

const MAX_REVIEW_ENTRIES: usize = 1_000;

const DIGEST_ENTRIES: usize = 20;
const DIGEST_FIELDS: usize = 4;

fn digest_line(index: usize, key: Option<&str>, input: &Value) -> String {
    let fields: Vec<String> = input.as_object().map_or_else(Vec::new, |object| {
        object
            .iter()
            .filter_map(|(name, value)| {
                let text = match value {
                    Value::String(text) if !text.is_empty() => text.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    Value::Object(_) => crate::plan_references::created_in(value)
                        .map(|step| format!("new in step {step}"))?,
                    _ => return None,
                };
                Some(format!(
                    "{name}: {}",
                    text.chars().take(40).collect::<String>()
                ))
            })
            .take(DIGEST_FIELDS)
            .collect()
    });
    let key = key.map(|key| format!("{key} ")).unwrap_or_default();
    format!("{index}. {key}{}", fields.join(", "))
}

/// Text for hosts that cannot draw the card: the transport is stateless, so
/// every host gets the same digest, the link and the status instruction.
pub(crate) fn text_summary(value: &Value) -> String {
    let linked = value.get("operations").and_then(Value::as_array);
    let entries = value.get("entries").and_then(Value::as_array);
    let lines: Vec<String> = match (linked, entries) {
        (Some(steps), _) => steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                digest_line(
                    index + 1,
                    step.get("key").and_then(Value::as_str),
                    &step["input"],
                )
            })
            .collect(),
        (None, Some(entries)) => {
            let key = value.get("key").and_then(Value::as_str);
            entries
                .iter()
                .enumerate()
                .map(|(index, input)| digest_line(index + 1, key, input))
                .collect()
        }
        (None, None) => Vec::new(),
    };
    let count = lines.len();
    let title = value
        .pointer("/operation/title")
        .and_then(Value::as_str)
        .unwrap_or("Review entries");
    let url = value
        .get("review_url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = value
        .get("review_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut text = format!(
        "{title}: {count} {}.\n",
        if count == 1 { "entry" } else { "entries" }
    );
    for line in lines.iter().take(DIGEST_ENTRIES) {
        text.push_str(line);
        text.push('\n');
    }
    if count > DIGEST_ENTRIES {
        text.push_str(&format!("and {} more\n", count - DIGEST_ENTRIES));
    }
    let contains_company = value["key"] == "core.company.create"
        || linked.is_some_and(|steps| {
            steps
                .iter()
                .any(|step| step["key"] == "core.company.create")
        });
    if contains_company {
        text.push_str(&format!("Approve the unchanged Company review inline, or open {url} in Bilibi to edit and approve it. Then call review_status with review_id {id}."));
    } else {
        text.push_str(&format!("If an inline card is shown, edit and approve there; otherwise open {url} in the browser where you are signed in to Bilibi. Then call review_status with review_id {id}."));
    }
    text
}

/// Durable hand-off between an MCP review opener, the same card in a browser,
/// and the agent waiting for its outcome. The browser session fingerprint is
/// the SHA-256 of the stored session ID's text, as sealed by Tenancy on the
/// agent facet. No session credential enters a URL or card payload.
pub struct Reviews {
    pub(crate) changed: broadcast::Sender<String>,
    /// Wakes a live page that shows this person's open review cards.
    pages: broadcast::Sender<bilibi_ui::page::Change>,
}

#[derive(Clone)]
pub struct BrowserReview {
    pub id: String,
    pub connection: i64,
    pub tenant: i64,
    pub user: i64,
    card: Value,
    record_refs: Value,
    pub status: String,
    /// True only when Bilibi cancelled this review because the tenant AI Connect switch turned off.
    pub cancelled_by_tenant_switch: bool,
    /// True only when an upgrade cancelled this review.
    pub cancelled_by_upgrade: bool,
    pub agent_self_report: Option<String>,
    pub client_identity: Option<String>,
}

impl BrowserReview {
    pub async fn card(
        &self,
        db: &mut Db,
        plans: &Plans,
        scope: &bilibi_tenancy::Scope,
    ) -> Result<Value> {
        if (self.tenant, self.user, Some(self.connection))
            != (
                scope.tenant(),
                scope.user(),
                scope.agent().map(|agent| agent.connection()),
            )
        {
            return Err(Error::Forbidden);
        }
        let mut card = self.card.clone();
        let workplace = card.get("workplace").cloned();
        if let Some(batches) = card
            .get_mut("committed_batches")
            .and_then(Value::as_array_mut)
        {
            let mut refs = self.record_refs.as_array().cloned().unwrap_or_default();
            let known: std::collections::BTreeSet<_> = refs
                .iter()
                .filter_map(|reference| reference["step"].as_u64())
                .collect();
            for batch in batches.iter() {
                if let (Some(rows), Some(results)) =
                    (batch["rows"].as_array(), batch["results"].as_array())
                {
                    for (row, result) in rows.iter().zip(results) {
                        if row.as_u64().is_some_and(|step| !known.contains(&step)) {
                            if let (Some(workplace), Some(path)) = (
                                &workplace,
                                result["path"]
                                    .as_str()
                                    .filter(|path| path.len() <= 512 && !path.contains(['?', '#'])),
                            ) {
                                refs.push(json!({"step":row,"path":path,"workplace":workplace}));
                            }
                        }
                    }
                }
            }
            let results = visible_results(db, plans, scope, &Value::Array(refs)).await?;
            for batch in batches {
                batch["results"] = json!(ordered_results(&batch["rows"], &results));
            }
        }
        Ok(card)
    }

    pub fn pending(&self) -> bool {
        matches!(self.status.as_str(), "open" | "refused")
    }
}

impl Reviews {
    pub fn new() -> Self {
        Self {
            changed: broadcast::channel(128).0,
            pages: broadcast::channel(64).0,
        }
    }

    fn wake_page(&self, tenant: i64, user: i64) {
        let _ = self.pages.send(bilibi_ui::page::Change {
            tenant,
            user: Some(user),
        });
    }

    /// The chat page subscribes so a new review card appears without waiting
    /// for the live refresh.
    pub fn watch_pages(&self) -> bilibi_ui::page::Subscription {
        bilibi_ui::page::Subscription {
            receiver: self.pages.subscribe(),
        }
    }

    /// Open and refused reviews for the signed-in person, newest first.
    /// Empty while viewing as someone else. Titles are the card's own words.
    pub async fn open_for(
        &self,
        db: &Db,
        scope: &bilibi_tenancy::Scope,
    ) -> Result<Vec<(String, String)>> {
        if scope.impersonator().is_some() {
            return Ok(Vec::new());
        }
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let rows = client
            .query(
                "SELECT id,COALESCE(card#>>'{operation,title}','AI changes') FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND status IN ('open','refused') ORDER BY created_at DESC LIMIT 5",
                &[&scope.tenant(), &scope.user()],
            )
            .await
            .map_err(bilibi_database::Error::from)?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }

    /// Store a new review and, in the same transaction, end the pending
    /// review it `replaces` (same account and AI connection), so only the
    /// newer one stays actionable. A replaced review that already ended, or
    /// belongs to someone else, is left alone.
    async fn create(
        &self,
        db: &mut Db,
        scope: &bilibi_tenancy::Scope,
        id: &str,
        card: &Value,
        operations: &Value,
        replaces: Option<&str>,
    ) -> Result<()> {
        let agent = scope.agent().ok_or(Error::Forbidden)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(Error::Forbidden)?;
        let report = agent.self_report().map(|value| value.as_str());
        let client_identity = agent.client_identity().map(|value| value.as_str());
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let tx = client
            .transaction()
            .await
            .map_err(bilibi_database::Error::from)?;
        tx.execute(
            "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,agent_self_report,client_identity) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            &[&id, &scope.tenant(), &scope.user(), &agent.connection(), &session, card, operations, &report, &client_identity],
        ).await.map_err(bilibi_database::Error::from)?;
        let replaced = match replaces {
            Some(old) => {
                let existing = tx.query_opt(
                    "SELECT status,jsonb_array_length(committed_batches),jsonb_array_length(record_refs) FROM base_agent_api_reviews WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND id<>$5 FOR UPDATE",
                    &[&old, &scope.tenant(), &scope.user(), &agent.connection(), &id],
                ).await.map_err(bilibi_database::Error::from)?;
                if let Some(row) = existing {
                    let old_status: String = row.get(0);
                    let batches: i32 = row.get(1);
                    let refs: i32 = row.get(2);
                    if batches > 0
                        || refs > 0
                        || matches!(
                            old_status.as_str(),
                            "saved" | "edited_and_saved" | "uncertain"
                        )
                    {
                        return Err(crate::invalid(
                            "replaces",
                            "The earlier review already saved entries and cannot be replaced. Check review_status.",
                        ));
                    }
                    if matches!(old_status.as_str(), "open" | "refused") {
                        tx.execute(
                            "UPDATE base_agent_api_reviews SET status='replaced',outcome=jsonb_build_object('reason','A newer review replaced this one.','replaced_by',$5::text),ended_at=clock_timestamp(),card='{}'::jsonb,original_operations='[]'::jsonb,committed_batches='[]'::jsonb WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND id<>$5 AND status IN ('open','refused')",
                            &[&old, &scope.tenant(), &scope.user(), &agent.connection(), &id],
                        ).await.map_err(bilibi_database::Error::from)? == 1
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            None => false,
        };
        tx.commit().await.map_err(bilibi_database::Error::from)?;
        self.wake_page(scope.tenant(), scope.user());
        if let (true, Some(old)) = (replaced, replaces) {
            let _ = self.changed.send(old.to_owned());
        }
        Ok(())
    }

    /// Open the owning account's review. A connection may also open a review
    /// from its working tenant in the exact browser session that holds it.
    /// The browser page re-proves that connection before serving card data.
    pub async fn browser(
        &self,
        db: &Db,
        scope: &bilibi_tenancy::Scope,
        id: &str,
    ) -> Result<BrowserReview> {
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden);
        }
        let session = scope
            .browser_session_fingerprint()
            .ok_or(Error::Forbidden)?;
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let row = client.query_opt(
            "SELECT connection_id,tenant_id,user_id,card,status,agent_self_report,client_identity,committed_batches,COALESCE(outcome->>'cancelled_by' = 'tenant_ai_switch', false),COALESCE(outcome->>'cancelled_by' = 'upgrade', false),record_refs FROM base_agent_api_reviews WHERE id=$1 AND ((tenant_id=$2 AND user_id=$3) OR browser_session_hash=sha256(convert_to(encode($4,'hex'),'UTF8')))",
            &[&id, &scope.tenant(), &scope.user(), &session],
        ).await.map_err(bilibi_database::Error::from)?.ok_or(Error::Forbidden)?;
        let mut card: Value = row.get(3);
        let committed_batches: Value = row.get(7);
        if committed_batches
            .as_array()
            .is_some_and(|items| !items.is_empty())
        {
            card["committed_batches"] = committed_batches;
        }
        Ok(BrowserReview {
            id: id.to_owned(),
            connection: row.get(0),
            tenant: row.get(1),
            user: row.get(2),
            card,
            record_refs: row.get(10),
            status: row.get(4),
            cancelled_by_tenant_switch: row.get(8),
            cancelled_by_upgrade: row.get(9),
            agent_self_report: row.get(5),
            client_identity: row.get(6),
        })
    }

    pub async fn finish_agent(
        &self,
        db: &mut Db,
        scope: &bilibi_tenancy::Scope,
        id: &str,
        status: &str,
        outcome: Value,
    ) -> Result<String> {
        let agent = scope.agent().ok_or(Error::Forbidden)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(Error::Forbidden)?;
        self.finish(db, scope, id, agent.connection(), session, status, outcome)
            .await
    }

    async fn finish(
        &self,
        db: &mut Db,
        scope: &bilibi_tenancy::Scope,
        id: &str,
        connection: i64,
        session: &[u8],
        status: &str,
        mut outcome: Value,
    ) -> Result<String> {
        if !matches!(
            status,
            "saved" | "edited_and_saved" | "cancelled" | "refused" | "uncertain"
        ) || !outcome.is_object()
        {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "status".into(),
                vec!["must be a terminal review outcome".into()],
            )])));
        }
        // System cancellation markers are written only by Bilibi, never accepted from callers.
        if let Some(map) = outcome.as_object_mut() {
            map.remove("cancelled_by");
            if status == "cancelled" {
                map.remove("results");
                map.remove("links");
            }
        }
        let terminal = status != "refused";
        let saved = matches!(status, "saved" | "edited_and_saved");
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let tx = client
            .transaction()
            .await
            .map_err(bilibi_database::Error::from)?;
        let existing = tx
            .query_opt(
                "SELECT status,committed_batches FROM base_agent_api_reviews WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND browser_session_hash=$5 AND (status IN ('open','refused') OR ($6 AND status IN ('saved','edited_and_saved'))) FOR UPDATE",
                &[&id, &scope.tenant(), &scope.user(), &connection, &session, &saved],
            )
            .await
            .map_err(bilibi_database::Error::from)?
            .ok_or(Error::Forbidden)?;
        let existing_status: String = existing.get(0);
        if matches!(existing_status.as_str(), "saved" | "edited_and_saved") {
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
            return Ok(existing_status);
        }
        let committed_batches: Value = existing.get(1);
        if saved
            || (status == "cancelled"
                && committed_batches
                    .as_array()
                    .is_some_and(|batches| !batches.is_empty()))
        {
            crate::review_batches::save_outcome_rows(&mut outcome, committed_batches, saved)?;
        } else {
            crate::review_batches::normalize_outcome_rows(&mut outcome, &committed_batches);
        }
        let row = tx
            .query_one(
                "UPDATE base_agent_api_reviews SET status=CASE WHEN $6 IN ('saved','edited_and_saved') THEN CASE WHEN original_operations=($7::jsonb)->'final_operations' THEN 'saved' ELSE 'edited_and_saved' END ELSE $6 END,outcome=$7,ended_at=CASE WHEN $8 THEN clock_timestamp() END,card=CASE WHEN $8 THEN '{}'::jsonb ELSE card END,original_operations=CASE WHEN $8 THEN '[]'::jsonb ELSE original_operations END,committed_batches=CASE WHEN $8 THEN '[]'::jsonb ELSE committed_batches END WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND browser_session_hash=$5 AND status IN ('open','refused') RETURNING status",
                &[&id, &scope.tenant(), &scope.user(), &connection, &session, &status, &outcome, &terminal],
            )
            .await
            .map_err(bilibi_database::Error::from)?;
        tx.commit().await.map_err(bilibi_database::Error::from)?;
        let _ = self.changed.send(id.to_owned());
        self.wake_page(scope.tenant(), scope.user());
        Ok(row.get(0))
    }

    /// End reviews when the connection switch moves away from the session
    /// that created them, whichever membership the connection worked in when
    /// it made them. `session` is the stored session id
    /// (`bilibi_session::session_id`, the token's SHA-256 in hex). `before`
    /// bounds the cancellation to reviews created earlier, so a review opened
    /// after a detached cancellation was scheduled is never ended by it.
    pub async fn cancel_connection_session(
        &self,
        db: &Db,
        connection: i64,
        session: &str,
        before: Option<std::time::SystemTime>,
        reason: &str,
    ) -> Result<()> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let rows = client.query(
            "UPDATE base_agent_api_reviews SET status='cancelled',outcome=jsonb_build_object('reason',$3::text),ended_at=clock_timestamp(),card='{}'::jsonb,original_operations='[]'::jsonb,committed_batches='[]'::jsonb WHERE connection_id=$1 AND browser_session_hash=sha256(convert_to($2,'UTF8')) AND ($4::timestamptz IS NULL OR created_at<$4) AND status IN ('open','refused') RETURNING id",
            &[&connection, &session, &reason, &before],
        ).await.map_err(bilibi_database::Error::from)?;
        for row in rows {
            let _ = self.changed.send(row.get(0));
        }
        Ok(())
    }

    /// Cancels every open or refused review in `tenant` inside the caller's
    /// transaction, returning the cancelled review IDs to broadcast after commit.
    pub async fn cancel_tenant_in(
        &self,
        sql: &(impl tokio_postgres::GenericClient + Sync),
        tenant: i64,
        reason: &str,
    ) -> Result<Vec<String>> {
        let rows = sql
            .query(
                "UPDATE base_agent_api_reviews SET status='cancelled',outcome=jsonb_build_object('reason',$2::text,'cancelled_by','tenant_ai_switch'),ended_at=clock_timestamp(),card='{}'::jsonb,original_operations='[]'::jsonb,committed_batches='[]'::jsonb WHERE tenant_id=$1 AND status IN ('open','refused') RETURNING id",
                &[&tenant, &reason],
            )
            .await
            .map_err(bilibi_database::Error::from)?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }

    /// Wakes `review_status` waiters after review changes have committed.
    pub fn notify(&self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            let _ = self.changed.send(id);
        }
    }

    pub async fn status(
        &self,
        db: &mut Db,
        plans: &Plans,
        scope: &bilibi_tenancy::Scope,
        id: &str,
        wait_seconds: u64,
    ) -> Result<Value> {
        let agent = scope.agent().ok_or(Error::Forbidden)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(Error::Forbidden)?;
        async fn read(
            db: &mut Db,
            plans: &Plans,
            scope: &bilibi_tenancy::Scope,
            id: &str,
            connection: i64,
            session: &[u8],
        ) -> Result<Value> {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let row = client.query_opt(
                "SELECT status,outcome,browser_session_hash=$5,record_refs,erased_at IS NULL FROM base_agent_api_reviews WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4",
                &[&id, &scope.tenant(), &scope.user(), &connection, &session],
            ).await.map_err(bilibi_database::Error::from)?.ok_or(Error::NotFound)?;
            if !row.get::<_, bool>(2) {
                return Err(Error::Forbidden);
            }
            let status: String = row.get(0);
            let mut outcome: Value = row.get::<_, Option<Value>>(1).unwrap_or(Value::Null);
            let mut links = Vec::new();
            let saved = matches!(status.as_str(), "saved" | "edited_and_saved");
            if let Some(obj) = outcome.as_object_mut() {
                obj.remove("links");
                obj.remove("results");
            }
            if outcome["final_rows"].is_array() && row.get::<_, bool>(4) {
                let refs: Value = row.get(3);
                let results = visible_results(db, plans, scope, &refs).await?;
                outcome["results"] = json!(ordered_results(&outcome["final_rows"], &results));
                links = outcome_links(&outcome);
            }
            if let Some(obj) = outcome.as_object_mut() {
                obj.remove("final_operations");
            }
            let mut answer = json!({"review_id": id, "status": status, "outcome": outcome});
            if saved {
                answer["next"] = json!(crate::result_page::next_instruction(&links));
            }
            if !links.is_empty() {
                answer["links"] = json!(links);
            }
            Ok::<Value, Error>(answer)
        }
        let mut receiver = self.changed.subscribe();
        let first = read(db, plans, scope, id, agent.connection(), session).await?;
        if !matches!(first["status"].as_str(), Some("open" | "refused")) || wait_seconds == 0 {
            return Ok(first);
        }
        db.release();
        let wait = Duration::from_secs(wait_seconds.min(25));
        let _ = tokio::time::timeout(wait, async {
            loop {
                if receiver.recv().await.ok().as_deref() == Some(id) {
                    break;
                }
            }
        })
        .await;
        read(db, plans, scope, id, agent.connection(), session).await
    }
}

impl Default for Reviews {
    fn default() -> Self {
        Self::new()
    }
}

fn ordered_results(rows: &Value, results: &BTreeMap<u64, Value>) -> Vec<Value> {
    rows.as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            row.as_u64()
                .and_then(|step| results.get(&step))
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect()
}

async fn visible_results(
    db: &mut Db,
    plans: &Plans,
    scope: &bilibi_tenancy::Scope,
    refs: &Value,
) -> Result<BTreeMap<u64, Value>> {
    use crate::plan_work_company::Workplace;
    let mut grouped = BTreeMap::<Workplace, Vec<Value>>::new();
    for reference in refs.as_array().into_iter().flatten() {
        let workplace = match reference.get("workplace") {
            Some(value) => match Workplace::load(Some(value.clone())) {
                Ok(workplace) => workplace,
                Err(_) => continue,
            },
            None => Workplace {
                tenant: scope.tenant(),
                company: None,
            },
        };
        grouped
            .entry(workplace)
            .or_default()
            .push(reference.clone());
    }
    let mut results = BTreeMap::new();
    if grouped.is_empty() {
        return Ok(results);
    }
    let origin = plans.instance(db).await?.origin;
    let client = db
        .get_mut_to_read()
        .await
        .map_err(bilibi_database::Error::from)?;
    let tx = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(bilibi_database::Error::from)?;
    for (workplace, refs) in grouped {
        let Some(proved) = plans.receipt_scope(&tx, scope, workplace).await? else {
            continue;
        };
        results.extend(resolve_receipt_results(&tx, plans, &proved, &origin, &refs).await?);
    }
    tx.commit().await.map_err(bilibi_database::Error::from)?;
    Ok(results)
}

pub(crate) async fn resolve_receipt_results(
    tx: &tokio_postgres::Transaction<'_>,
    plans: &Plans,
    scope: &bilibi_tenancy::Scope,
    origin: &str,
    refs: &[Value],
) -> Result<BTreeMap<u64, Value>> {
    let mut results = BTreeMap::new();
    for chunk in refs.chunks(100) {
        let requests: Vec<_> = chunk
            .iter()
            .filter_map(|reference| {
                let step = reference["step"].as_u64()?;
                let target = if let Some(path) = reference["path"].as_str() {
                    json!({"path": path})
                } else {
                    let kind = reference["kind"].as_str()?;
                    let id = match &reference["id"] {
                        Value::Number(id) => id.to_string(),
                        Value::String(id) => id.clone(),
                        _ => return None,
                    };
                    json!({"kind":kind,"id":id})
                };
                Some((step, target))
            })
            .collect();
        if requests.is_empty() {
            continue;
        }
        let input =
            json!({"references": requests.iter().map(|(_, target)| target).collect::<Vec<_>>()});
        let resolved = match plans
            .registry
            .call_in(tx, scope, "base.records.resolve", &input)
            .await
        {
            Ok(resolved) => resolved,
            Err(
                Error::Forbidden
                | Error::UnknownOperation
                | Error::Backend(bilibi_database::Error::Forbidden),
            ) => continue,
            Err(error) => return Err(error),
        };
        let Some(visible) = resolved["result"]["references"].as_array() else {
            continue;
        };
        for ((step, _), record) in requests.iter().zip(visible) {
            if !record["label"].is_string() {
                continue;
            }
            let mut result = json!({"index":step,"kind":record["kind"],"id":record["id"]});
            if let Some(path) = record["path"].as_str() {
                result["path"] = json!(path);
                result["url"] = json!(format!("{}{path}", origin.trim_end_matches('/')));
            }
            results.insert(*step, result);
        }
    }
    Ok(results)
}

pub(crate) fn outcome_links(outcome: &Value) -> Vec<Value> {
    let Some(results) = outcome["results"].as_array() else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    results
        .iter()
        .filter(|result| result["url"].as_str().is_some_and(|url| seen.insert(url)))
        .map(|result| json!({"path": result["path"], "url": result["url"]}))
        .collect()
}

pub(crate) fn valid_review_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn redact_review(registry: &Registry, card: &mut Value, operations: &mut Value) {
    let descriptions = card["descriptions"].clone();
    let default_description = card["operation"].clone();
    let default_key = card["key"].as_str().map(str::to_owned);
    let keys: Vec<Option<String>> = operations
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|op| op["key"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let scrub_owner = |key: Option<&str>, input: &mut Value| {
        if let Some(crate::Handler::SafeWrite(owner)) = key
            .and_then(|key| registry.operations.get(key))
            .map(|registered| &registered.definition.handler)
        {
            owner.scrub_input(input);
        }
    };
    if let Some(items) = operations.as_array_mut() {
        for (index, operation) in items.iter_mut().enumerate() {
            let description = descriptions.get(index).unwrap_or(&default_description);
            let key = keys
                .get(index)
                .and_then(Option::as_deref)
                .or(default_key.as_deref());
            crate::schema::scrub_write_only(&description["input"], &mut operation["input"]);
            scrub_owner(key, &mut operation["input"]);
        }
    }
    if let Some(entries) = card["entries"].as_array_mut() {
        for (index, entry) in entries.iter_mut().enumerate() {
            let description = descriptions.get(index).unwrap_or(&default_description);
            let key = keys
                .get(index)
                .and_then(Option::as_deref)
                .or(default_key.as_deref());
            crate::schema::scrub_write_only(&description["input"], entry);
            scrub_owner(key, entry);
        }
    }
    if let Some(items) = card["operations"].as_array_mut() {
        for (index, operation) in items.iter_mut().enumerate() {
            let description = descriptions.get(index).unwrap_or(&default_description);
            let key = keys
                .get(index)
                .and_then(Option::as_deref)
                .or(default_key.as_deref());
            crate::schema::scrub_write_only(&description["input"], &mut operation["input"]);
            scrub_owner(key, &mut operation["input"]);
        }
    }
}

pub(crate) fn input_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "key":{"type":"string","maxLength":255,"description":"Discovered reviewed write key for entries. Omit when supplying operations."},
        "entries":{"type":"array","minItems":1,"maxItems":MAX_REVIEW_ENTRIES,"items":{"type":"object","additionalProperties":true},"description":"Draft inputs for one key. Supply either key and entries, or ordered operations."},
        "replaces":{"type":"string","pattern":"^[0-9a-f]{32}$","description":"The review_id of an earlier review this one corrects or supersedes. That review ends as replaced, so only this one can be approved."},
        "operations":{"type":"array","minItems":1,"items":{"type":"object","required":["key","input"],"additionalProperties":false,"properties":{"key":{"type":"string","description":"Exact write key from search, such as core.company.create."},"input":{"type":"object","additionalProperties":true,"description":"The fields of that write, as one object. A field that takes the ID of a record an earlier step creates holds {\"$ref\":\"N.id\"}, N being that step's one-based number; one that takes the version a record has after an earlier step holds {\"$ref\":\"N.version\"}."}}},"description":"Ordered writes with different keys, one step per record, for example [{\"key\":\"core.company.create\",\"input\":{\"name\":\"Acme\",\"code\":\"Acme\"}},{\"key\":\"core.affiliation.contact.create\",\"input\":{\"name\":\"Ann Lee\",\"organisation_id\":{\"$ref\":\"1.id\"}}}]. Reviewed and approved as one atomic plan; never split across plans."}
    },"oneOf":[{"required":["key","entries"]},{"required":["operations"]}]})
}

/// The shape of one step, with the fix named for the mistakes models make:
/// `entries` or `operation` where `input` belongs, extra labels, a string
/// where the object goes.
fn step(index: usize, value: Value) -> Result<crate::plans::PlannedOperation> {
    let at = format!("operations[{}]", index + 1);
    let Value::Object(mut step) = value else {
        return Err(crate::invalid(
            &at,
            "Each step is an object {\"key\": \"<operation key>\", \"input\": {...}}.",
        ));
    };
    if let Some(unknown) = step
        .keys()
        .find(|key| !matches!(key.as_str(), "key" | "input"))
    {
        let hint = match unknown.as_str() {
            "entries" | "inputs" | "arguments" | "args" | "params" | "data" => format!(
                "Put the one input object in `input` and use one step per record; `{unknown}` is not a step field."
            ),
            _ => format!("Remove `{unknown}`; a step has only `key` and `input`."),
        };
        return Err(crate::invalid(&at, hint));
    }
    let key = match step.remove("key") {
        Some(Value::String(key)) if !key.is_empty() && key.len() <= 255 => key,
        _ => {
            return Err(crate::invalid(
                &format!("{at}.key"),
                "Give the operation key returned by search, such as core.company.create.",
            ))
        }
    };
    match step.remove("input") {
        Some(input @ Value::Object(_)) => Ok(crate::plans::PlannedOperation { key, input }),
        Some(Value::String(_)) => Err(crate::invalid(
            &format!("{at}.input"),
            "`input` must be a JSON object, not a string. Send the object itself.",
        )),
        _ => Err(crate::invalid(
            &format!("{at}.input"),
            "`input` must be the JSON object of fields for this operation; a link to an earlier new record is {\"$ref\":\"1.id\"}.",
        )),
    }
}
/// Either `key` with `entries`, or ordered `operations`; never a mixture, and
/// no argument the schema does not declare except the host-consumed
/// `agent_self_report`, which the dispatcher removes first.
fn draft(input: Value) -> Result<(Vec<crate::plans::PlannedOperation>, bool)> {
    const USAGE: &str = "Call review_entries with either `key` and `entries` (one write key, several records) or `operations` (ordered steps, each {\"key\", \"input\"}).";
    let Value::Object(mut object) = input else {
        return Err(crate::invalid("arguments", USAGE));
    };
    object.remove("replaces");
    if let Some(unknown) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "key" | "entries" | "operations"))
    {
        return Err(crate::invalid(
            unknown,
            format!("`{unknown}` is not an argument of review_entries. {USAGE}"),
        ));
    }
    let linked = object.contains_key("operations");
    if linked && (object.contains_key("key") || object.contains_key("entries")) {
        return Err(crate::invalid(
            "operations",
            "Send `operations` alone: put each step's write key in its own `key` and drop the top-level `key` and `entries`.",
        ));
    }
    if linked {
        return match object.remove("operations") {
            Some(Value::Array(steps)) if !steps.is_empty() => Ok((
                steps
                    .into_iter()
                    .enumerate()
                    .map(|(index, value)| step(index, value))
                    .collect::<Result<_>>()?,
                true,
            )),
            Some(Value::String(_)) => Err(crate::invalid(
                "operations",
                "`operations` must be a JSON array of steps, not a string. Send the array itself.",
            )),
            _ => Err(crate::invalid(
                "operations",
                "`operations` must be a non-empty array of {\"key\", \"input\"} steps.",
            )),
        };
    }
    let key = match object.remove("key") {
        Some(Value::String(key)) if !key.is_empty() && key.len() <= 255 => key,
        _ => return Err(crate::invalid("key", USAGE)),
    };
    match object.remove("entries") {
        Some(Value::Array(entries)) if !entries.is_empty() => {
            let mut operations = Vec::new();
            for (index, input) in entries.into_iter().enumerate() {
                if !input.is_object() {
                    return Err(crate::invalid(
                        &format!("entries[{}]", index + 1),
                        "Each entry is a JSON object of the write's input fields.",
                    ));
                }
                operations.push(crate::plans::PlannedOperation {
                    key: key.clone(),
                    input,
                });
            }
            Ok((operations, false))
        }
        Some(Value::String(_)) => Err(crate::invalid(
            "entries",
            "`entries` must be a JSON array of objects, not a string. Send the array itself.",
        )),
        _ => Err(crate::invalid(
            "entries",
            "`entries` must be a non-empty array of input objects for `key`.",
        )),
    }
}
pub(crate) async fn open(
    db: &mut bilibi_database::Db,
    registry: &Registry,
    plans: &Plans,
    session: &Session<'_>,
    input: Value,
) -> std::result::Result<Value, DoorError> {
    let review_settings = plans.review_settings(db).await?;
    let review_max_entries = MAX_REVIEW_ENTRIES;
    let too_many = |field: &str| {
        crate::invalid(
            field,
            format!(
                "This installation can review up to {review_max_entries} entries at once. Split this into reviews of at most {review_max_entries} entries."
            ),
        )
    };
    if input
        .get("entries")
        .and_then(Value::as_array)
        .is_some_and(|entries| entries.len() > review_max_entries)
    {
        return Err(too_many("entries").into());
    }
    if input.to_string().len() > 1_048_576 {
        return Err(crate::invalid(
            "arguments",
            "The review is larger than 1 MiB. Split it into smaller reviews.",
        )
        .into());
    }
    let replaces = match input.get("replaces") {
        None => None,
        Some(Value::String(id))
            if id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Some(id.clone())
        }
        Some(_) => {
            return Err(crate::invalid(
                "replaces",
                "Give the review_id (32 lower-case hexadecimal characters) of the earlier review this one replaces, or leave it out.",
            )
            .into())
        }
    };
    let (mut operations, linked) = draft(input)?;
    plans.bind_defaults(&mut operations);
    if plans.without_approval(&operations).is_some() {
        return Err(crate::invalid(
            "operations",
            "These writes need no approval, so no review card opens: send them to `plan`, then `commit` with `without_review: true`.",
        )
        .into());
    }
    if operations.len() > review_max_entries {
        return Err(too_many("operations").into());
    }
    if linked && operations.len() as u64 > review_settings.max_operations {
        return Err(crate::invalid("operations", format!("Linked steps must fit one plan, at most {} operations. Cross-plan references are refused.", review_settings.max_operations)).into());
    }
    let mut descriptions = Vec::new();
    let mut review_schemas = std::collections::BTreeMap::<&str, Value>::new();
    {
        let client = crate::UnitRead::new(db);
        for op in &operations {
            let mut description = match registry
                .describe_for_door(
                    crate::OperationClient::sql_client(&client).await?,
                    session.scope,
                    &op.key,
                )
                .await
            {
                Err(DoorError::Other(Error::UnknownOperation)) => {
                    return Err(crate::invalid(
                        &format!("operations[{}].key", descriptions.len() + 1),
                        format!(
                            "`{}` is not an operation. Use the exact key search returned.",
                            op.key
                        ),
                    )
                    .into())
                }
                other => other?,
            };
            // A result that holds a one-time secret (a link or key shown once)
            // would be reported through the card into model context and the
            // stored review outcome, so it is committed directly instead.
            if description["output"]["x-one-time-secret"] == true {
                return Err(crate::invalid(
                    &format!("operations[{}].key", descriptions.len() + 1),
                    format!(
                        "`{}` returns a secret that is shown once, so it cannot go through a review card. Use plan and commit with the person's two-factor code.",
                        op.key
                    ),
                )
                .into());
            }
            if description["output"]["x-plan-only"] == true {
                return Err(crate::invalid(
                    &format!("operations[{}].key", descriptions.len() + 1),
                    format!(
                        "`{}` requires plan and commit. Show the person the plan and wait for their approval before committing.",
                        op.key
                    ),
                )
                .into());
            }
            let registered = &registry.operations[op.key.as_str()];
            let crate::Handler::SafeWrite(owner) = registered.definition.handler else {
                return Err(crate::invalid(
                    &format!("operations[{}].key", descriptions.len() + 1),
                    format!(
                        "`{}` is not a reviewed write, so a review cannot change it. Use a write key whose describe shows safe_write true.",
                        op.key
                    ),
                )
                .into());
            };
            let review_schema = review_schemas
                .entry(&op.key)
                .or_insert_with(|| description["input"].clone());
            if let Err(error) = owner
                .check_review_draft(&client, session.scope, &op.input, review_schema)
                .await
            {
                return Err(MissingCapability::owner_error(
                    &client,
                    registered.definition.key,
                    registered.definition.capability,
                    Some(&op.input),
                    session.scope,
                    error,
                )
                .await);
            }
            let draft_path = if linked {
                format!("operations[{}].input", descriptions.len() + 1)
            } else {
                String::new()
            };
            crate::review_batches::check_literal_json_safe_integers(
                review_schema,
                &op.input,
                &draft_path,
            )?;
            description["input"] = review_schema.clone();
            descriptions.push(description);
        }
        for (op, description) in operations.iter().zip(&mut descriptions) {
            if let Some(schema) = review_schemas.get(op.key.as_str()) {
                description["input"] = schema.clone();
            }
        }
    }
    plans.check_operation_mix(&operations)?;
    if linked {
        preflight_links(registry, &operations)?;
    }
    let methods: Vec<_> = session.step_up.enrolled_methods(session.scope).await?
        .iter().map(|method| json!({"id":method.id,"label":method.label,"length":method.code_length,"numeric":method.numeric})).collect();
    // Drafts may be invalid: editing and the ordinary plan tool supply field
    // validation. Never echo drafts or 2FA codes in model context or write here.
    let mut operations_json = serde_json::to_value(&operations)
        .map_err(|_| Error::Backend(bilibi_database::Error::Internal))?;
    let origin = plans.instance(db).await?.origin;
    let mut card = json!({"key":operations[0].key,"entries":operations.iter().map(|op|&op.input).collect::<Vec<_>>(),"operation":descriptions[0],
        "operations":if linked {Some(&operations)} else {None},"descriptions":descriptions,"linked":linked,
        "instance":{"origin":&origin},"plan_max_operations":review_settings.max_operations,"mcp_requests_per_minute":review_settings.requests_per_minute,"review_max_entries":review_max_entries,"two_factor_methods":methods,
        "meta":{"content_notice":crate::CONTENT_NOTICE}});
    let review_id = uuid::Uuid::new_v4().simple().to_string();
    card["review_id"] = json!(review_id);
    card["workplace"] = json!(crate::plan_work_company::Workplace::capture(session.scope));
    card["review_url"] = json!(format!(
        "{origin}/ai/reviews/{}",
        card["review_id"].as_str().unwrap_or_default()
    ));
    if let Some(replaces) = &replaces {
        card["replaces"] = json!(replaces);
    }
    redact_review(registry, &mut card, &mut operations_json);
    // Same-key entries share `operation`. The per-entry `descriptions` array
    // repeated that schema once per row. Linked steps keep it: each key differs.
    if !linked {
        if let Some(object) = card.as_object_mut() {
            object.remove("descriptions");
        }
    }
    session
        .reviews
        .create(
            db,
            session.scope,
            &review_id,
            &card,
            &operations_json,
            replaces.as_deref(),
        )
        .await?;
    Ok(card)
}

/// Before a linked review opens, every `{"$ref":"N.id"}` and
/// `{"$ref":"N.version"}` must be well formed and fit its field, so the person never gets a card that can
/// only fail at approval. The refusal names the step's field and the fix.
fn preflight_links(
    registry: &Registry,
    operations: &[crate::plans::PlannedOperation],
) -> Result<()> {
    for (index, op) in operations.iter().enumerate() {
        let at = format!("operations[{}].input", index + 1);
        let references =
            crate::plan_references::collect(registry, operations, index).map_err(|error| {
                match error {
                    Error::InvalidInput(fields) => Error::InvalidInput(
                        fields
                            .into_iter()
                            .map(|(field, messages)| {
                                let path = if field.is_empty() {
                                    at.clone()
                                } else {
                                    format!("{at}.{field}")
                                };
                                (path, messages)
                            })
                            .collect(),
                    ),
                    other => other,
                }
            })?;
        if references.is_empty() {
            continue;
        }
        let registered = &registry.operations[op.key.as_str()];
        if let crate::Handler::SafeWrite(owner) = registered.definition.handler {
            crate::plan_references::supported(
                registry,
                registered,
                owner,
                &op.input,
                &references,
                &at,
            )?;
        }
    }
    Ok(())
}

inventory::submit! { Contribution::new(APPS, "agent-api.review", Provenance {module:"base/agent_api",source:file!(),line:line!()}, &App {
    uri: "ui://bilibi/review-entries-v1.html",
    tool: "review_entries",
    title: "Review entries",
    description: "Open an editable review the person can change and approve. One write with several records: {\"key\",\"entries\"}. Ordered or linked writes with different keys: {\"operations\":[{\"key\",\"input\"},...]}, one step per record; a field holding the ID of a record an earlier step creates is {\"$ref\":\"N.id\"}, and the version it has after that step is {\"$ref\":\"N.version\"} (N is that step's number). Send only those arguments and the optional agent_self_report. Linked steps stay in one atomic write. One entry is a form; repeated entries a spreadsheet. The person edits (the card checks each edit) and approves the checked operations in the card. Pass `replaces` with the review_id of an earlier review this one supersedes. Do not plan or commit separately while this card is open. Opening changes no business data.",
    source: AppSource::ReviewEntries,
    html: include_str!("../card/review-entries-v1.html"),
    connect_domains: &[], resource_domains: &[],
    skill: "# Review entries\n\nDiscover and describe the write. State the exact `permission_label` from `hello` or `plan` and never claim a higher level. For Ask before saving, use this shared card for one record or a batch; never generate a separate form. Writes whose describe carries `without_approval` take no card: plan them and commit with `without_review: true`. Save without asking and Full access may instead plan each group, commit with `without_review: true`, and report the result. Whenever a write or review completes, immediately tell the person what was saved and include the returned Bilibi links (`url` / `links`) in your reply without waiting to be asked so they can open and examine the result; never invent a URL. Actions that always need 2FA still ask for it. To change Permissions, plan and commit `core.agent.permission.set`; raising returns a Bilibi `confirm_url`, lowering applies immediately.\n\nOne key with one or more records is `{\"key\",\"entries\"}`. Ordered or linked writes are `{\"operations\":[{\"key\",\"input\"},...]}` with one record per step. `{\"$ref\":\"N.id\"}` refers to the record an earlier step creates and `{\"$ref\":\"N.version\"}` to the version its record has after that step. Keep linked steps in one atomic review and never split them to obtain IDs. A review holds at most 1,000 entries.\n\nSend only those arguments and optional `agent_self_report`. The person can edit and approve the checked operations. Pass `replaces` when a new review supersedes an earlier one. A schema-marked secret is entered in the card. Keep the instance visible and do not call commit while the card owns the review. Use review_status until the review is saved, cancelled, uncertain or replaced. A refused review stays open for correction. Read records to verify an uncertain outcome; never retry it automatically.\n",
}) }

inventory::submit! { Contribution::new(bilibi_ui::PUBLIC_ASSETS, "agent-api.review-card", Provenance {module:"base/agent_api",source:file!(),line:line!()}, &bilibi_ui::PublicAsset {
    path: "/assets/review-entries-v1.html",
    content_type: "text/html; charset=utf-8",
    bytes: include_bytes!("../card/review-entries-v1.html"),
    content_security_policy: Some("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'"),
}) }
