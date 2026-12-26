//! A diary check grants no access to the activity record.
use super::{get, guests, resolve_filing_company};
use crate::{Activities, Activity, GuestRow, Response, WriteError, VIEW};
use bilibi_authz::authorize_proof;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ReadClient, Scope};
use jiff::Timestamp;
use std::{collections::BTreeMap, time::SystemTime};

/// Busy time and only the entries the reader may see, by staff account.
pub type Availability = BTreeMap<i64, Diary>;

#[derive(Default)]
pub struct Diary {
    pub busy: bool,
    pub entries: Vec<DiaryEntry>,
}

/// No activity IDs, related records, guests or internal notes cross this boundary.
pub struct DiaryEntry {
    pub title: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    pub location: Option<String>,
    pub meeting_type: Option<String>,
    pub join_url: Option<String>,
    pub description: Option<String>,
    pub direction: Option<String>,
}

impl Activities {
    /// Check explicit staff accounts for a half-open interval. When moving an
    /// activity, only a reader of that activity may exclude it.
    pub async fn availability_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        (starts_at, ends_at): (Timestamp, Timestamp),
        users: &[i64],
        except: Option<i64>,
        company: Option<i64>,
    ) -> Result<Availability> {
        let scope = self.authentication.reprove(client, scope).await?;
        let previous_company = if let Some(id) = except {
            Some(get(client, &scope, id).await?.company_id)
        } else {
            authorize_proof(client, &scope, VIEW).await?;
            None
        };
        let company = authorize_availability(client, &scope, company.or(previous_company)).await?;
        let bounds = interval(starts_at, ends_at)?;
        if users.is_empty() {
            return Err(Error::Invalid);
        }
        let mut users = users.to_vec();
        users.sort_unstable();
        users.dedup();
        let staff = self
            .authentication
            .live_staff(client, &scope, &users)
            .await?;
        if staff != users {
            return Err(Error::Invalid);
        }
        busy_accounts(client, &scope, bounds, &users, except, company).await
    }

    pub(crate) async fn record_with_availability(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
    ) -> Result<(Activity, Vec<GuestRow>, Result<Availability>)> {
        let pooled = db.get_mut_to_read().await?;
        let client: &mut tokio_postgres::Client = pooled;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let scope = self.authentication.reprove(&tx, scope).await?;
        let activity = get(&tx, &scope, id).await?;
        let guests = guests(&tx, &scope, id).await?;
        let availability = self
            .record_availability(&tx, &scope, &activity, &guests)
            .await;
        if matches!(availability, Err(Error::Database(_))) {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok((activity, guests, availability))
    }

    async fn record_availability(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        activity: &Activity,
        guests: &[GuestRow],
    ) -> Result<Availability> {
        if !activity.shape().timed() || activity.is_closed() {
            return Ok(Availability::new());
        }
        let company = authorize_availability(client, scope, Some(activity.company_id)).await?;
        let (Some(start), Some(end)) = (activity.starts_at, activity.ends_at) else {
            return Err(Error::Invalid);
        };
        let bounds = interval(start, end)?;
        let mut users: Vec<_> = guests
            .iter()
            .filter(|guest| guest.response != Response::Declined.code())
            .filter_map(|guest| guest.user_id)
            .collect();
        users.push(activity.assignee_user_id);
        let staff = self
            .authentication
            .live_staff(client, scope, &users)
            .await?;
        busy_accounts(client, scope, bounds, &staff, Some(activity.id), company).await
    }
}

async fn authorize_availability(
    client: &dyn ReadClient,
    scope: &Scope,
    company: Option<i64>,
) -> Result<i64> {
    resolve_filing_company(client, scope, company, false)
        .await
        .map_err(|error| match error {
            WriteError::Access(error) => error,
            _ => Error::Forbidden,
        })
}

fn interval(start: Timestamp, end: Timestamp) -> Result<(SystemTime, SystemTime)> {
    for (label, at) in [("Start", start), ("End", end)] {
        if !at.subsec_nanosecond().unsigned_abs().is_multiple_of(1_000) {
            return Err(Error::refused(format!(
                "{label} time must have microsecond precision or less."
            )));
        }
    }
    if start >= end {
        return Err(Error::refused("End time must be after the start."));
    }
    Ok((start.into(), end.into()))
}

async fn busy_accounts(
    client: &dyn ReadClient,
    scope: &Scope,
    (start, end): (SystemTime, SystemTime),
    users: &[i64],
    except: Option<i64>,
    company: i64,
) -> Result<Availability> {
    if users.is_empty() {
        return Ok(Availability::new());
    }
    // Keep the tenant-wide busy check. Only disclose entries filed at a
    // common workplace. Reduce over *all* participants before projecting to
    // the requested accounts, even if a guest declined or the creator left.
    let rows = client.query(
        "WITH overlapping AS (
            SELECT a.id, a.assignee_user_id, a.created_by, a.shared AND a.company_id=$6 AS shared
              FROM core_activities a
             WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND a.status='scheduled'
               AND a.id IS DISTINCT FROM $5 AND a.ends_at > $3 AND a.starts_at < $4
               AND EXISTS (SELECT 1 FROM core_activity_tags t
                            WHERE t.tenant_id=$1 AND t.activity_id=a.id
                              AND t.code IN ('call','meeting'))
         ), participants AS (
             SELECT id, assignee_user_id AS account, true AS attending FROM overlapping
             UNION ALL
             SELECT id, created_by, false FROM overlapping
             UNION ALL
             SELECT o.id, g.guest_user_id, g.response<>'declined'
               FROM overlapping o JOIN core_activity_guests g ON g.tenant_id=$1 AND g.activity_id=o.id
              WHERE g.guest_user_id IS NOT NULL
         ), busy AS (
             SELECT DISTINCT id, account FROM participants WHERE attending AND account=ANY($2)
         ), colleagues AS (
             SELECT u.id FROM users u
               JOIN user_desks d ON d.tenant_id=u.tenant_id AND d.person_id=u.person_id
               JOIN persons p ON p.tenant_id=d.tenant_id AND p.id=d.person_id
              WHERE u.tenant_id=$1 AND d.company_id=$6 AND p.retired_at IS NULL
                AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL
         ), sharing AS (
             SELECT p.id, min(CASE WHEN c.id IS NULL OR s.is_encrypted THEN 0
                                   WHEN s.id IS NULL OR s.value=to_jsonb('title'::text) THEN 1
                                   WHEN s.value=to_jsonb('full'::text) THEN 2 ELSE 0 END) AS level
               FROM participants p JOIN overlapping o ON o.id=p.id AND o.shared
               LEFT JOIN colleagues c ON c.id=p.account
               LEFT JOIN base_settings s ON s.tenant_id=$1 AND s.scope_type='user'
                    AND s.scope_id=p.account AND s.key=$8
              WHERE EXISTS (SELECT 1 FROM colleagues WHERE id=$7)
                AND EXISTS (SELECT 1 FROM busy WHERE id=p.id)
              GROUP BY p.id
         )
         SELECT b.account, a.subject, a.starts_at, a.ends_at,
                CASE WHEN s.level=2 THEN a.location END,
                CASE WHEN s.level=2 THEN a.meeting_type END,
                CASE WHEN s.level=2 THEN a.join_url END,
                CASE WHEN s.level=2 THEN a.description END,
                CASE WHEN s.level=2 THEN a.direction END
           FROM busy b LEFT JOIN sharing s ON s.id=b.id
           LEFT JOIN core_activities a ON a.tenant_id=$1 AND a.id=b.id AND s.level>0
          ORDER BY b.account, a.starts_at, a.id",
        &[&scope.tenant(), &users, &start, &end, &except, &company, &scope.user(), &crate::diary::KEY],
    ).await?;
    let mut result: Availability = users.iter().map(|&user| (user, Diary::default())).collect();
    for row in rows {
        let diary = result.entry(row.get(0)).or_default();
        diary.busy = true;
        if let Some(title) = row.get(1) {
            diary.entries.push(DiaryEntry {
                title,
                starts_at: super::time(row.get(2))?.ok_or(Error::Internal)?,
                ends_at: super::time(row.get(3))?.ok_or(Error::Internal)?,
                location: row.get(4),
                meeting_type: row.get(5),
                join_url: row.get(6),
                description: row.get(7),
                direction: row.get(8),
            });
        }
    }
    Ok(result)
}
