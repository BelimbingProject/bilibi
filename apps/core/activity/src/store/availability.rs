//! Free or busy for a requested interval.
use super::{get, guests, resolve_filing_company};
use crate::{Activities, Response, WriteError, MANAGE, VIEW};
use bilibi_authz::authorize_proof;
use bilibi_database::{Error, Result};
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
        starts_at: Timestamp,
        ends_at: Timestamp,
        users: &[i64],
        except: Option<i64>,
    ) -> Result<Availability> {
        let scope = self.authentication.reprove(client, scope).await?;
        let company = if let Some(id) = except {
            Some(get(client, &scope, id).await?.company_id)
        } else {
            authorize_proof(client, &scope, VIEW).await?;
            None
        };
        authorize_availability(client, &scope, company).await?;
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

    pub(crate) async fn record_availability_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
    ) -> Result<Availability> {
        let scope = self.authentication.reprove(client, scope).await?;
        let activity = get(client, &scope, id).await?;
        if !activity.shape().timed() || activity.is_closed() {
            return Ok(Availability::new());
        }
        authorize_availability(client, &scope, Some(activity.company_id)).await?;
        let (Some(start), Some(end)) = (activity.starts_at, activity.ends_at) else {
            return Err(Error::Invalid);
        };
        let bounds = interval(start, end)?;
        let mut users: Vec<_> = guests(client, &scope, id)
            .await?
            .into_iter()
            .filter(|guest| guest.response != Response::Declined.code())
            .filter_map(|guest| guest.user_id)
            .collect();
        users.push(activity.assignee_user_id);
        let staff = self
            .authentication
            .live_staff(client, &scope, &users)
            .await?;
        busy_accounts(client, &scope, bounds, &staff, Some(id)).await
    }
}

async fn authorize_availability(
    client: &dyn ReadClient,
    scope: &Scope,
    company: Option<i64>,
) -> Result<()> {
    authorize_proof(client, scope, MANAGE).await?;
    resolve_filing_company(client, scope, company, false)
        .await
        .map(|_| ())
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
            "SELECT account, EXISTS (
                SELECT 1 FROM core_activities a
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND a.status='scheduled'
                   AND a.id IS DISTINCT FROM $5 AND a.ends_at > $3 AND a.starts_at < $4
                   AND EXISTS (
                       SELECT 1 FROM core_activity_tags t
                        WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id
                          AND t.code IN ('call','meeting')
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM core_activity_tags t
                        WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id AND t.code='task'
                   )
                   AND (a.assignee_user_id=account OR EXISTS (
                       SELECT 1 FROM core_activity_guests g
                        WHERE g.tenant_id=a.tenant_id AND g.activity_id=a.id
                          AND g.guest_user_id=account AND g.response<>'declined'
                   ))
             ) FROM unnest($2::bigint[]) AS requested(account)",
            &[&scope.tenant(), &users, &start, &end, &except],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}
