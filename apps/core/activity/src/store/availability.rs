//! A diary check grants no access to the activity record.
use super::{get, guests, resolve_filing_company};
use crate::{Activities, Activity, Direction, GuestRow, Response, WriteError, VIEW};
use bilibi_authz::{authorize_proof, fields};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ReadClient, Scope};
use jiff::Timestamp;
use std::{collections::BTreeMap, time::SystemTime};

/// Maximum visible diary entries returned for a single account in one check.
const MAX_ENTRIES_PER_ACCOUNT: usize = 20;
/// Maximum visible diary entries returned across all accounts in one check.
const MAX_TOTAL_ENTRIES: usize = 500;
/// Maximum characters included from a shared description in full details.
const MAX_DESCRIPTION_CHARS: usize = 500;

/// Busy time and only the entries the reader may see, by staff account.
pub type Availability = BTreeMap<i64, Diary>;

#[derive(Default)]
pub struct Diary {
    pub busy: bool,
    pub entries: Vec<DiaryEntry>,
    pub more_entries: bool,
}

/// No activity IDs, join links, related records, guests or internal notes cross
/// this boundary. Detail fields appear only when every participant chose full
/// details and the field holds no link or meeting credential.
#[derive(Clone)]
pub struct DiaryEntry {
    pub title: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    pub location: Option<String>,
    pub meeting_type: Option<String>,
    pub direction: Option<Direction>,
    pub description: Option<String>,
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
        self.busy_accounts(client, &scope, bounds, &users, except, company)
            .await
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
        self.busy_accounts(client, scope, bounds, &staff, Some(activity.id), company)
            .await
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

impl Activities {
    async fn busy_accounts(
        &self,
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
        let restricted = fields::restricted_read(client, scope).await?;
        let restricted = fields::for_table("activities", &restricted)?;
        let can_read_entries = ["subject", "starts_at", "ends_at"]
            .iter()
            .all(|field| !restricted.contains(*field));
        let can_read_location = !restricted.contains("location");
        let can_read_meeting_type = !restricted.contains("meeting_type");
        let can_read_direction = !restricted.contains("direction");
        let can_read_description = !restricted.contains("description");
        let sharing_default = self
            .settings
            .definitions()
            .lookup(crate::diary::KEY)?
            .setting
            .definition()
            .ok_or(Error::Internal)?
            .default;
        let max_per_account = MAX_ENTRIES_PER_ACCOUNT as i64;
        let max_total = MAX_TOTAL_ENTRIES as i64;
        // Keep the tenant-wide busy check unbounded. Only disclose entries filed
        // at a common workplace. Reduce over *all* participants before projecting
        // each visible activity once, even if a guest declined or the creator left.
        let rows = client.query(
        "WITH overlapping AS (
            SELECT a.id, a.assignee_user_id, a.created_by, a.starts_at,
                   a.shared AND a.company_id=$6 AS shared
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
         ), busy_accounts AS (
             SELECT DISTINCT account FROM busy
         ), colleagues AS (
             SELECT d.user_id AS id FROM user_desks d
              WHERE d.tenant_id=$1 AND d.company_id=$6
             UNION
             SELECT u.id FROM users u
               JOIN companies c ON c.tenant_id=u.tenant_id AND c.id=$6 AND c.deleted_at IS NULL AND c.status<>'archived'
              WHERE u.tenant_id=$1 AND u.kind='staff' AND u.deleted_at IS NULL AND u.all_desks
         ), sharing AS (
             SELECT p.id,
                    MIN(CASE
                        WHEN COALESCE(s.is_encrypted, false) THEN 0
                        WHEN COALESCE(s.value, $9::jsonb) = to_jsonb('details'::text) THEN 2
                        WHEN COALESCE(s.value, $9::jsonb) = to_jsonb('title'::text) THEN 1
                        ELSE 0
                    END)::smallint AS level,
                    array_agg(DISTINCT p.account) AS accounts
               FROM participants p JOIN overlapping o ON o.id=p.id AND o.shared
               LEFT JOIN colleagues c ON c.id=p.account
               LEFT JOIN base_settings s ON s.tenant_id=$1 AND s.scope_type='user'
                    AND s.scope_id=p.account AND s.key=$8
              WHERE $10 AND EXISTS (SELECT 1 FROM colleagues WHERE id=$7)
                AND EXISTS (SELECT 1 FROM busy WHERE id=p.id)
              GROUP BY p.id
             HAVING bool_and(c.id IS NOT NULL)
                AND MIN(CASE
                        WHEN COALESCE(s.is_encrypted, false) THEN 0
                        WHEN COALESCE(s.value, $9::jsonb) = to_jsonb('details'::text) THEN 2
                        WHEN COALESCE(s.value, $9::jsonb) = to_jsonb('title'::text) THEN 1
                        ELSE 0
                    END) >= 1
         ), per_account AS (
             SELECT LEAST($11::bigint, GREATEST(1::bigint, $12::bigint / GREATEST(COUNT(*), 1))) AS max_entries
               FROM busy_accounts
         ), ranked AS (
             SELECT b.account, b.id, s.level, s.accounts,
                    ROW_NUMBER() OVER (PARTITION BY b.account ORDER BY o.starts_at, b.id) AS rn
               FROM busy b
               JOIN sharing s ON s.id=b.id
               JOIN overlapping o ON o.id=b.id
         ), kept AS (
             SELECT r.id, r.level, r.accounts,
                    array_agg(r.account ORDER BY r.account) AS readers
               FROM ranked r CROSS JOIN per_account pa
              WHERE r.rn <= pa.max_entries + 1
              GROUP BY r.id, r.level, r.accounts
         )
         SELECT NULL::bigint AS id,
                NULL::smallint AS level,
                NULL::bigint[] AS accounts,
                array_agg(account ORDER BY account) AS readers,
                NULL::text AS subject,
                NULL::timestamptz AS starts_at,
                NULL::timestamptz AS ends_at,
                NULL::text AS location,
                NULL::text AS meeting_type,
                NULL::text AS direction,
                NULL::text AS description,
                NULL::text AS join_url
           FROM busy_accounts
         HAVING COUNT(*) > 0
         UNION ALL
         SELECT k.id, k.level, k.accounts, k.readers,
                a.subject, a.starts_at, a.ends_at,
                CASE WHEN k.level = 2 THEN a.location ELSE NULL END,
                CASE WHEN k.level = 2 THEN a.meeting_type ELSE NULL END,
                CASE WHEN k.level = 2 THEN a.direction ELSE NULL END,
                CASE WHEN k.level = 2 THEN a.description ELSE NULL END,
                a.join_url
           FROM kept k
           JOIN core_activities a ON a.tenant_id=$1 AND a.id=k.id
          ORDER BY starts_at NULLS FIRST, id NULLS FIRST",
        &[&scope.tenant(), &users, &start, &end, &except, &company, &scope.user(),
          &crate::diary::KEY, &sharing_default(), &can_read_entries, &max_per_account, &max_total],
    ).await?;
        let mut result: Availability = users.iter().map(|&user| (user, Diary::default())).collect();
        let mut busy_count = 0usize;
        let mut participants = Vec::new();
        for row in &rows {
            if row.get::<_, Option<i64>>(0).is_none() {
                let busy_users: Vec<i64> = row.get(3);
                busy_count = busy_users.len();
                for user in busy_users {
                    if let Some(diary) = result.get_mut(&user) {
                        diary.busy = true;
                    }
                }
            } else if let Some(accounts) = row.get::<_, Option<Vec<i64>>>(2) {
                participants.extend(accounts);
            }
        }
        if participants.is_empty() {
            return Ok(result);
        }
        participants.push(scope.user());
        participants.sort_unstable();
        participants.dedup();
        let live = self
            .authentication
            .live_staff(client, scope, &participants)
            .await?;
        if live.binary_search(&scope.user()).is_err() {
            return Ok(result);
        }
        let limit = (MAX_TOTAL_ENTRIES / busy_count.max(1)).clamp(1, MAX_ENTRIES_PER_ACCOUNT);
        for row in rows {
            if row.get::<_, Option<i64>>(0).is_none() {
                continue;
            }
            let Some(accounts) = row.get::<_, Option<Vec<i64>>>(2) else {
                continue;
            };
            if !accounts
                .iter()
                .all(|account| live.binary_search(account).is_ok())
            {
                continue;
            }
            let level: i16 = row.get(1);
            let full = level >= 2;
            let link: Option<&str> = row.get(11);
            let entry = DiaryEntry {
                title: diary_title(row.get(4), link),
                starts_at: super::time(row.get(5))?.ok_or(Error::Internal)?,
                ends_at: super::time(row.get(6))?.ok_or(Error::Internal)?,
                location: (full && can_read_location)
                    .then(|| diary_text(row.get(7), link, None))
                    .flatten(),
                meeting_type: (full && can_read_meeting_type)
                    .then(|| diary_text(row.get(8), link, None))
                    .flatten(),
                direction: (full && can_read_direction)
                    .then(|| row.get::<_, Option<&str>>(9).and_then(Direction::parse))
                    .flatten(),
                description: (full && can_read_description)
                    .then(|| diary_text(row.get(10), link, Some(MAX_DESCRIPTION_CHARS)))
                    .flatten(),
            };
            let readers: Vec<i64> = row.get(3);
            for account in readers {
                let Some(diary) = result.get_mut(&account) else {
                    continue;
                };
                if diary.entries.len() < limit {
                    diary.entries.push(entry.clone());
                } else {
                    diary.more_entries = true;
                }
            }
        }
        Ok(result)
    }
}

// Never project the join URL. Also withhold text containing a copied link
// or meeting credential, even if a numeric ID was grouped for readability.
fn has_join_material(text: &str, link: Option<&str>) -> bool {
    let lower = text.to_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let labelled = words.windows(2).any(|pair| {
        matches!(pair[0], "passcode" | "password" | "pin" | "pwd" | "token")
            && pair[1].chars().any(|c| c.is_ascii_digit())
    });
    let copied = link
        .and_then(|s| url::Url::parse(s).ok())
        .is_some_and(|url| {
            let compact = words.concat();
            let matches = |part: &str| {
                let key: String = part
                    .to_lowercase()
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .collect();
                !key.is_empty()
                    && (words.contains(&part.to_lowercase().as_str())
                        || (key.len() >= 4 && compact.contains(&key)))
            };
            url.path_segments()
                .into_iter()
                .flatten()
                .filter(|s| !matches!(*s, "j" | "join" | "meeting" | "meet"))
                .any(matches)
                || url.query_pairs().any(|(_, value)| matches(&value))
                || url.password().is_some_and(matches)
                || url.fragment().is_some_and(matches)
        });
    lower.contains("://") || labelled || copied
}

fn diary_title(title: String, link: Option<&str>) -> String {
    if has_join_material(&title, link) {
        "Scheduled activity".to_owned()
    } else {
        title
    }
}

fn diary_text(text: Option<String>, link: Option<&str>, max_chars: Option<usize>) -> Option<String> {
    let value = text?;
    let trimmed = value.trim();
    if trimmed.is_empty() || has_join_material(trimmed, link) {
        return None;
    }
    match max_chars {
        Some(limit) => Some(truncate_diary_text(trimmed, limit)),
        None => Some(trimmed.to_owned()),
    }
}

fn truncate_diary_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.char_indices();
    if chars.nth(max_chars).is_none() {
        return text.to_owned();
    }
    let cutoff = text
        .char_indices()
        .nth(max_chars.saturating_sub(1))
        .map_or(text.len(), |(idx, _)| idx);
    let prefix = &text[..cutoff];
    let trimmed = match prefix.rfind(char::is_whitespace) {
        Some(ws) if ws > cutoff.saturating_sub(40) => prefix[..ws].trim_end(),
        _ => prefix.trim_end(),
    };
    format!("{trimmed}…")
}
