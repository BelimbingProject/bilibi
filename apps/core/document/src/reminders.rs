//! Expiry renewal reminders: one private Core Activity task per document that
//! has an expiry date, due the tenant's lead time before it
//! (`core.document.expiry_reminder_days`) at 09:00 in the current company's
//! time zone. Core Activity's own sweep rings the assignee's bell and
//! optionally emails; there is no second reminder system.
//!
//! The task names no document and no date ("Document <id> expiry"), so a bell
//! or email discloses nothing to someone who has lost access. Document reads
//! ask Activity in batches for link integrity, current assignee, due time and
//! whether alerts can run, and verify the owner still holds active access to
//! the document. `core.document.reminder.set` creates or hands over the task
//! atomically without granting document access or retaining old guests.
use crate::store::{self, On, Store};
use crate::{Document, FieldError, WriteError, WriteResult, MANAGE, RECORD};
use bilibi_activity::{
    Common, Draft, EventInput, Reference, RelatedTaskDetails, RelatedTaskState, Shape,
};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_settings::Target;
use bilibi_tenancy::{ReadClient, Scope};
use jiff::{civil::Date, Span, Timestamp};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// The tenant's lead time in days.
pub const REMINDER_DAYS: &str = "core.document.expiry_reminder_days";
const DEFAULT_DAYS: i64 = 14;

/// Stored skip reason when the caller lacked `core.activity.manage`.
pub const REASON_NO_ACTIVITY_ACCESS: &str = "no_activity_access";
/// Stored skip reason when a system principal filed or updated the date.
pub const REASON_SYSTEM_FILER: &str = "system_filer";
/// Stored skip reason when the assignee could not be given a task.
pub const REASON_ASSIGNEE_INELIGIBLE: &str = "assignee_ineligible";
/// Stored or live reason when the reminder owner lost document access.
pub const REASON_ACCESS_ENDED: &str = "access_ended";
/// Live stale reason when the linked Activity task was deleted or missing.
pub const REASON_TASK_MISSING: &str = "task_missing";
/// Live stale reason when the linked Activity is no longer a task for this document.
pub const REASON_TASK_UNLINKED: &str = "task_unlinked";

/// Resolved renewal reminder status, shared across the document page, list,
/// Needs a reminder filter and AI operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReminderStatus {
    /// Document has no expiry date.
    None,
    /// Document has an expiry date and no recorded task.
    Missing,
    /// Live open linked task visible to the reader, whose assignee still has access.
    Active,
    /// Live completed linked task visible to the reader.
    Completed,
    /// Recorded task is missing, unlinked, or its owner lost document access.
    Stale,
    /// Live linked task held privately by another person (shown to managers).
    Private,
    /// Reader cannot inspect the linked task (non-manager or masked fields).
    Unavailable,
}

impl ReminderStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Missing => "missing",
            Self::Active => "open",
            Self::Completed => "closed",
            Self::Stale => "stale",
            Self::Private => "private",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn needs_reminder(self) -> bool {
        matches!(self, Self::Missing | Self::Stale)
    }
}

/// Resolved renewal reminder summary for one document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpiryReminder {
    pub status: ReminderStatus,
    pub reason: Option<String>,
    pub activity_id: Option<i64>,
    pub assignee_user_id: Option<i64>,
    pub due_at: Option<Timestamp>,
    pub reminder_minutes: Vec<i32>,
    pub alerts_can_run: bool,
    pub site_reminders_off: bool,
}

impl ExpiryReminder {
    pub fn none() -> Self {
        Self {
            status: ReminderStatus::None,
            reason: None,
            activity_id: None,
            assignee_user_id: None,
            due_at: None,
            reminder_minutes: Vec::new(),
            alerts_can_run: false,
            site_reminders_off: false,
        }
    }

    pub fn to_json(&self) -> Value {
        match self.status {
            ReminderStatus::None => Value::Null,
            ReminderStatus::Missing | ReminderStatus::Stale => {
                let mut value = json!({"status": self.status.code()});
                if let Some(reason) = &self.reason {
                    value["reason"] = json!(reason);
                }
                value
            }
            ReminderStatus::Private | ReminderStatus::Unavailable => {
                json!({"status": self.status.code()})
            }
            ReminderStatus::Active | ReminderStatus::Completed => json!({
                "status": self.status.code(),
                "activity_id": self.activity_id,
                "assignee_user_id": self.assignee_user_id,
                "due_at": self.due_at.map(|time| time.to_string()),
                "reminder_minutes": self.reminder_minutes,
                "alerts_can_run": self.alerts_can_run,
                "site_reminders_off": self.site_reminders_off,
            }),
        }
    }
}

/// Preview of what a document create or update would do to its expiry reminder.
#[derive(Clone, Debug)]
pub struct ReminderPlan {
    pub action: &'static str,
    pub assignee_user_id: Option<i64>,
    pub due_at: Option<Timestamp>,
    pub reason: Option<&'static str>,
    pub alerts_can_run: Option<bool>,
    pub site_reminders_off: Option<bool>,
}

impl ReminderPlan {
    pub fn to_json(&self) -> Value {
        let mut value = json!({"action": self.action});
        if let Some(assignee) = self.assignee_user_id {
            value["assignee_user_id"] = json!(assignee);
        }
        if let Some(due_at) = self.due_at {
            value["due_at"] = json!(due_at.to_string());
        }
        if let Some(reason) = self.reason {
            value["reason"] = json!(reason);
        }
        if let Some(alerts) = self.alerts_can_run {
            value["alerts_can_run"] = json!(alerts);
        }
        if let Some(off) = self.site_reminders_off {
            value["site_reminders_off"] = json!(off);
        }
        value
    }
}

/// Preview of `core.document.reminder.set`.
#[derive(Clone, Debug)]
pub struct SetReminderPlan {
    pub document: Document,
    pub assignee_user_id: i64,
    pub due_at: Timestamp,
    pub replaces_existing: bool,
    pub alerts_can_run: Option<bool>,
    pub site_reminders_off: Option<bool>,
}

/// Lightweight projection of a document for batch reminder resolution.
struct Candidate {
    id: i64,
    expires_on: Option<Date>,
    expiry_activity_id: Option<i64>,
    expiry_user_id: Option<i64>,
    expiry_reminder_reason: Option<String>,
}

fn known_eligibility_failure(error: &bilibi_activity::WriteError) -> bool {
    matches!(
        error,
        bilibi_activity::WriteError::Forbidden
            | bilibi_activity::WriteError::Invalid(_)
            | bilibi_activity::WriteError::Access(
                Error::Forbidden | Error::NotFound | Error::Refused(_)
            )
    )
}

fn map_activity_write_error(error: bilibi_activity::WriteError) -> WriteError {
    match error {
        bilibi_activity::WriteError::Forbidden => WriteError::Forbidden,
        bilibi_activity::WriteError::NotFound => WriteError::NotFound,
        bilibi_activity::WriteError::Stale => WriteError::Stale,
        bilibi_activity::WriteError::Invalid(errors) => WriteError::Invalid(
            errors
                .into_iter()
                .map(|err| {
                    let field = if err.field == "assignee" {
                        "assignee_user_id"
                    } else {
                        "reminder"
                    };
                    FieldError::new(field, err.message)
                })
                .collect(),
        ),
        bilibi_activity::WriteError::Access(error) => WriteError::Access(error),
        error => {
            bilibi_module_registry::server_log!(
                Error,
                "error: expiry reminder activity write failed: {error}"
            );
            WriteError::Access(Error::Internal)
        }
    }
}

struct StoredReminder<'a> {
    activity: Option<i64>,
    user: Option<i64>,
    reason: Option<&'a str>,
    bump_version: bool,
}

impl Store<'_> {
    async fn reminder_due(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        expires_on: Date,
    ) -> Result<Timestamp> {
        let days = self
            .settings
            .get(client, scope, Target::Tenant, REMINDER_DAYS)
            .await?
            .value
            .as_i64()
            .unwrap_or(DEFAULT_DAYS)
            .clamp(0, 365);
        let zone = bilibi_datetime::company_zone(client, scope, scope.current_company()).await?;
        let lead = expires_on
            .checked_sub(Span::new().days(days))
            .map_err(|_| Error::Internal)?;
        Ok(lead
            .at(9, 0, 0, 0)
            .to_zoned(zone)
            .map_err(|_| Error::Internal)?
            .timestamp())
    }

    async fn alert_readiness(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<(Option<bool>, Option<bool>)> {
        let offsets = self.activities.new_task_offsets_on(client, scope).await?;
        let site_on = match client.connection() {
            Some(conn) => Some(
                self.activities
                    .site_reminders_on(conn, scope.tenant())
                    .await?,
            ),
            None => None,
        };
        let alerts = site_on.map(|on| on && !offsets.is_empty());
        let site_off = site_on.map(|on| !on);
        Ok((alerts, site_off))
    }

    async fn has_active_view_access(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        document: i64,
        user: i64,
        lock: bool,
    ) -> Result<bool> {
        let suffix = if lock { " FOR SHARE" } else { "" };
        Ok(client
            .query_opt(
                &format!(
                    "SELECT 1 FROM core_document_access
                     WHERE tenant_id=$1 AND document_id=$2 AND user_id=$3
                       AND can_view AND (expires_at IS NULL OR expires_at > now()){suffix}"
                ),
                &[&scope.tenant(), &document, &user],
            )
            .await?
            .is_some())
    }

    /// Batch-resolves renewal reminder states for `documents` on the caller's
    /// connection, using one Activity batch query and batched document access
    /// checks.
    pub(crate) async fn resolve_reminders_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        documents: &[Document],
    ) -> Result<HashMap<i64, ExpiryReminder>> {
        let candidates: Vec<Candidate> = documents
            .iter()
            .map(|d| Candidate {
                id: d.id,
                expires_on: d.expires_on,
                expiry_activity_id: d.expiry_activity_id,
                expiry_user_id: d.expiry_user_id,
                expiry_reminder_reason: d.expiry_reminder_reason.clone(),
            })
            .collect();
        self.resolve_candidates(client, scope, &candidates).await
    }

    /// Visible document IDs that currently need a renewal reminder (have an
    /// expiry date and status is `missing` or `stale`).
    pub(crate) async fn needs_reminder_ids_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<i64>> {
        let reader = store::reader(client, scope).await?;
        let rows = client
            .query(
                "SELECT d.id, d.expires_on::text AS expires_on, d.expiry_activity_id, d.expiry_user_id, d.expiry_reminder_reason
                 FROM core_documents d
                 WHERE d.tenant_id = $1 AND d.deleting_at IS NULL AND d.expires_on IS NOT NULL
                   AND EXISTS (SELECT 1 FROM core_document_access a
                               WHERE a.tenant_id = d.tenant_id AND a.document_id = d.id
                                 AND a.can_view AND (a.expires_at IS NULL OR a.expires_at > now())
                                 AND a.user_id = $2)",
                &[&reader.tenant, &reader.user],
            )
            .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let expires_str: Option<String> = row.get("expires_on");
            let expires_on = expires_str
                .map(|s| s.parse::<Date>().map_err(|_| Error::Internal))
                .transpose()?;
            candidates.push(Candidate {
                id: row.get("id"),
                expires_on,
                expiry_activity_id: row.get("expiry_activity_id"),
                expiry_user_id: row.get("expiry_user_id"),
                expiry_reminder_reason: row.get("expiry_reminder_reason"),
            });
        }
        let resolved = self.resolve_candidates(client, scope, &candidates).await?;
        Ok(candidates
            .into_iter()
            .filter(|c| {
                resolved
                    .get(&c.id)
                    .is_some_and(|r| r.status.needs_reminder())
            })
            .map(|c| c.id)
            .collect())
    }

    async fn resolve_candidates(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        candidates: &[Candidate],
    ) -> Result<HashMap<i64, ExpiryReminder>> {
        let mut out = HashMap::with_capacity(candidates.len());
        if candidates.is_empty() {
            return Ok(out);
        }

        let mut with_tasks: Vec<&Candidate> = Vec::new();
        let mut task_items: Vec<(i64, Reference)> = Vec::new();
        for candidate in candidates {
            match (candidate.expires_on, candidate.expiry_activity_id) {
                (None, _) => {
                    out.insert(candidate.id, ExpiryReminder::none());
                }
                (Some(_), None) => {
                    out.insert(
                        candidate.id,
                        ExpiryReminder {
                            status: ReminderStatus::Missing,
                            reason: candidate.expiry_reminder_reason.clone(),
                            activity_id: None,
                            assignee_user_id: None,
                            due_at: None,
                            reminder_minutes: Vec::new(),
                            alerts_can_run: false,
                            site_reminders_off: false,
                        },
                    );
                }
                (Some(_), Some(task_id)) => {
                    with_tasks.push(candidate);
                    task_items.push((task_id, Reference::new(RECORD, candidate.id.to_string())));
                }
            }
        }
        if with_tasks.is_empty() {
            return Ok(out);
        }

        let task_states = self
            .activities
            .related_tasks_on(client, scope, &task_items)
            .await?;

        // Check in one batch which documents the reader can manage (for
        // Private vs Unavailable), and which (document_id, owner_user_id) pairs
        // still hold active view access.
        let doc_ids: Vec<i64> = with_tasks.iter().map(|c| c.id).collect();
        let can_manage_docs = if scope.principal().is_none() {
            crate::library::granted(client, scope, &doc_ids, "manage").await?
        } else {
            HashSet::new()
        };

        let mut access_doc_ids: Vec<i64> = Vec::new();
        let mut access_user_ids: Vec<i64> = Vec::new();
        for candidate in &with_tasks {
            if let Some(owner) = candidate.expiry_user_id {
                access_doc_ids.push(candidate.id);
                access_user_ids.push(owner);
            }
            if let Some(RelatedTaskState::Visible(details)) = candidate
                .expiry_activity_id
                .and_then(|id| task_states.get(&id))
            {
                if candidate.expiry_user_id != Some(details.assignee_user_id) {
                    access_doc_ids.push(candidate.id);
                    access_user_ids.push(details.assignee_user_id);
                }
            }
        }
        let active_access: HashSet<(i64, i64)> = if access_doc_ids.is_empty() {
            HashSet::new()
        } else {
            client
                .query(
                    "SELECT a.document_id, a.user_id
                     FROM core_document_access a
                     JOIN unnest($2::bigint[], $3::bigint[]) AS q(document_id, user_id)
                       ON a.document_id = q.document_id AND a.user_id = q.user_id
                     WHERE a.tenant_id = $1
                       AND a.can_view
                       AND (a.expires_at IS NULL OR a.expires_at > now())",
                    &[&scope.tenant(), &access_doc_ids, &access_user_ids],
                )
                .await?
                .into_iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect()
        };

        for candidate in with_tasks {
            let task_id = candidate.expiry_activity_id.ok_or(Error::Internal)?;
            let state = task_states
                .get(&task_id)
                .unwrap_or(&RelatedTaskState::Missing);
            let reminder = match state {
                RelatedTaskState::Missing => stale(REASON_TASK_MISSING),
                RelatedTaskState::Unlinked => stale(REASON_TASK_UNLINKED),
                RelatedTaskState::Masked => ExpiryReminder {
                    status: ReminderStatus::Unavailable,
                    ..ExpiryReminder::none()
                },
                RelatedTaskState::Private => {
                    let owner_lost_access = candidate
                        .expiry_user_id
                        .is_some_and(|owner| !active_access.contains(&(candidate.id, owner)));
                    if owner_lost_access {
                        stale(REASON_ACCESS_ENDED)
                    } else if can_manage_docs.contains(&candidate.id) {
                        ExpiryReminder {
                            status: ReminderStatus::Private,
                            ..ExpiryReminder::none()
                        }
                    } else {
                        ExpiryReminder {
                            status: ReminderStatus::Unavailable,
                            ..ExpiryReminder::none()
                        }
                    }
                }
                RelatedTaskState::Visible(RelatedTaskDetails {
                    id,
                    closed,
                    assignee_user_id,
                    due_at,
                    reminder_minutes,
                    alerts_can_run,
                    site_reminders_off,
                }) => {
                    if *closed {
                        ExpiryReminder {
                            status: ReminderStatus::Completed,
                            reason: None,
                            activity_id: Some(*id),
                            assignee_user_id: Some(*assignee_user_id),
                            due_at: *due_at,
                            reminder_minutes: reminder_minutes.clone(),
                            alerts_can_run: *alerts_can_run,
                            site_reminders_off: *site_reminders_off,
                        }
                    } else if !active_access.contains(&(candidate.id, *assignee_user_id)) {
                        stale(REASON_ACCESS_ENDED)
                    } else {
                        ExpiryReminder {
                            status: ReminderStatus::Active,
                            reason: None,
                            activity_id: Some(*id),
                            assignee_user_id: Some(*assignee_user_id),
                            due_at: *due_at,
                            reminder_minutes: reminder_minutes.clone(),
                            alerts_can_run: *alerts_can_run,
                            site_reminders_off: *site_reminders_off,
                        }
                    }
                }
            };
            out.insert(candidate.id, reminder);
        }

        Ok(out)
    }

    async fn is_live_reminder_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        document_id: i64,
        task_id: i64,
        owner: Option<i64>,
    ) -> Result<bool> {
        let items = [(task_id, Reference::new(RECORD, document_id.to_string()))];
        let states = self
            .activities
            .related_tasks_on(client, scope, &items)
            .await?;
        match states.get(&task_id) {
            Some(RelatedTaskState::Visible(details)) => {
                if details.closed {
                    return Ok(true);
                }
                self.has_active_view_access(
                    client,
                    scope,
                    document_id,
                    details.assignee_user_id,
                    false,
                )
                .await
            }
            Some(RelatedTaskState::Private | RelatedTaskState::Masked) => match owner {
                Some(user) => {
                    self.has_active_view_access(client, scope, document_id, user, false)
                        .await
                }
                None => Ok(true),
            },
            _ => Ok(false),
        }
    }

    /// Describes what a document create or update would do to its expiry
    /// reminder without writing anything.
    pub(crate) async fn preview_expiry_plan(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        before: Option<&Document>,
        after_expires_on: Option<Date>,
        explicit_date_in_patch: bool,
    ) -> Result<Option<ReminderPlan>> {
        let before_expires = before.and_then(|d| d.expires_on);
        let before_activity = before.and_then(|d| d.expiry_activity_id);
        let before_owner = before.and_then(|d| d.expiry_user_id);
        let date_changed = before_expires != after_expires_on;

        let Some(expires_on) = after_expires_on else {
            return Ok(if before_activity.is_some() || before_expires.is_some() {
                Some(ReminderPlan {
                    action: "clear",
                    assignee_user_id: None,
                    due_at: None,
                    reason: None,
                    alerts_can_run: None,
                    site_reminders_off: None,
                })
            } else {
                None
            });
        };

        if !date_changed && !explicit_date_in_patch {
            return Ok(Some(ReminderPlan {
                action: "keep",
                assignee_user_id: before_owner,
                due_at: None,
                reason: None,
                alerts_can_run: None,
                site_reminders_off: None,
            }));
        }

        if !date_changed && before_activity.is_some() {
            if let (Some(conn), Some(doc), Some(task_id)) =
                (client.connection(), before, before_activity)
            {
                if self
                    .is_live_reminder_on(conn, scope, doc.id, task_id, before_owner)
                    .await?
                {
                    return Ok(Some(ReminderPlan {
                        action: "keep",
                        assignee_user_id: before_owner,
                        due_at: None,
                        reason: None,
                        alerts_can_run: None,
                        site_reminders_off: None,
                    }));
                }
            }
        }

        if scope.principal().is_some() {
            return Ok(Some(ReminderPlan {
                action: "skip",
                assignee_user_id: None,
                due_at: None,
                reason: Some(REASON_SYSTEM_FILER),
                alerts_can_run: None,
                site_reminders_off: None,
            }));
        }
        if !bilibi_authz::holds_proof(client, scope, bilibi_activity::MANAGE).await? {
            return Ok(Some(ReminderPlan {
                action: "skip",
                assignee_user_id: None,
                due_at: None,
                reason: Some(REASON_NO_ACTIVITY_ACCESS),
                alerts_can_run: None,
                site_reminders_off: None,
            }));
        }

        let assignee = match (date_changed, before, before_owner) {
            (true, Some(doc), Some(owner)) if owner != scope.user() => {
                if self
                    .has_active_view_access(client, scope, doc.id, owner, false)
                    .await?
                    && self.active_account(client, scope, owner).await?
                {
                    owner
                } else {
                    scope.user()
                }
            }
            _ => scope.user(),
        };
        let due_at = self.reminder_due(client, scope, expires_on).await?;
        let (alerts_can_run, site_reminders_off) = self.alert_readiness(client, scope).await?;
        let action = if before_activity.is_some() {
            "replace"
        } else {
            "create"
        };
        Ok(Some(ReminderPlan {
            action,
            assignee_user_id: Some(assignee),
            due_at: Some(due_at),
            reason: None,
            alerts_can_run,
            site_reminders_off,
        }))
    }

    async fn create_reminder_task(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document_id: i64,
        due: Timestamp,
        assignee: i64,
    ) -> bilibi_activity::WriteResult<bilibi_activity::Activity> {
        let input = EventInput {
            common: Common {
                related: Some(Reference::new(RECORD, document_id.to_string())),
                title: format!("Document {document_id} expiry"),
                description: Some("Open the related document to renew or replace it.".to_owned()),
                tags: vec![Shape::Task.tag()],
                assignee: Some(assignee),
                shared: false,
                ..Common::default()
            },
            due_at: Some(due),
            ..EventInput::default()
        };
        self.activities
            .create(tx, scope, &Draft::event(&input))
            .await
    }

    /// Replaces or creates the reminder of `document` after its expiry date
    /// changed or was retried: removes obsolete tasks, preserves completed or
    /// live tasks on same-date retries, keeps the existing eligible owner on
    /// date corrections, records a skip reason for known eligibility failures,
    /// and rolls back on database or audit errors.
    pub(crate) async fn refresh_reminder(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document: &Document,
        previous_activity: Option<i64>,
        previous_owner: Option<i64>,
        date_changed: bool,
    ) -> WriteResult<Document> {
        let Some(expires_on) = document.expires_on else {
            if let Some(id) = previous_activity {
                self.remove_reminder(tx, scope, document.id, id).await?;
            }
            return self
                .store_reminder(
                    tx,
                    scope,
                    document,
                    StoredReminder {
                        activity: None,
                        user: None,
                        reason: None,
                        bump_version: false,
                    },
                )
                .await;
        };

        if !date_changed {
            if let Some(task_id) = previous_activity {
                if self
                    .is_live_reminder_on(tx.sql(), scope, document.id, task_id, previous_owner)
                    .await?
                {
                    return Ok(document.clone());
                }
            }
        }

        if let Some(id) = previous_activity {
            self.remove_reminder(tx, scope, document.id, id).await?;
        }

        if scope.principal().is_some() {
            return self
                .store_reminder(
                    tx,
                    scope,
                    document,
                    StoredReminder {
                        activity: None,
                        user: None,
                        reason: Some(REASON_SYSTEM_FILER),
                        bump_version: false,
                    },
                )
                .await;
        }
        if !bilibi_authz::holds_proof(tx.sql(), scope, bilibi_activity::MANAGE).await? {
            return self
                .store_reminder(
                    tx,
                    scope,
                    document,
                    StoredReminder {
                        activity: None,
                        user: None,
                        reason: Some(REASON_NO_ACTIVITY_ACCESS),
                        bump_version: false,
                    },
                )
                .await;
        }

        let due = self.reminder_due(tx.sql(), scope, expires_on).await?;

        let mut preferred_owner = None;
        if date_changed {
            if let Some(owner) = previous_owner.filter(|owner| *owner != scope.user()) {
                if self
                    .has_active_view_access(tx.sql(), scope, document.id, owner, false)
                    .await?
                    && self.active_account(tx.sql(), scope, owner).await?
                {
                    preferred_owner = Some(owner);
                }
            }
        }

        let mut created: Option<(i64, i64)> = None;
        if let Some(owner) = preferred_owner {
            match self
                .create_reminder_task(tx, scope, document.id, due, owner)
                .await
            {
                Ok(task) => created = Some((task.id, owner)),
                Err(error) if known_eligibility_failure(&error) => {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "warning: expiry reminder of document {} could not keep owner {}: {error}",
                        document.id,
                        owner
                    );
                }
                Err(error) => return Err(map_activity_write_error(error)),
            }
        }

        if created.is_none() {
            match self
                .create_reminder_task(tx, scope, document.id, due, scope.user())
                .await
            {
                Ok(task) => created = Some((task.id, scope.user())),
                Err(error) if known_eligibility_failure(&error) => {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "warning: the expiry reminder of document {} was not created: {error}",
                        document.id
                    );
                }
                Err(error) => return Err(map_activity_write_error(error)),
            }
        }

        let (activity, user, reason) = match created {
            Some((task_id, owner)) => (Some(task_id), Some(owner), None),
            None => (None, None, Some(REASON_ASSIGNEE_INELIGIBLE)),
        };
        self.store_reminder(
            tx,
            scope,
            document,
            StoredReminder {
                activity,
                user,
                reason,
                bump_version: false,
            },
        )
        .await
    }

    async fn check_set_reminder(
        &self,
        on: On<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        assignee_user_id: Option<i64>,
    ) -> WriteResult<(Document, i64, Timestamp)> {
        let document = self.editable(on, scope, id, Some(version), MANAGE).await?;
        if scope.principal().is_some() {
            return Err(WriteError::Forbidden);
        }
        let Some(expires_on) = document.expires_on else {
            return Err(WriteError::field("expires_on", "set an expiry date first"));
        };
        let client = on.client();
        if !bilibi_authz::holds_proof(client, scope, bilibi_activity::MANAGE).await? {
            return Err(WriteError::Forbidden);
        }
        let assignee = assignee_user_id.unwrap_or(scope.user());
        if !(assignee > 0 && self.active_account(client, scope, assignee).await?) {
            return Err(WriteError::field(
                "assignee_user_id",
                "choose an active staff account",
            ));
        }
        if !self
            .has_active_view_access(client, scope, document.id, assignee, on.locks())
            .await?
        {
            return Err(WriteError::field(
                "assignee_user_id",
                "does not have access to this document; share it with them first",
            ));
        }
        let due = self.reminder_due(client, scope, expires_on).await?;
        Ok((document, assignee, due))
    }

    pub(crate) async fn preview_set_reminder(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        assignee_user_id: Option<i64>,
    ) -> WriteResult<SetReminderPlan> {
        let (document, assignee, due_at) = self
            .check_set_reminder(On::Preview(client), scope, id, version, assignee_user_id)
            .await?;
        let (alerts_can_run, site_reminders_off) = self.alert_readiness(client, scope).await?;
        let replaces_existing = document.expiry_activity_id.is_some();
        Ok(SetReminderPlan {
            document,
            assignee_user_id: assignee,
            due_at,
            replaces_existing,
            alerts_can_run,
            site_reminders_off,
        })
    }

    /// Creates or hands over the document's renewal reminder atomically under
    /// the document lock and version fence, without granting access or keeping
    /// guests from any earlier task.
    pub(crate) async fn set_reminder(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        assignee_user_id: Option<i64>,
    ) -> WriteResult<Document> {
        let (document, assignee, due) = self
            .check_set_reminder(On::Commit(tx.sql()), scope, id, version, assignee_user_id)
            .await?;
        if let Some(previous) = document.expiry_activity_id {
            self.remove_reminder(tx, scope, document.id, previous)
                .await?;
        }
        let task = self
            .create_reminder_task(tx, scope, document.id, due, assignee)
            .await
            .map_err(map_activity_write_error)?;
        self.store_reminder(
            tx,
            scope,
            &document,
            StoredReminder {
                activity: Some(task.id),
                user: Some(assignee),
                reason: None,
                bump_version: true,
            },
        )
        .await
    }

    /// Records the reminder task, owner and skip reason on the document, audited.
    async fn store_reminder(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document: &Document,
        stored: StoredReminder<'_>,
    ) -> WriteResult<Document> {
        let StoredReminder {
            activity,
            user,
            reason,
            bump_version,
        } = stored;
        let reason = reason.map(str::to_owned);
        if !bump_version
            && activity == document.expiry_activity_id
            && user == document.expiry_user_id
            && reason == document.expiry_reminder_reason
        {
            return Ok(document.clone());
        }
        let (tenant, id, version) = (scope.tenant(), document.id, document.version);
        let before = document.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = if bump_version {
                    sql.query_opt(
                        &format!(
                            "UPDATE core_documents d
                             SET expiry_activity_id=$3, expiry_user_id=$4, expiry_reminder_reason=$5,
                                 version=d.version+1, updated_at=now()
                             WHERE d.tenant_id=$1 AND d.id=$2 AND d.version=$6
                             RETURNING {}",
                            crate::store::COLUMNS
                        ),
                        &[&tenant, &id, &activity, &user, &reason, &version],
                    )
                    .await?
                    .ok_or(Error::Conflict)?
                } else {
                    sql.query_one(
                        &format!(
                            "UPDATE core_documents d
                             SET expiry_activity_id=$3, expiry_user_id=$4, expiry_reminder_reason=$5
                             WHERE d.tenant_id=$1 AND d.id=$2
                             RETURNING {}",
                            crate::store::COLUMNS
                        ),
                        &[&tenant, &id, &activity, &user, &reason],
                    )
                    .await?
                };
                let after = crate::store::from_row(&row)?;
                let change = Change {
                    kind: RECORD.into(),
                    id,
                    old: crate::store::audit_values(&before),
                    new: crate::store::audit_values(&after),
                };
                Ok((after, vec![change]))
            })
        })
        .await
        .map_err(crate::store::write_error)
    }

    /// Removes task `task` of `document`, whoever owns it.
    pub(crate) async fn remove_reminder(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document: i64,
        task: i64,
    ) -> WriteResult<()> {
        self.activities
            .delete_related(tx, scope, task, &Reference::new(RECORD, document.to_string()))
            .await
            .map_err(|error| match error {
                bilibi_activity::WriteError::Stale => WriteError::Stale,
                bilibi_activity::WriteError::Access(error) => WriteError::Access(error),
                error => {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: the expiry reminder of document {document} could not be removed: {error}"
                    );
                    WriteError::Access(Error::Internal)
                }
            })
    }

    /// Removes the document's reminder when `user` is the person it belongs
    /// to, before that person's access to the document goes: a task that
    /// outlives its owner's access would still ring their bell.
    pub(crate) async fn drop_reminder_of(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document: &Document,
        user: i64,
    ) -> WriteResult<()> {
        if document.expiry_user_id != Some(user) {
            return Ok(());
        }
        if let Some(task) = document.expiry_activity_id {
            self.remove_reminder(tx, scope, document.id, task).await?;
        }
        let reason = document.expires_on.map(|_| REASON_ACCESS_ENDED);
        self.store_reminder(
            tx,
            scope,
            document,
            StoredReminder {
                activity: None,
                user: None,
                reason,
                bump_version: false,
            },
        )
        .await?;
        Ok(())
    }
}

fn stale(reason: &str) -> ExpiryReminder {
    ExpiryReminder {
        status: ReminderStatus::Stale,
        reason: Some(reason.to_owned()),
        ..ExpiryReminder::none()
    }
}
