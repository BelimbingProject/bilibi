//! Diary availability. A missing example is never evidence of a free diary.
use super::{get, reader, time, MINE};
use crate::Activities;
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ReadClient, Scope};
use jiff::Timestamp;
use std::{collections::BTreeMap, time::SystemTime};

/// Every requested staff account occurs once. Only an explicit `None` is free.
#[derive(Debug)]
pub struct Availability {
    pub accounts: BTreeMap<i64, Option<Overlap>>,
    /// First common opening of the same length within 24 hours of the
    /// requested start, when busy. No promise about working hours.
    pub next_start: Option<Timestamp>,
}

/// One example per busy account, clipped to the requested interval.
#[derive(Debug)]
pub struct Overlap {
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    pub title: Option<String>,
    pub more: bool,
}

impl Activities {
    /// Check a half-open interval on the caller's connection. An activity
    /// being rescheduled can be omitted only by a reader of that activity.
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
        let reader = reader(client, &scope).await?;
        if starts_at >= ends_at || users.is_empty() {
            return Err(Error::Invalid);
        }
        if let Some(id) = except {
            get(client, &scope, id).await?;
        }
        let mut users = users.to_vec();
        users.sort_unstable();
        users.dedup();
        for batch in users.chunks(crate::MAX_GUESTS) {
            if self
                .authentication
                .live_staff(client, &scope, batch)
                .await?
                != batch
            {
                return Err(Error::Invalid);
            }
        }

        // Include the next day's diary for the common gap only. The outer
        // join keeps free accounts. Rank examples *within* each account
        // after counting its overlaps, never across the whole selection.
        let sql = format!(
            "WITH requested AS (SELECT unnest($4::bigint[]) AS account),
             slots AS (
                SELECT p.account, a.id, a.starts_at, a.ends_at
                  FROM core_activities a
                  JOIN LATERAL (
                    SELECT a.assignee_user_id AS account
                    UNION
                    SELECT g.guest_user_id FROM core_activity_guests g
                     WHERE g.tenant_id=a.tenant_id AND g.activity_id=a.id
                       AND g.guest_user_id IS NOT NULL AND g.response<>'declined'
                  ) p ON p.account=ANY($4)
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND a.status='scheduled'
                   AND a.id IS DISTINCT FROM $7 AND a.ends_at > $5
                   AND a.starts_at < $6::timestamptz + interval '24 hours'
             ), overlaps_now AS (
                SELECT account, id, count(*) OVER (PARTITION BY account) > 1 AS more,
                       row_number() OVER (PARTITION BY account ORDER BY starts_at,id) AS example
                  FROM slots WHERE starts_at < $6
             ), openings AS (
                SELECT unnest(tstzmultirange(tstzrange($5, $6 + interval '24 hours'))
                         - range_agg(tstzrange(starts_at, ends_at))) AS gap FROM slots
             )
             SELECT r.account, o.more,
                    CASE WHEN a.id IS NOT NULL AND ({oversees} OR {MINE}) THEN a.subject END,
                    greatest(a.starts_at,$5), least(a.ends_at,$6),
                    (SELECT min(lower(gap)) FROM openings WHERE upper(gap)-lower(gap) >= $6-$5)
               FROM requested r
               LEFT JOIN overlaps_now o ON o.account=r.account AND o.example=1
               LEFT JOIN core_activities a ON a.tenant_id=$1 AND a.id=o.id",
            oversees = reader.oversees()
        );
        let rows = client
            .query(
                &sql,
                &[
                    &reader.tenant,
                    &reader.user,
                    &reader.all,
                    &users,
                    &SystemTime::from(starts_at),
                    &SystemTime::from(ends_at),
                    &except,
                ],
            )
            .await?;
        let mut accounts = BTreeMap::new();
        for row in &rows {
            let overlap = match row.get::<_, Option<bool>>(1) {
                None => None,
                Some(more) => Some(Overlap {
                    starts_at: time(row.get(3))?.ok_or(Error::Internal)?,
                    ends_at: time(row.get(4))?.ok_or(Error::Internal)?,
                    title: row.get(2),
                    more,
                }),
            };
            accounts.insert(row.get(0), overlap);
        }
        if !accounts.keys().copied().eq(users) {
            return Err(Error::Internal);
        }
        let next_start = if accounts.values().any(Option::is_some) {
            time(rows[0].get(5))?
        } else {
            None
        };
        Ok(Availability {
            accounts,
            next_start,
        })
    }
}
