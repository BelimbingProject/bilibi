//! Free or busy for a requested interval.
use super::{get, guests, resolve_filing_company};
use crate::{Activities, Activity, GuestRow, Response, WriteError, VIEW};
use bilibi_authz::authorize_company_proof;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ReadClient, Scope};
use jiff::Timestamp;
use std::{collections::BTreeMap, time::SystemTime};

/// Busy flag by eligible staff account.
pub type Availability = BTreeMap<i64, bool>;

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
            None
        };
        let company = authorize_availability(client, &scope, company.or(previous_company)).await?;
        if except.is_none() {
            authorize_company_proof(client, &scope, company, VIEW).await?;
        }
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
        busy_accounts(client, &scope, bounds, &users, except).await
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
        authorize_availability(client, scope, Some(activity.company_id)).await?;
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
        let staff = self.authentication.live_staff(client, scope, &users).await?;
        busy_accounts(client, scope, bounds, &staff, Some(activity.id)).await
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
) -> Result<Availability> {
    if users.is_empty() {
        return Ok(Availability::new());
    }
    let rows = client
        .query(
            "WITH overlapping AS MATERIALIZED (
                SELECT a.id, a.assignee_user_id FROM core_activities a
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND a.status='scheduled'
                   AND a.id IS DISTINCT FROM $5 AND a.ends_at > $3 AND a.starts_at < $4
                   AND EXISTS (
                       SELECT 1 FROM core_activity_tags t
                        WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id
                          AND t.code IN ('call','meeting')
                   )
             ), busy AS (
                 SELECT assignee_user_id AS account FROM overlapping
                  WHERE assignee_user_id=ANY($2)
                 UNION
                 SELECT g.guest_user_id FROM overlapping o
                   JOIN core_activity_guests g ON g.tenant_id=$1 AND g.activity_id=o.id
                  WHERE g.guest_user_id=ANY($2) AND g.response<>'declined'
             )
             SELECT requested.account, busy.account IS NOT NULL
               FROM unnest($2::bigint[]) AS requested(account)
               LEFT JOIN busy USING (account)",
            &[&scope.tenant(), &users, &start, &end, &except],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}
