//! Shared reads of Workflow worklists; owner visibility and live
//! eligibility remain inside Engine for browser, API and MCP callers alike.
use crate::approval_store::{request, WaitingSubject};
use crate::*;
use bilibi_agent_api::{OperationClient, OperationFuture, ReadHandler};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use tokio_postgres::{Row, Transaction};

/// Approvals one bell render reads. The bell lists five and counts up to
/// this many, then shows `N+`.
const BELL_APPROVALS: usize = 99;

// Keep votes, participants and escalations on the request snapshot.
// Each lookup is indexed by (tenant_id, request_id).
// Aggregate only the facts needed for eligibility, preserving one row per request.
pub(crate) const ITEM_SELECT: &str = r#"
    SELECT id, company_id, case_key, subject_type, subject_id, revision,
           policy_id, stages, stage_index, state, version, routing_version,
           initiator, prior_request, run_id, controls, activated_at,
           to_char(submitted_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS submitted,
           to_char(activated_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS stage_started,
           COALESCE((
               SELECT jsonb_agg(jsonb_build_object(
                   'seat_key', d.seat_key, 'stage_key', d.stage_key, 'identities', d.identities))
               FROM base_workflow_approval_decisions d
               WHERE d.tenant_id=r.tenant_id AND d.request_id=r.id
           ), '[]'::jsonb) AS prior_decisions,
           (SELECT jsonb_build_object(
                'accounts', COALESCE(jsonb_agg(p.identity_id) FILTER (WHERE p.kind='account'), '[]'),
                'people', COALESCE(jsonb_agg(p.identity_id) FILTER (WHERE p.kind='person'), '[]'))
            FROM base_workflow_approval_participants p
            WHERE p.tenant_id=r.tenant_id AND p.request_id=r.id) AS excluded,
           ARRAY(SELECT n.seat_key FROM base_workflow_approval_notices n
                 WHERE n.tenant_id=r.tenant_id AND n.request_id=r.id
                   AND n.stage_key=r.stages->r.stage_index->>'key'
                   AND n.notice_key='escalated') AS escalated
    FROM base_workflow_approval_requests r
    WHERE r.tenant_id=$1"#;

// Only fetch requests for the runs the owner admitted on this page. Keep
// decoding and eligibility in candidate order, up to the caller's limit.
async fn awaiting_by_run(
    sql: &Transaction<'_>,
    scope: &Scope,
    candidates: &[PendingEntry],
) -> Result<BTreeMap<i64, Option<Row>>> {
    let mut requests = BTreeMap::new();
    if candidates.is_empty() {
        return Ok(requests);
    }
    let runs: Vec<_> = candidates.iter().map(|c| c.item.run_id).collect();
    let rows = sql
        .query(
            &format!("{ITEM_SELECT} AND r.run_id=ANY($2) AND r.state='awaiting'"),
            &[&scope.tenant(), &runs],
        )
        .await?;
    for row in rows {
        // As with query_opt, refuse an ambiguous run if the scan reaches it.
        requests
            .entry(row.get("run_id"))
            .and_modify(|found| *found = None)
            .or_insert(Some(row));
    }
    Ok(requests)
}

impl Engine {
    /// Read one page of the caller's approval inbox.
    pub async fn my_approvals(
        &self,
        db: &mut Db,
        scope: &Scope,
        query: &ApprovalQuery,
    ) -> Result<ApprovalPage> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let (page, _) = self.my_approvals_on(&sql, scope, query, None).await?;
        sql.commit().await?;
        Ok(page)
    }
    /// [`Self::my_approvals`] in the caller's transaction (ADR 38).
    async fn my_approvals_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        query: &ApprovalQuery,
        todos: Option<bilibi_notifications::TodoQuery>,
    ) -> Result<(ApprovalPage, usize)> {
        let since = todos.and_then(|q| q.since);
        let counts_only = todos.is_some_and(|q| q.counts_only);
        let mut count = 0;
        if !(1..=100).contains(&query.limit) {
            return Err(Error::Invalid);
        }
        let mut next = query.after;
        let mut entries = Vec::new();
        // At most 500 candidates per call; empty filtered pages still advance.
        'pages: for _ in 0..5 {
            let mut subjects = BTreeMap::new();
            let page = self
                .pending_work_on(
                    sql,
                    scope,
                    &crate::PendingQuery {
                        limit: 100,
                        after: next,
                        definition_key: query.case.clone(),
                        executor_keys: Some(vec!["approval.wait".into()]),
                        ..crate::PendingQuery::default()
                    },
                    Some(&mut subjects),
                )
                .await?;
            let scope = self.live(sql, scope).await?;
            let ids = self.approval_identities(sql, &scope).await?;
            let requests = awaiting_by_run(sql, &scope, &page.entries).await?;
            for candidate in &page.entries {
                let cursor = crate::PendingCursor {
                    priority: candidate.item.priority,
                    available_at_micros: candidate
                        .item
                        .available_at
                        .as_ref()
                        .and_then(|v| v.parse::<jiff::Timestamp>().ok())
                        .map_or(0, |v| v.as_microsecond()),
                    id: candidate.item.id,
                };
                next = Some(cursor);
                let Some(found) = requests.get(&candidate.item.run_id) else {
                    continue;
                };
                let row = found.as_ref().ok_or(Error::Internal)?;
                let saved = request(row)?;
                if since.is_some_and(|since| {
                    row.get::<_, std::time::SystemTime>("activated_at") < since.into()
                }) {
                    continue;
                }
                if query.company.is_some_and(|c| c != saved.company) {
                    continue;
                }
                let waiting = WaitingSubject {
                    kind: &candidate.subject_type,
                    subject: subjects
                        .get(&candidate.item.run_id)
                        .ok_or(Error::Internal)?,
                    counts_only,
                };
                match self
                    .approval_item(sql, &scope, saved, row, &ids, Some(waiting))
                    .await
                {
                    Ok(None) => {}
                    Ok(Some(mut item)) => {
                        item.submitted_at = row.get("submitted");
                        item.stage_started_at = row.get("stage_started");
                        if query.overdue
                            && !item.due_at.as_ref().is_some_and(|due| {
                                due.parse::<jiff::Timestamp>()
                                    .is_ok_and(|d| d <= jiff::Timestamp::now())
                            })
                        {
                            continue;
                        }
                        entries.push(item);
                    }
                    Err(
                        Error::Forbidden | Error::NotFound | Error::Invalid | Error::Unauthorized,
                    ) => continue,
                    Err(e) if e.is_conflict() => continue,
                    Err(e) => return Err(e),
                }
                count += 1;
                if count >= query.limit as usize {
                    break 'pages;
                }
            }
            next = page.next_cursor;
            if next.is_none() {
                break;
            }
        }
        Ok((
            ApprovalPage {
                entries,
                next_cursor: next,
            },
            count,
        ))
    }
}

pub(crate) fn encode_cursor(c: PendingCursor) -> String {
    format!("{}:{}:{}", c.priority, c.available_at_micros, c.id)
}

pub(crate) fn decode_cursor(s: &str) -> Option<PendingCursor> {
    let mut parts = s.split(':');
    let cursor = PendingCursor {
        priority: parts.next()?.parse().ok()?,
        available_at_micros: parts.next()?.parse().ok()?,
        id: parts.next()?.parse().ok()?,
    };
    if parts.next().is_some() {
        None
    } else {
        Some(cursor)
    }
}
impl ApprovalItem {
    pub(crate) fn waiting_label(&self) -> &str {
        self.waiting_label.as_deref().unwrap_or(&self.label)
    }

    pub(crate) fn amount_text(&self) -> Option<String> {
        self.amount.as_ref().map(|amount| {
            format!(
                "{} {}",
                bilibi_locale::money_in_full(amount.value, amount.value.scale()),
                amount.currency
            )
        })
    }

    /// The browser and To do propose the same versioned owner operation.
    pub(crate) fn decision_step(
        &self,
        case: ApprovalCase,
        seat: &str,
        approve: bool,
    ) -> bilibi_database::Result<bilibi_notifications::TodoStep> {
        let item = self;
        if !item.seats.iter().any(|open| open == seat) {
            return Err(Error::Forbidden);
        }
        let request = &item.request;
        let stage = request
            .stages
            .get(request.stage_index)
            .ok_or(Error::Invalid)?;
        let seat = stage
            .seats
            .iter()
            .find(|s| s.key == seat)
            .ok_or(Error::Invalid)?;
        let action = case
            .decisions
            .iter()
            .find(|a| a.capability == seat.capability)
            .ok_or(Error::Invalid)?;
        let input = json!({"request":request.id,"version":request.version,"subject_version":item.subject_version,"stage":stage.key,"seat":seat.key,"routing_version":request.routing_version,"approve":approve,"key":format!("approval:{}",uuid::Uuid::new_v4()),"input":{},"reason":""});
        Ok(bilibi_notifications::TodoStep {
            operation: action.contract,
            input,
        })
    }
}

pub(crate) struct ApprovalTodos {
    pub engine: Arc<Engine>,
    pub directory: Arc<PrincipalDirectory>,
}
impl bilibi_notifications::TodoSource for ApprovalTodos {
    fn key(&self) -> &'static str {
        "base.workflow.approvals"
    }
    fn role(&self) -> bilibi_notifications::TodoRole {
        bilibi_notifications::TodoRole::Decide
    }
    fn label(&self) -> &'static str {
        "Approvals"
    }

    fn read<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        query: bilibi_notifications::TodoQuery,
    ) -> bilibi_notifications::TodoFuture<'a> {
        use bilibi_notifications::{TodoBatch, TodoItem};
        Box::pin(async move {
            let client = db.get_mut_to_read().await?;
            let sql = client.transaction().await?;
            if !bilibi_authz::holds(sql.client(), scope, crate::approval_web::VIEW).await? {
                return Err(Error::Forbidden);
            }
            let (page, count) = self
                .engine
                .my_approvals_on(
                    &sql,
                    scope,
                    &ApprovalQuery {
                        limit: (BELL_APPROVALS + 1) as i64,
                        company: query.company_id,
                        ..Default::default()
                    },
                    Some(query),
                )
                .await?;
            let mut batch = TodoBatch {
                count: count.min(BELL_APPROVALS),
                more: count > BELL_APPROVALS || page.next_cursor.is_some(),
                see_all: Some(query.company_id.map_or_else(
                    || "/workflow/approvals".into(),
                    |id| format!("/workflow/approvals?company={id}"),
                )),
                ..Default::default()
            };
            if query.counts_only {
                sql.commit().await?;
                return Ok(batch);
            }
            // Resolve only admitted requests, in one batch, never for a badge.
            let requesters = page
                .entries
                .iter()
                .take(BELL_APPROVALS)
                .map(|item| PrincipalRef::new(PrincipalKind::User, item.request.initiator))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| Error::Invalid)?;
            let names = self
                .directory
                .rank(&*sql, scope, &requesters, &Query::default())
                .await
                .map_err(|_| Error::Internal)?;
            sql.commit().await?;
            for (item, requester) in page.entries.into_iter().zip(requesters) {
                let case = self.engine.approval_case(&item.request.case)?;
                let seat = item.seats.first().ok_or(Error::Invalid)?;
                // An agent is offered no approval only a person can give.
                let next = if item.deletes.is_some() {
                    None
                } else {
                    Some(item.decision_step(case, seat, true)?)
                };
                batch.items.push(TodoItem {
                    title: format!("{} · {}", names.label(requester), item.waiting_label()),
                    url: format!("/workflow/approvals/{}", item.request.id),
                    record_kind: item.request.subject_type,
                    record_id: item.request.subject_id.to_string(),
                    company_id: Some(item.request.company),
                    reason: if item.deletes.is_some() {
                        "Open it and type the phrase to approve"
                    } else if item.approval_reason_required {
                        "Give a reason for your decision"
                    } else {
                        "Waiting for your approval"
                    }
                    .into(),
                    amount: item.amount,
                    due_at: item
                        .due_at
                        .as_deref()
                        .map(str::parse)
                        .transpose()
                        .map_err(|_| Error::Invalid)?,
                    since: item.stage_started_at.parse().map_err(|_| Error::Invalid)?,
                    next,
                });
            }
            Ok(batch)
        })
    }
}
struct Reads {
    engine: OnceLock<Arc<Engine>>,
    kind: &'static str,
}
static INBOX: Reads = Reads {
    engine: OnceLock::new(),
    kind: "inbox",
};
static HISTORY: Reads = Reads {
    engine: OnceLock::new(),
    kind: "history",
};
static EXCEPTIONS: Reads = Reads {
    engine: OnceLock::new(),
    kind: "exceptions",
};
static DELEGATIONS: Reads = Reads {
    engine: OnceLock::new(),
    kind: "delegations",
};
pub(crate) fn bind(engine: Arc<Engine>) -> bilibi_module_registry::Result<()> {
    for read in [&INBOX, &HISTORY, &EXCEPTIONS, &DELEGATIONS] {
        read.engine.set(engine.clone()).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("duplicate approval reads".into())
        })?;
    }
    Ok(())
}
impl ReadHandler for Reads {
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    /// Each read proves the live scope and reads in one transaction: the
    /// door's (ADR 38).
    fn requires_transaction(&self) -> bool {
        true
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.engine.get().ok_or(Error::Internal)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            let limit = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
            let output = match self.kind {
                "delegations" => {
                    json!({"entries":engine.approval_delegations_on(sql, scope,input["case"].as_str().ok_or(Error::Invalid)?,input["company"].as_i64().ok_or(Error::Invalid)?,input["after"].as_i64().unwrap_or(0),limit).await?})
                }
                "history" => json!(
                    engine
                        .approval_history_on(
                            sql,
                            scope,
                            input["request"].as_i64().ok_or(Error::Invalid)?,
                            input["after"].as_i64().unwrap_or(0),
                            limit
                        )
                        .await?
                ),
                "exceptions" => {
                    let (rows, next) = engine
                        .approval_exceptions_on(
                            sql,
                            scope,
                            input["after"].as_i64().unwrap_or(0),
                            limit,
                            input["company"].as_i64(),
                            input["case"].as_str(),
                            input["unreviewed"].as_bool().unwrap_or(false),
                        )
                        .await?;
                    json!({"entries":rows,"next_cursor":next})
                }
                _ => {
                    let after = if let Some(cursor) = input["cursor"].as_str() {
                        let mut p = cursor.split(':');
                        let cursor = PendingCursor {
                            priority: p
                                .next()
                                .and_then(|v| v.parse().ok())
                                .ok_or(Error::Invalid)?,
                            available_at_micros: p
                                .next()
                                .and_then(|v| v.parse().ok())
                                .ok_or(Error::Invalid)?,
                            id: p
                                .next()
                                .and_then(|v| v.parse().ok())
                                .ok_or(Error::Invalid)?,
                        };
                        if p.next().is_some() {
                            return Err(Error::Invalid.into());
                        }
                        Some(cursor)
                    } else {
                        None
                    };
                    let (page, _) = engine
                        .my_approvals_on(
                            sql,
                            scope,
                            &ApprovalQuery {
                                limit,
                                after,
                                company: input["company"].as_i64(),
                                case: input["case"].as_str().map(str::to_owned),
                                overdue: input["overdue"].as_bool().unwrap_or(false),
                            },
                            None,
                        )
                        .await?;
                    json!({"entries":page.entries,"next_cursor":page.next_cursor.map(|c|format!("{}:{}:{}",c.priority,c.available_at_micros,c.id))})
                }
            };
            Ok(output.into())
        })
    }
}
fn inbox_schema() -> Value {
    json!({"type":"object","properties":{"page_size":{"type":"integer","minimum":1,"maximum":100},"cursor":{"type":"string","maxLength":255},"company":{"type":"integer","minimum":1},"case":{"type":"string","maxLength":255},"overdue":{"type":"boolean"}}})
}
fn history_schema() -> Value {
    json!({"type":"object","required":["request"],"properties":{"request":{"type":"integer","minimum":1},"after":{"type":"integer","minimum":0},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
fn exceptions_schema() -> Value {
    json!({"type":"object","properties":{"after":{"type":"integer","minimum":0},"page_size":{"type":"integer","minimum":1,"maximum":100},"company":{"type":"integer","minimum":1},"case":{"type":"string","maxLength":255},"unreviewed":{"type":"boolean"}}})
}
fn delegations_schema() -> Value {
    json!({"type":"object","required":["company","case"],"properties":{"company":{"type":"integer","minimum":1},"case":{"type":"string","maxLength":255},"after":{"type":"integer","minimum":0},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
static OPERATIONS: &[bilibi_agent_api::Operation] = &[
    bilibi_agent_api::Operation {
        key: "base.workflow.approvals.delegations",
        title: "Approval cover",
        summary: "Read your temporary cover arrangements.",
        keywords: &["approval", "cover"],
        capability: crate::approval_web::VIEW,
        input: delegations_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::Read(&DELEGATIONS),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
    bilibi_agent_api::Operation {
        key: "base.workflow.approvals.list",
        title: "Waiting for me",
        summary: "Read requests you can see and decide, with live permissions.",
        keywords: &[
            "approval",
            "waiting",
            "inbox",
            "waiting for me to approve",
            "what must I decide",
            "needs my approval",
        ],
        capability: crate::approval_web::VIEW,
        input: inbox_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::Read(&INBOX),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
    bilibi_agent_api::Operation {
        key: "base.workflow.approvals.history",
        title: "Approval history",
        summary: "Read the history of an owner-authorized approval request.",
        keywords: &["approval", "history"],
        capability: crate::approval_web::VIEW,
        input: history_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::Read(&HISTORY),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
    bilibi_agent_api::Operation {
        key: "base.workflow.approvals.exceptions",
        title: "Approval exceptions",
        summary: "Read control exceptions under their owner's review permission.",
        keywords: &["approval", "exceptions"],
        capability: crate::approval_web::VIEW,
        input: exceptions_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::Read(&EXCEPTIONS),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
];
static DEFINITIONS: bilibi_agent_api::Definitions = bilibi_agent_api::Definitions {
    operations: OPERATIONS,
    guides: &[],
};
inventory::submit! {bilibi_module_registry::Contribution::new(bilibi_agent_api::DEFINITIONS,"workflow.approval.reads",bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&DEFINITIONS)}
