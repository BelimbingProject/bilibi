//! Abuse counts: the requests of a subject's hour that took no place (a
//! filled trap field, too fast a form, a busy hour, an expired ticket). A
//! server holds them here and writes them at most once a minute per subject;
//! the counts are audited as `system · public-site`, and old hours are
//! removed in batches by later writes.
use crate::{
    actions::{now, PRINCIPAL, PRUNE_BATCH},
    Public,
};
use bilibi_database::{Change, Context, Db, Result};
use serde_json::json;
use std::collections::HashMap;

/// Abuse counts are kept this long, then removed by later writes in batches.
pub(crate) const COUNT_DAYS: i32 = 30;
/// The audit kind of an hour of abuse counts.
pub(crate) const ABUSE_KIND: &str = "public.abuse";

/// Abuse counts one server holds for a subject's hour until it writes them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub trap: i32,
    pub too_fast: i32,
    pub busy: i32,
    pub expired: i32,
}
impl Tally {
    fn empty(&self) -> bool {
        *self == Tally::default()
    }
}

/// The reason one request that took no place is counted.
#[derive(Clone, Copy)]
pub(crate) enum Abuse {
    Trap,
    TooFast,
    Busy,
    Expired,
}

pub(crate) type Tallies = HashMap<(i64, String, String), (i64, Tally, i64)>;

impl Public {
    /// Counts one request that took no place. A server writes a subject's
    /// counts at most once a minute, with the request that finds the last
    /// write a minute old or the hour changed; until then they wait here (a
    /// restart loses them).
    pub(crate) async fn count(
        &self,
        db: &mut Db,
        tenant: i64,
        action: &str,
        subject: &str,
        abuse: Abuse,
    ) -> Result<()> {
        let (at, hour) = (now(), now() / 3600);
        let due = {
            let mut all = self.tallies.lock().unwrap_or_else(|p| p.into_inner());
            if all.len() > 10_000 {
                all.retain(|_, (counted, tally, _)| *counted == hour && !tally.empty());
            }
            let (counted, tally, written) = all
                .entry((tenant, action.to_owned(), subject.to_owned()))
                .or_insert((hour, Tally::default(), 0));
            let mut due = None;
            if *counted != hour {
                due = Some((*counted, std::mem::take(tally)));
                *counted = hour;
            }
            match abuse {
                Abuse::Trap => tally.trap += 1,
                Abuse::TooFast => tally.too_fast += 1,
                Abuse::Busy => tally.busy += 1,
                Abuse::Expired => tally.expired += 1,
            }
            if due.is_none() && at - *written >= 60 {
                due = Some((hour, std::mem::take(tally)));
            }
            if due.is_some() {
                *written = at;
            }
            due
        };
        let Some((hour, tally)) = due.filter(|(_, tally)| !tally.empty()) else {
            return Ok(());
        };
        let (action, subject) = (action.to_owned(), subject.to_owned());
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, PRINCIPAL, "base.public.abuse"),
            )
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        "INSERT INTO public_abuse_counts(tenant_id,action,subject,hour,trap,too_fast,busy,expired) VALUES($1,$2,$3,to_timestamp($4::float8*3600),$5,$6,$7,$8) ON CONFLICT (tenant_id,action,subject,hour) DO UPDATE SET trap=public_abuse_counts.trap+excluded.trap,too_fast=public_abuse_counts.too_fast+excluded.too_fast,busy=public_abuse_counts.busy+excluded.busy,expired=public_abuse_counts.expired+excluded.expired RETURNING id,trap,too_fast,busy,expired,to_char(hour AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:00Z')",
                        &[&tenant, &action, &subject, &(hour as f64), &tally.trap, &tally.too_fast, &tally.busy, &tally.expired],
                    )
                    .await?;
                let at: String = row.get(5);
                let counts = |trap: i32, too_fast: i32, busy: i32, expired: i32| {
                    json!({"action": action, "subject": subject, "hour": at, "trap": trap, "too_fast": too_fast, "busy": busy, "expired": expired})
                };
                let (trap, too_fast, busy, expired): (i32, i32, i32, i32) =
                    (row.get(1), row.get(2), row.get(3), row.get(4));
                let mut changes = vec![Change {
                    kind: ABUSE_KIND.into(),
                    id: row.get(0),
                    old: if (trap, too_fast, busy, expired)
                        == (tally.trap, tally.too_fast, tally.busy, tally.expired)
                    {
                        json!({})
                    } else {
                        counts(trap - tally.trap, too_fast - tally.too_fast, busy - tally.busy, expired - tally.expired)
                    },
                    new: counts(trap, too_fast, busy, expired),
                }];
                // Old hours go, a batch at a time.
                for row in sql
                    .query(
                        "DELETE FROM public_abuse_counts WHERE id IN (SELECT id FROM public_abuse_counts WHERE tenant_id=$1 AND hour<now()-make_interval(days => $2) ORDER BY hour LIMIT $3) RETURNING id,action,subject,to_char(hour AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:00Z')",
                        &[&tenant, &COUNT_DAYS, &PRUNE_BATCH],
                    )
                    .await?
                {
                    changes.push(Change {
                        kind: ABUSE_KIND.into(),
                        id: row.get(0),
                        old: json!({"action": row.get::<_, String>(1), "subject": row.get::<_, String>(2), "hour": row.get::<_, String>(3)}),
                        new: json!({}),
                    });
                }
                Ok(((), changes))
            })
        })
        .await?;
        tx.commit().await
    }
}
