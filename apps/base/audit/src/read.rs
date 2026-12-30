//! Bounded tenant reads of the action ledger for the Audit screens.
//!
//! These functions answer "what is recorded", never "who may ask": the caller
//! (`base/audit_views`) has already proven the capability, because this crate
//! sits below Authz and cannot ask it. Everything is scoped to the sealed
//! scope's tenant in SQL; free text reaches SQL only as a bound, escaped pattern.
//!
//! The two lists are bounded four ways, because the ledgers can be large: every
//! read names a period (the tenant timeline index serves it), the total is
//! counted only up to [`MAX_COUNT`], the order is time alone (the one order an
//! index gives) and both statements run under a local statement timeout.
use crate::ACTOR_TYPES;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashSet},
    time::{Duration, SystemTime},
};
use tokio_postgres::{error::SqlState, types::ToSql, Client, GenericClient, Row, Transaction};

/// Free-text search is bounded before it reaches SQL.
pub const MAX_SEARCH: usize = 200;
/// An exact record kind or record ID is bounded before it reaches SQL.
pub const MAX_EXACT: usize = 255;

/// The largest operational-list page (25/50/100/300).
pub const MAX_PAGE_SIZE: u64 = 300;
/// Event families the Actions screen filters by, with the ledger's own names.
pub const EVENT_FAMILIES: [&str; 6] = ["http", "auth", "console", "database", "queue", "domain"];
/// A list counts its matches only this far; beyond it the page says there are
/// more and the reader narrows the period or the filters.
pub const MAX_COUNT: u64 = 10_000;
/// Both list statements run under this, in a read-only transaction.
const READ_BOUNDS: &str = "SET LOCAL statement_timeout = '5s'";

/// The period a list reads when its caller names none: the last 30 days.
fn default_period() -> (SystemTime, SystemTime) {
    const DAY: Duration = Duration::from_secs(86_400);
    let now = SystemTime::now();
    (now.checked_sub(DAY * 30).unwrap_or(now), now + DAY)
}

/// What one bounded list read returned.
struct Listing {
    rows: Vec<Row>,
    total: u64,
    more: bool,
    timed_out: bool,
}

/// Counts the matches up to [`MAX_COUNT`] and reads one page, in one read-only
/// transaction under [`READ_BOUNDS`]. `count` and `page` share `params`; `page`
/// ends in `LIMIT` and `OFFSET` placeholders numbered after them. A statement
/// that outlasts the timeout is an empty, `timed_out` listing, not an error:
/// the screen says so and the reader narrows the search.
async fn listing(
    client: &mut Client,
    count: &str,
    page: &str,
    params: &[&(dyn ToSql + Sync)],
    limit: i64,
    offset: i64,
) -> Result<Listing> {
    let tx = client.build_transaction().read_only(true).start().await?;
    tx.batch_execute(READ_BOUNDS).await?;
    let read = async {
        let counted: i64 = tx.query_one(count, params).await?.get(0);
        let counted = u64::try_from(counted).unwrap_or(0);
        let total = counted.min(MAX_COUNT);
        // An out-of-range page reads nothing: a stale link must not walk the period.
        let rows = if u64::try_from(offset).unwrap_or(u64::MAX) >= total {
            Vec::new()
        } else {
            let mut all = params.to_vec();
            all.push(&limit);
            all.push(&offset);
            tx.query(page, &all).await?
        };
        Ok::<_, tokio_postgres::Error>((rows, total, counted > MAX_COUNT))
    }
    .await;
    match read {
        Ok((rows, total, more)) => {
            tx.commit().await?;
            Ok(Listing {
                rows,
                total,
                more,
                timed_out: false,
            })
        }
        Err(error) if error.code() == Some(&SqlState::QUERY_CANCELED) => {
            tx.rollback().await?;
            Ok(Listing {
                rows: Vec::new(),
                total: 0,
                more: false,
                timed_out: true,
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// Latest oversight reads or fan-out summaries in this tenant only. The
/// composing consent screen authorizes its own manage/read capability.
pub async fn oversight_activity(
    client: &impl GenericClient,
    scope: &Scope,
    parent: bool,
) -> Result<Vec<(Value, SystemTime)>> {
    let event = if parent {
        "tenancy.oversight.query"
    } else {
        "tenancy.oversight.read"
    };
    Ok(client.query("SELECT payload,occurred_at FROM base_audit_actions WHERE tenant_id=$1 AND event=$2 ORDER BY occurred_at DESC,id DESC LIMIT 20", &[&scope.tenant(),&event]).await?.into_iter().map(|row| (row.get(0),row.get(1))).collect())
}

/// What the Actions screen asks for. Empty strings mean "any".
#[derive(Clone, Debug)]
pub struct ActionQuery {
    pub search: String,
    /// One of [`ACTOR_TYPES`], `ai` (the recorded AI Connect fields), or empty.
    pub actor_type: String,
    /// One actor: with an `actor_type` from [`ACTOR_TYPES`], every row listed
    /// is that actor's. Without one the read is refused, because an ID alone
    /// names an actor of every type.
    pub actor_id: Option<i64>,
    /// One of [`EVENT_FAMILIES`], or empty.
    pub event_family: String,
    /// `failure`, `retained`, or empty.
    pub result: String,
    /// Transport noise (Livewire-style updates, event streams, media streams)
    /// is hidden unless asked for; failures always appear.
    pub diagnostics: bool,
    /// The period read, `[since, until)` by event time. The default is the
    /// last 30 days.
    pub since: SystemTime,
    pub until: SystemTime,
    /// Newest first, or oldest first. Time is the only order.
    pub descending: bool,
    /// One-based.
    pub page: u64,
    pub page_size: u64,
}
impl Default for ActionQuery {
    fn default() -> Self {
        let (since, until) = default_period();
        Self {
            search: String::new(),
            actor_type: String::new(),
            actor_id: None,
            event_family: String::new(),
            result: String::new(),
            diagnostics: false,
            since,
            until,
            descending: true,
            page: 1,
            page_size: 25,
        }
    }
}

/// One recorded action as the list shows it. `is_retained` is the bookmark
/// when one exists, otherwise the bit recorded with the action.
#[derive(Clone, Debug)]
pub struct ActionEntry {
    pub id: i64,
    pub actor_type: String,
    pub actor_id: i64,
    pub actor_role: Option<String>,
    pub impersonator_id: Option<i64>,
    pub system_principal: Option<String>,
    pub url: Option<String>,
    pub event: String,
    pub payload: Value,
    pub trace_id: Option<String>,
    /// Self-reporting: the agent's claim about itself, never its identity.
    pub agent_self_report: Option<String>,
    pub client_identity: Option<String>,
    /// The actor's own tenant when it acted on this tenant's setup from the
    /// platform operator console (ADR 36) or read it under oversight.
    pub actor_tenant_id: Option<i64>,
    /// Effective AI Connect permission for a write the person did not approve.
    pub agent_permission: Option<String>,
    /// The durable AI connection ID when an AI bot acted on behalf of the actor.
    pub agent_connection_id: Option<i64>,
    pub is_retained: bool,
    pub occurred_at: SystemTime,
}
pub struct ActionPage {
    pub entries: Vec<ActionEntry>,
    /// The matches in the period, counted up to [`MAX_COUNT`].
    pub total_entries: u64,
    /// More than [`MAX_COUNT`] match; only the first that many can be paged.
    pub more: bool,
    /// The read outlasted its statement timeout and returned nothing.
    pub timed_out: bool,
}

/// A mutation as the dashboard's recent-activity feed shows it: what happened
/// to which kind of record, and when. No values, so nothing needs withholding.
#[derive(Clone, Debug)]
pub struct RecentMutation {
    pub id: i64,
    pub event: String,
    pub auditable_type: String,
    pub auditable_id: String,
    /// The recorded subject name, or `new_values.name` when the subject
    /// column was left empty.
    pub subject_name: Option<String>,
    pub occurred_at: SystemTime,
}

/// Refuses an actor ID without the actor type that makes it one identity.
fn check_actor(actor_type: &str, actor_id: Option<i64>) -> Result<()> {
    if actor_id.is_some_and(|id| id < 0 || !ACTOR_TYPES.contains(&actor_type)) {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// A payload field as an integer, 0 when absent or not a number: recorded
/// payloads are free-form, and a stray word must not fail the whole list.
const STATUS: &str =
    "(CASE WHEN a.payload->>'status' ~ '^[0-9]{1,9}$' THEN (a.payload->>'status')::int ELSE 0 END)";
const EXIT_CODE: &str = "(CASE WHEN a.payload->>'exit_code' ~ '^-?[0-9]{1,9}$' THEN (a.payload->>'exit_code')::int ELSE 0 END)";

/// One page of the tenant's actions in the query's period. An out-of-range
/// page returns no entries with the counted total, so the caller can land on
/// the last page.
pub async fn list_actions(
    client: &mut Client,
    scope: &Scope,
    query: &ActionQuery,
) -> Result<ActionPage> {
    let search = query.search.trim();
    check_actor(&query.actor_type, query.actor_id)?;
    if search.len() > MAX_SEARCH
        || query.page == 0
        || query.page_size == 0
        || query.page_size > MAX_PAGE_SIZE
    {
        return Err(Error::Invalid);
    }
    let tenant = scope.tenant();
    let pattern = bilibi_database::like_contains(search);
    let review_label = format!(
        "AI Connect · {}",
        bilibi_tenancy::AgentPermission::Review.saved_label()
    );
    let skip_label = format!(
        "AI Connect · {}",
        bilibi_tenancy::AgentPermission::SkipReview.label()
    );
    let full_label = format!(
        "AI Connect · {}",
        bilibi_tenancy::AgentPermission::Full.label()
    );
    let mut filters = vec!["a.tenant_id=$1 AND a.occurred_at>=$2 AND a.occurred_at<$3".to_owned()];
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&tenant, &query.since, &query.until];
    if !search.is_empty() {
        params.push(&pattern);
        let n = params.len();
        params.push(&review_label);
        let review = params.len();
        params.push(&skip_label);
        let skip = params.len();
        params.push(&full_label);
        let full = params.len();
        filters.push(format!(
            "(a.event ILIKE ${n} OR coalesce(a.actor_role,'') ILIKE ${n} OR coalesce(a.url,'') ILIKE ${n} OR coalesce(a.trace_id,'') ILIKE ${n} OR coalesce(a.agent_self_report,'') ILIKE ${n} OR coalesce(a.client_identity,'') ILIKE ${n} OR coalesce(a.agent_permission,'') ILIKE ${n} OR (a.agent_permission='review' AND ${review}::text ILIKE ${n}) OR (a.agent_permission='skip_review' AND ${skip}::text ILIKE ${n}) OR (a.agent_permission='full' AND ${full}::text ILIKE ${n}) OR a.actor_type ILIKE ${n} OR a.payload::text ILIKE ${n})"
        ));
    }
    if query.actor_type == "ai" {
        // AI Connect writes stay `actor_type = user`. The employee kind is
        // `agent`, so this filter is the recorded AI Connect fields.
        filters.push(
            "(a.agent_connection_id IS NOT NULL OR a.agent_permission IS NOT NULL OR a.client_identity IS NOT NULL OR a.agent_self_report IS NOT NULL)".into(),
        );
    } else if !query.actor_type.is_empty() {
        params.push(&query.actor_type);
        filters.push(format!("a.actor_type=${}", params.len()));
    }
    if let Some(actor_id) = &query.actor_id {
        params.push(actor_id);
        filters.push(format!("a.actor_id=${}", params.len()));
    }
    // Fixed fragments only: a family outside the list adds no filter.
    match query.event_family.as_str() {
        "http" => filters.push("a.event='http.request'".into()),
        "auth" => filters.push("a.event LIKE 'auth.%'".into()),
        "console" => filters.push("a.event='console.command'".into()),
        "database" => filters.push("a.event LIKE 'database\\_query.%'".into()),
        "queue" => filters.push("a.event LIKE 'queue.job.%'".into()),
        "domain" => filters.push("a.event LIKE 'domain.%'".into()),
        _ => {}
    }
    match query.result.as_str() {
        "retained" => filters.push("coalesce(m.is_retained,a.is_retained)".into()),
        "failure" => filters.push(format!(
            "(a.event IN ('auth.login.failed','queue.job.failed','schedule.run.skipped') \
              OR (a.event='queue.job.finished' AND a.payload->>'state'<>'completed') \
              OR (a.event='http.request' AND {STATUS}>=400) \
              OR (a.event='console.command' AND {EXIT_CODE}<>0) \
              OR a.event IN ('database_query.refused','database_query.failed','agent_api.refused','page.refused','user.sign_in.refused','user.scim.refused','agent_edge.refused') \
              OR (a.event='session.sign_out' AND a.payload->>'result'='refused') \
              OR (a.event LIKE 'agent\\_access.%' AND a.payload->>'result'='refused') \
              OR a.payload::text ILIKE '%failed%')"
        )),
        _ => {}
    }
    if !query.diagnostics {
        filters.push(format!(
            "(a.event<>'http.request' OR {STATUS}>=400 \
              OR (coalesce(a.url,'') NOT ILIKE '%/livewire%' \
                  AND coalesce(a.url,'') NOT ILIKE '%/api/ai/chat/turns/%' \
                  AND coalesce(a.url,'') NOT ILIKE '%/media/assets/%' \
                  AND a.payload::text NOT ILIKE '%default-livewire.update%'))"
        ));
    }
    let filter = filters.join(" AND ");
    let from =
        "FROM base_audit_actions a LEFT JOIN base_audit_action_metadata m ON m.action_id=a.id AND m.partition_month=a.partition_month";
    let direction = if query.descending { "DESC" } else { "ASC" };
    let limit = i64::try_from(query.page_size).map_err(|_| Error::Invalid)?;
    let offset = i64::try_from((query.page - 1).saturating_mul(query.page_size))
        .map_err(|_| Error::Invalid)?;
    let listed = listing(
        client,
        &format!(
            "SELECT count(*) FROM (SELECT 1 {from} WHERE {filter} LIMIT {cap}) counted",
            cap = MAX_COUNT + 1
        ),
        &format!(
            "SELECT a.id,a.actor_type,a.actor_id,a.actor_role,a.impersonator_id,a.system_principal,a.url,a.event,\
                    coalesce(a.payload,'{{}}'::jsonb),a.trace_id,coalesce(m.is_retained,a.is_retained),a.occurred_at,a.agent_self_report,a.client_identity,a.actor_tenant_id,a.agent_permission,\
                    coalesce(a.agent_connection_id, CASE WHEN a.payload->>'agent_connection' ~ '^[1-9][0-9]{{0,17}}$' THEN (a.payload->>'agent_connection')::bigint END) \
             {from} WHERE {filter} ORDER BY a.occurred_at {direction}, a.id {direction} LIMIT ${l} OFFSET ${o}",
            l = params.len() + 1,
            o = params.len() + 2,
        ),
        &params,
        limit,
        offset,
    )
    .await?;
    Ok(ActionPage {
        entries: listed
            .rows
            .iter()
            .map(|row| ActionEntry {
                id: row.get(0),
                actor_type: row.get(1),
                actor_id: row.get(2),
                actor_role: row.get(3),
                impersonator_id: row.get(4),
                system_principal: row.get(5),
                url: row.get(6),
                event: row.get(7),
                payload: row.get(8),
                trace_id: row.get(9),
                is_retained: row.get(10),
                occurred_at: row.get(11),
                agent_self_report: row.get(12),
                client_identity: row.get(13),
                actor_tenant_id: row.get(14),
                agent_permission: row.get(15),
                agent_connection_id: row.get(16),
            })
            .collect(),
        total_entries: listed.total,
        more: listed.more,
        timed_out: listed.timed_out,
    })
}

/// Flips the retention bookmark of one action in this tenant, under a row
/// lock, and returns `(before, after)`; `None` when the tenant has no such
/// action. The recorded `is_retained` bit is evidence and never changes; the
/// bookmark in `base_audit_action_metadata` overrides it. The caller must hold
/// the manage capability and own the transaction.
pub async fn toggle_retained(
    tx: &Transaction<'_>,
    scope: &Scope,
    action_id: i64,
) -> Result<Option<(bool, bool)>> {
    let row = tx
        .query_one(
            "SELECT old_retained,new_retained FROM base_audit_toggle_retained($1,$2)",
            &[&scope.tenant(), &action_id],
        )
        .await?;
    Ok(row.get::<_, Option<bool>>(0).zip(row.get(1)))
}

/// Locks one action of this tenant as [`toggle_retained`] does, so a caller
/// changing several in one transaction can take them in ID order rather than
/// request order, and two such callers never wait on each other's rows.
pub async fn lock_action(tx: &Transaction<'_>, scope: &Scope, action_id: i64) -> Result<()> {
    tx.query_opt(
        "SELECT 1 FROM base_audit_actions WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
        &[&scope.tenant(), &action_id],
    )
    .await?;
    Ok(())
}

/// The tenant's latest mutations on the given record kinds, newest first.
/// Pass registered `bilibi_records::RecordKind` keys so internal machine rows
/// (sessions, settings, queues) stay out of user-facing activity feeds while
/// remaining in `/audit/mutations`.
pub async fn recent_mutations(
    client: &impl GenericClient,
    scope: &Scope,
    kinds: &[&str],
    limit: i64,
) -> Result<Vec<RecentMutation>> {
    if !(1..=200).contains(&limit) {
        return Err(Error::Invalid);
    }
    if kinds.is_empty() {
        return Ok(Vec::new());
    }
    Ok(client
        .query(
            "SELECT id,event,auditable_type,auditable_id,\
             coalesce(nullif(btrim(subject_name),''),nullif(btrim(new_values->>'name'),''),nullif(btrim(old_values->>'name'),''),nullif(btrim(new_values->>'title'),''),nullif(btrim(old_values->>'title'),''),nullif(btrim(new_values->>'label'),''),nullif(btrim(old_values->>'label'),'')),\
             occurred_at FROM base_audit_mutations \
             WHERE tenant_id=$1 AND auditable_type = ANY($2) ORDER BY occurred_at DESC,id DESC LIMIT $3",
            &[&scope.tenant(), &kinds, &limit],
        )
        .await?
        .iter()
        .map(|row| RecentMutation {
            id: row.get(0),
            event: row.get(1),
            auditable_type: row.get(2),
            auditable_id: row.get(3),
            subject_name: row.get(4),
            occurred_at: row.get(5),
        })
        .collect())
}

/// What the Data Mutations screen asks for. Empty strings mean "any".
#[derive(Clone, Debug)]
pub struct MutationQuery {
    pub search: String,
    /// `created`, `updated`, `deleted`, or empty.
    pub event: String,
    /// The record kind as recorded, matched exactly (`document`, not `doc`).
    pub auditable_type: String,
    /// The record ID as recorded, matched exactly: `4` is never `14` or `40`.
    /// It needs `auditable_type`, because an ID alone names a record of every kind.
    pub auditable_id: String,
    /// One of [`ACTOR_TYPES`], or empty.
    pub actor_type: String,
    /// One actor, with `actor_type`; refused without it, as on [`ActionQuery`].
    pub actor_id: Option<i64>,
    /// The period read, `[since, until)` by event time. The default is the
    /// last 30 days.
    pub since: SystemTime,
    pub until: SystemTime,
    /// Newest first, or oldest first. Time is the only order.
    pub descending: bool,
    /// One-based.
    pub page: u64,
    pub page_size: u64,
    /// Resolved actor/subject/kind matches supplied by the caller so search
    /// finds the human names shown on screen.
    pub search_matches: crate::MutationSearchMatches,
}
impl Default for MutationQuery {
    fn default() -> Self {
        let (since, until) = default_period();
        Self {
            search: String::new(),
            event: String::new(),
            auditable_type: String::new(),
            auditable_id: String::new(),
            actor_type: String::new(),
            actor_id: None,
            since,
            until,
            descending: true,
            page: 1,
            page_size: 25,
            search_matches: crate::MutationSearchMatches::default(),
        }
    }
}

/// One recorded mutation as the Audit screens read it. Values are stored as
/// captured; `withheld` names the changed fields whose values
/// [`MutationEntry::withhold`] took out for this reader, so the reader still
/// sees that the record changed.
#[derive(Clone, Debug)]
pub struct MutationEntry {
    pub id: i64,
    pub actor_type: String,
    pub actor_id: i64,
    pub actor_role: Option<String>,
    pub impersonator_id: Option<i64>,
    pub system_principal: Option<String>,
    pub auditable_type: String,
    pub auditable_id: String,
    pub subject_name: Option<String>,
    pub subject_id: Option<String>,
    pub subject_identifier: Option<String>,
    pub source: String,
    pub event: String,
    pub old_values: Value,
    pub new_values: Value,
    pub trace_id: Option<String>,
    /// Self-reporting: the agent's claim about itself, never its identity.
    pub agent_self_report: Option<String>,
    pub client_identity: Option<String>,
    /// The actor's own tenant when it changed this tenant's setup from the
    /// platform operator console (ADR 36).
    pub actor_tenant_id: Option<i64>,
    /// Effective AI Connect permission for a write the person did not approve.
    pub agent_permission: Option<String>,
    /// The durable AI connection ID when an AI bot acted on behalf of the actor.
    pub agent_connection_id: Option<i64>,
    pub occurred_at: SystemTime,
    pub withheld: Vec<String>,
    /// Declared sensitive fields ([`crate::SensitiveFields`]) whose hidden
    /// values differ; each side reads [`crate::MASKED`], empty or erased.
    pub masked: Vec<String>,
}
pub struct MutationPage {
    pub entries: Vec<MutationEntry>,
    /// The matches in the period, counted up to [`MAX_COUNT`].
    pub total_entries: u64,
    /// More than [`MAX_COUNT`] match; only the first that many can be paged.
    pub more: bool,
    /// The read outlasted its statement timeout and returned nothing.
    pub timed_out: bool,
}

impl MutationEntry {
    /// The one place a stored mutation leaves this crate: sensitive values stay here.
    fn from_row(row: &tokio_postgres::Row) -> Self {
        let (mut old_values, mut new_values) = (row.get(13), row.get(14));
        let masked = crate::sensitive::mask(row.get(6), &mut old_values, &mut new_values);
        Self {
            id: row.get(0),
            actor_type: row.get(1),
            actor_id: row.get(2),
            actor_role: row.get(3),
            impersonator_id: row.get(4),
            system_principal: row.get(5),
            auditable_type: row.get(6),
            auditable_id: row.get(7),
            subject_name: row.get(8),
            subject_id: row.get(9),
            subject_identifier: row.get(10),
            source: row.get(11),
            event: row.get(12),
            old_values,
            new_values,
            trace_id: row.get(15),
            occurred_at: row.get(16),
            agent_self_report: row.get(17),
            client_identity: row.get(18),
            actor_tenant_id: row.get(19),
            agent_permission: row.get(20),
            agent_connection_id: row.get(21),
            withheld: Vec::new(),
            masked,
        }
    }

    /// Takes the values of `fields` out of the entry. A field the change touched is named in
    /// `withheld` instead, so a reader still sees that it changed; a field the
    /// change left alone is simply gone. The caller decides the fields from the
    /// record owner's policy; this crate sits below Authz and cannot ask.
    pub fn withhold(&mut self, fields: &HashSet<String>) {
        if fields.is_empty() {
            return;
        }
        let mut withheld: Vec<String> = fields
            .iter()
            .filter(|field| {
                let old = self.old_values.get(field.as_str());
                let new = self.new_values.get(field.as_str());
                (old.is_some() || new.is_some())
                    && (self.event != "updated" || old != new || self.masked.contains(field))
            })
            .cloned()
            .collect();
        withheld.sort();
        for values in [&mut self.old_values, &mut self.new_values] {
            if let Value::Object(object) = values {
                for field in fields {
                    object.remove(field);
                }
            }
        }
        self.masked.retain(|masked| !fields.contains(masked));
        self.withheld = withheld;
    }
}

const MUTATION_COLUMNS: &str =
    "m.id,m.actor_type,m.actor_id,m.actor_role,m.impersonator_id,m.system_principal,\
 m.auditable_type,m.auditable_id,m.subject_name,m.subject_id,m.subject_identifier,m.source,m.event,\
 coalesce(m.old_values,'{}'::jsonb),coalesce(m.new_values,'{}'::jsonb),m.trace_id,m.occurred_at,m.agent_self_report,m.client_identity,m.actor_tenant_id,m.agent_permission,\
 coalesce(m.agent_connection_id, (SELECT (a.payload->>'agent_connection')::bigint FROM base_audit_actions a WHERE m.trace_id IS NOT NULL AND a.tenant_id=m.tenant_id AND a.trace_id=m.trace_id AND a.payload->>'agent_connection' ~ '^[1-9][0-9]{0,17}$' ORDER BY a.id DESC LIMIT 1))";

/// One page of the tenant's mutations in the query's period. An
/// out-of-range page returns no entries with the counted total.
pub async fn list_mutations(
    client: &mut Client,
    scope: &Scope,
    query: &MutationQuery,
) -> Result<MutationPage> {
    let search = query.search.trim();
    check_actor(&query.actor_type, query.actor_id)?;
    if search.len() > MAX_SEARCH
        || query.auditable_type.len() > MAX_EXACT
        || query.auditable_id.len() > MAX_EXACT
        || (!query.auditable_id.is_empty() && query.auditable_type.is_empty())
        || !(query.actor_type.is_empty() || ACTOR_TYPES.contains(&query.actor_type.as_str()))
        || query.page == 0
        || query.page_size == 0
        || query.page_size > MAX_PAGE_SIZE
    {
        return Err(Error::Invalid);
    }
    let tenant = scope.tenant();
    let prepared = (!search.is_empty()).then(|| {
        crate::search::PreparedSearch::new(
            bilibi_database::like_contains(search),
            &query.search_matches,
        )
    });
    let mut filters = vec!["m.tenant_id=$1 AND m.occurred_at>=$2 AND m.occurred_at<$3".to_owned()];
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&tenant, &query.since, &query.until];
    if let Some(prepared) = &prepared {
        prepared.push_filter(&mut filters, &mut params);
    }
    if !query.event.is_empty() {
        params.push(&query.event);
        filters.push(format!("m.event=${}", params.len()));
    }
    // Exact equality on the recorded columns, so the kind-and-ID index serves
    // one record's trail and no other record matches.
    for (column, value) in [
        ("m.auditable_type", &query.auditable_type),
        ("m.auditable_id", &query.auditable_id),
        ("m.actor_type", &query.actor_type),
    ] {
        if !value.is_empty() {
            params.push(value);
            filters.push(format!("{column}=${}", params.len()));
        }
    }
    if let Some(actor_id) = &query.actor_id {
        params.push(actor_id);
        filters.push(format!("m.actor_id=${}", params.len()));
    }
    let filter = filters.join(" AND ");
    let direction = if query.descending { "DESC" } else { "ASC" };
    let limit = i64::try_from(query.page_size).map_err(|_| Error::Invalid)?;
    let offset = i64::try_from((query.page - 1).saturating_mul(query.page_size))
        .map_err(|_| Error::Invalid)?;
    let listed = listing(
        client,
        &format!(
            "SELECT count(*) FROM (SELECT 1 FROM base_audit_mutations m WHERE {filter} LIMIT {cap}) counted",
            cap = MAX_COUNT + 1
        ),
        &format!(
            "SELECT {MUTATION_COLUMNS} FROM base_audit_mutations m WHERE {filter} \
             ORDER BY m.occurred_at {direction}, m.id {direction} LIMIT ${l} OFFSET ${o}",
            l = params.len() + 1,
            o = params.len() + 2,
        ),
        &params,
        limit,
        offset,
    )
    .await?;
    Ok(MutationPage {
        entries: listed.rows.iter().map(MutationEntry::from_row).collect(),
        total_entries: listed.total,
        more: listed.more,
        timed_out: listed.timed_out,
    })
}

/// Which mutations of `kind` [`kinds_history`] counts: those whose values
/// before or after contain the object `holding`, of record `id` when named.
#[derive(Clone, Debug)]
pub struct KindFilter {
    pub kind: String,
    pub id: Option<String>,
    pub holding: Value,
}

/// The latest mutations of any record written under one of `kinds`, newest
/// first: the trail of a whole set of records, such as the company's
/// customisations, where `subject_history` reads one record's. A kind named in
/// `filters` counts only the mutations one of its filters admits; a kind
/// without one counts them all.
pub async fn kinds_history(
    client: &impl GenericClient,
    scope: &Scope,
    kinds: &[String],
    filters: &[KindFilter],
    limit: i64,
) -> Result<Vec<MutationEntry>> {
    if kinds.is_empty() || kinds.iter().any(String::is_empty) || !(1..=200).contains(&limit) {
        return Err(Error::Invalid);
    }
    let filtered: Vec<&str> = filters.iter().map(|filter| filter.kind.as_str()).collect();
    let records: Vec<Option<&str>> = filters.iter().map(|filter| filter.id.as_deref()).collect();
    let contained: Vec<&Value> = filters.iter().map(|filter| &filter.holding).collect();
    Ok(client
        .query(
            &format!(
                "SELECT {MUTATION_COLUMNS} FROM base_audit_mutations m \
                 WHERE m.tenant_id=$1 AND m.auditable_type=ANY($2) \
                 AND (m.auditable_type<>ALL($3::text[]) OR EXISTS (\
                   SELECT 1 FROM unnest($3::text[], $4::jsonb[], $6::text[]) AS f(kind, filter, record) \
                   WHERE f.kind=m.auditable_type AND (f.record IS NULL OR m.auditable_id=f.record) AND (m.old_values @> f.filter OR m.new_values @> f.filter))) \
                 ORDER BY m.occurred_at DESC, m.id DESC LIMIT $5"
            ),
            &[&scope.tenant(), &kinds, &filtered, &contained, &limit, &records],
        )
        .await?
        .iter()
        .map(MutationEntry::from_row)
        .collect())
}

/// The latest mutations of one record, newest first. A record may be known under several
/// kinds (its current one and a legacy one), so `kinds` is a list.
pub async fn subject_history(
    client: &impl GenericClient,
    scope: &Scope,
    kinds: &[String],
    id: &str,
    limit: i64,
) -> Result<Vec<MutationEntry>> {
    if kinds.is_empty() || kinds.iter().any(String::is_empty) || id.is_empty() {
        return Err(Error::Invalid);
    }
    if !(1..=200).contains(&limit) {
        return Err(Error::Invalid);
    }
    Ok(client
        .query(
            &format!(
                "SELECT {MUTATION_COLUMNS} FROM base_audit_mutations m \
                 WHERE m.tenant_id=$1 AND m.auditable_type=ANY($2) AND m.auditable_id=$3 \
                 ORDER BY m.occurred_at DESC, m.id DESC LIMIT $4"
            ),
            &[&scope.tenant(), &kinds, &id, &limit],
        )
        .await?
        .iter()
        .map(MutationEntry::from_row)
        .collect())
}

/// Which of a bounded set of traces have an action of the given event and
/// evidence. Returns only trace IDs, never the action payload.
pub async fn action_traces(
    client: &impl GenericClient,
    scope: &Scope,
    traces: &[&str],
    event: &str,
    evidence: &Value,
) -> Result<BTreeSet<String>> {
    if traces.is_empty() {
        return Ok(BTreeSet::new());
    }
    if traces.len() > 200 || event.is_empty() || !evidence.is_object() {
        return Err(Error::Invalid);
    }
    Ok(client
        .query(
            "SELECT DISTINCT a.trace_id FROM base_audit_actions a \
             WHERE a.tenant_id=$1 AND a.trace_id=ANY($2) AND a.event=$3 AND a.payload @> $4",
            &[&scope.tenant(), &traces, &event, &evidence],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}
