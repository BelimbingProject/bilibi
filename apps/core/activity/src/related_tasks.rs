//! Batch inspection of tasks linked to another owner's records (such as Core
//! Document's expiry reminders). Answers link integrity, caller visibility,
//! current assignee, due time and whether alerts can run without leaking
//! private task details to callers who cannot view the task.
use crate::contributions::REMINDER_MINUTES;
use crate::store::{self, time};
use crate::{Reference, Shape};
use bilibi_database::{Error, Result};
use bilibi_schedule::Schedule;
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use std::collections::{BTreeSet, HashMap};

/// How many linked tasks one SQL batch reads at once.
const BATCH: usize = 500;

/// Activity columns that must remain unmasked before returning task details.
const DETAIL_FIELDS: &[&str] = &[
    "id",
    "kind",
    "related_kind",
    "related_id",
    "closed_at",
    "due_at",
    "assignee_user_id",
    "reminder_minutes",
];

/// Current state of one stored related task for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelatedTaskState {
    /// No live (non-deleted) activity exists with this ID.
    Missing,
    /// The activity exists, but is no longer a task or no longer points to the
    /// expected record.
    Unlinked,
    /// A live task still points to the expected record, but the caller cannot
    /// view it under Activity's visibility rules.
    Private,
    /// A live task still points to the expected record and is visible, but one
    /// or more required Activity fields are restricted for the caller.
    Masked,
    /// A live linked task visible to the caller.
    Visible(RelatedTaskDetails),
}

/// Details of a live linked task visible to the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedTaskDetails {
    pub id: i64,
    pub closed: bool,
    pub assignee_user_id: i64,
    pub due_at: Option<Timestamp>,
    /// Effective offsets in minutes before due time; empty means alerts are off
    /// on this task.
    pub reminder_minutes: Vec<i32>,
    /// `true` when both the tenant's reminder sweep can run and this task has
    /// at least one reminder offset.
    pub alerts_can_run: bool,
    /// `true` when the tenant's reminder sweep is disabled or blocked.
    pub site_reminders_off: bool,
}

struct StoredTask {
    id: i64,
    tags: Vec<String>,
    related_kind: Option<String>,
    related_id: Option<String>,
    closed: bool,
    assignee_user_id: i64,
    due_at: Option<Timestamp>,
    reminder_minutes: Option<Vec<i32>>,
}

/// Inspects each `(activity_id, expected_related)` pair in batches on the
/// caller's connection. Returns an entry for every requested `activity_id`.
pub(crate) async fn inspect(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    settings: &Settings,
    schedule: &Schedule,
    items: &[(i64, Reference)],
) -> Result<HashMap<i64, RelatedTaskState>> {
    let mut out = HashMap::with_capacity(items.len());
    if items.is_empty() {
        return Ok(out);
    }

    let restricted = bilibi_authz::fields::restricted_read(client, scope).await?;
    let hidden = bilibi_authz::fields::for_table("activities", &restricted)?;
    let withheld = DETAIL_FIELDS.iter().any(|field| hidden.contains(*field));
    let site_on = schedule
        .runs_here(client, crate::reminders::DEFINITION, scope.tenant())
        .await?;
    let tenant_lead = settings
        .get(client, scope, Target::Tenant, REMINDER_MINUTES)
        .await?
        .value
        .as_i64()
        .and_then(|minutes| i32::try_from(minutes).ok())
        .filter(|minutes| *minutes >= 0)
        .unwrap_or(15);

    let tenant = scope.tenant();
    for chunk in items.chunks(BATCH) {
        let ids: Vec<i64> = chunk
            .iter()
            .map(|(id, _)| *id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let rows = client
            .query(
                "SELECT a.id, a.related_kind, a.related_id, a.closed_at IS NOT NULL AS closed,
                        a.assignee_user_id, a.due_at, a.reminder_minutes,
                        (SELECT array_agg(t.code ORDER BY t.created_at, t.code)
                         FROM core_activity_tags t
                         WHERE t.tenant_id = a.tenant_id AND t.activity_id = a.id) AS tags
                 FROM core_activities a
                 WHERE a.tenant_id = $1 AND a.id = ANY($2) AND a.deleted_at IS NULL",
                &[&tenant, &ids],
            )
            .await?;

        let mut stored = HashMap::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.get("id");
            stored.insert(
                id,
                StoredTask {
                    id,
                    tags: row
                        .get::<_, Option<Vec<String>>>("tags")
                        .unwrap_or_default(),
                    related_kind: row.get("related_kind"),
                    related_id: row.get("related_id"),
                    closed: row.get("closed"),
                    assignee_user_id: row.get("assignee_user_id"),
                    due_at: time(row.get("due_at"))?,
                    reminder_minutes: row.get("reminder_minutes"),
                },
            );
        }

        let mut linked_ids = Vec::new();
        for (id, expected) in chunk {
            match stored.get(id) {
                None => {
                    out.insert(*id, RelatedTaskState::Missing);
                }
                Some(task)
                    if Shape::of(&task.tags) != Shape::Task
                        || task.related_kind.as_deref() != Some(expected.kind.as_str())
                        || task.related_id.as_deref() != Some(expected.id.as_str()) =>
                {
                    out.insert(*id, RelatedTaskState::Unlinked);
                }
                Some(_) => {
                    linked_ids.push(*id);
                }
            }
        }

        if linked_ids.is_empty() {
            continue;
        }
        let readable = store::readable_proof_many(client, scope, &linked_ids).await?;
        for id in linked_ids {
            if !readable.contains(&id) {
                out.insert(id, RelatedTaskState::Private);
                continue;
            }
            if withheld {
                out.insert(id, RelatedTaskState::Masked);
                continue;
            }
            let task = stored.get(&id).ok_or(Error::Internal)?;
            let offsets = task
                .reminder_minutes
                .clone()
                .unwrap_or_else(|| vec![tenant_lead]);
            let alerts_can_run = site_on && !offsets.is_empty();
            out.insert(
                id,
                RelatedTaskState::Visible(RelatedTaskDetails {
                    id: task.id,
                    closed: task.closed,
                    assignee_user_id: task.assignee_user_id,
                    due_at: task.due_at,
                    reminder_minutes: offsets,
                    alerts_can_run,
                    site_reminders_off: !site_on,
                }),
            );
        }
    }

    Ok(out)
}
