use super::*;
use crate::series::{self, Apply, Frequency, Repeat, Series};
use crate::SERIES_RECORD;

// ---- Repeating series -------------------------------------------------------
//
// A series is its rule and one activity per occurrence. Every check runs on
// every occurrence before the first write, so a refusal writes nothing.

/// What a repeating create will store: the checked draft, one draft per
/// occurrence, and the rule's resolved parts.
pub(crate) struct SeriesPlan {
    pub draft: Draft,
    pub occurrences: Vec<Draft>,
    pub weekdays: Vec<i16>,
    pub month_day: Option<i16>,
    pub work_calendar: Option<String>,
}

pub(super) fn invalid(error: FieldError) -> WriteError {
    WriteError::Invalid(vec![error])
}

/// A series' rule and how many of its occurrences are live.
pub(crate) async fn series(client: &dyn ReadClient, scope: &Scope, id: i64) -> Result<Series> {
    let row = client
        .query_opt(
            "SELECT s.id,s.frequency,s.every,s.weekdays,s.month_day,s.until::text AS until,s.occurrences,s.work_calendar,s.timezone,s.created_by,s.created_at,
                    (SELECT count(*) FROM core_activities a WHERE a.tenant_id=s.tenant_id AND a.series_id=s.id AND a.deleted_at IS NULL) AS live
               FROM core_activity_series s WHERE s.tenant_id=$1 AND s.id=$2",
            &[&scope.tenant(), &id],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let weekdays = row
        .get::<_, Vec<i16>>("weekdays")
        .into_iter()
        .map(|day| {
            i8::try_from(day)
                .ok()
                .and_then(|day| jiff::civil::Weekday::from_monday_one_offset(day).ok())
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(Error::Internal)?;
    let until = row
        .get::<_, Option<String>>("until")
        .map(|until| {
            until
                .parse::<jiff::civil::Date>()
                .map_err(|_| Error::Internal)
        })
        .transpose()?;
    let work_calendar: Option<String> = row.get("work_calendar");
    Ok(Series {
        id: row.get("id"),
        repeat: Repeat {
            frequency: Frequency::parse(row.get("frequency")).ok_or(Error::Internal)?,
            every: row.get("every"),
            weekdays,
            until,
            count: row.get("occurrences"),
            working_days_only: work_calendar.is_some(),
            timezone: row.get("timezone"),
        },
        month_day: row.get("month_day"),
        work_calendar,
        live: row.get("live"),
        created_by: row.get("created_by"),
        created_at: time(Some(row.get("created_at")))?.ok_or(Error::Internal)?,
    })
}

/// The live occurrences of `series` a change reaches: from number `from`
/// on, or all of them.
async fn members(
    client: &dyn ReadClient,
    scope: &Scope,
    series: i64,
    apply: Apply,
    from: i16,
) -> Result<Vec<Activity>> {
    client
        .query(
            &format!("SELECT {COLUMNS} FROM core_activities a WHERE a.tenant_id=$1 AND a.series_id=$2 AND a.deleted_at IS NULL AND ($3 OR a.series_index >= $4) ORDER BY a.series_index"),
            &[&scope.tenant(), &series, &(apply == Apply::All), &from],
        )
        .await?
        .iter()
        .map(from_row)
        .collect()
}

/// The occurrence a series change is named by: one the actor may change, at
/// `version`, in a series. Returns it with its series and number.
async fn series_anchor(
    client: &dyn ReadClient,
    scope: &Scope,
    id: i64,
    version: i64,
) -> WriteResult<(Activity, i64, i16)> {
    let anchor = editable(client, scope, id, version, false).await?;
    match (anchor.series_id, anchor.series_index) {
        (Some(series), Some(index)) => Ok((anchor, series, index)),
        _ => Err(invalid(FieldError::new(
            "id",
            "is not an occurrence of a repeating series",
        ))),
    }
}

/// The patch one occurrence gets from a change made on `anchor`. A new time
/// moves an open occurrence by the same wall-clock amount in the series'
/// zone and gives it the same length; a closed one keeps the times it
/// happened at.
fn member_patch(
    patch: &Patch,
    anchor: &Activity,
    member: &Activity,
    zone: &jiff::tz::TimeZone,
) -> Patch {
    let mut out = Patch {
        starts_at: None,
        ends_at: None,
        due_at: None,
        start_at: None,
        ..patch.clone()
    };
    if member.is_closed() {
        return out;
    }
    if member.shape().timed() && (patch.starts_at.is_some() || patch.ends_at.is_some()) {
        if let (Some(old_start), Some(old_end), Some(start)) =
            (anchor.starts_at, anchor.ends_at, member.starts_at)
        {
            let new_start = patch.starts_at.unwrap_or(old_start);
            let new_end = patch.ends_at.unwrap_or(old_end);
            let moved = series::wall_gap(old_start, new_start, zone);
            let length = series::wall_gap(new_start, new_end, zone);
            if let Some(start) = series::shifted(start, moved, zone) {
                out.starts_at = Some(start);
                out.ends_at = series::shifted(start, length, zone);
            }
        }
    }
    if member.shape() == Shape::Task {
        let new_due = patch.due_at.unwrap_or(anchor.due_at);
        if patch.due_at.is_some() {
            out.due_at = Some(match (new_due, anchor.due_at, member.due_at) {
                (Some(new), Some(old), Some(due)) => {
                    series::shifted(due, series::wall_gap(old, new, zone), zone)
                }
                (new, _, _) => new,
            });
        }
        let member_due = out.due_at.unwrap_or(member.due_at);
        match patch.start_at {
            Some(Some(start)) => {
                out.start_at = Some(match (new_due, member_due) {
                    (Some(due), Some(own)) => {
                        series::shifted(own, series::wall_gap(due, start, zone), zone)
                    }
                    _ => Some(start),
                });
            }
            Some(None) => out.start_at = Some(None),
            None => {
                if let (true, Some(start), Some(old), Some(new)) = (
                    patch.due_at.is_some(),
                    member.start_at,
                    member.due_at,
                    member_due,
                ) {
                    out.start_at = Some(series::shifted(
                        start,
                        series::wall_gap(old, new, zone),
                        zone,
                    ));
                }
            }
        }
    }
    out
}

impl Store<'_> {
    pub(crate) async fn prepare_series(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        draft: &Draft,
        repeat: &Repeat,
    ) -> WriteResult<SeriesPlan> {
        let mut errors = repeat.check();
        if !draft.shape().timed() && draft.shape() != Shape::Task {
            errors.push(FieldError::new(
                "repeat",
                "is for calls, meetings and tasks; a note does not repeat",
            ));
        }
        if draft.status.is_some_and(Status::closed) {
            errors.push(FieldError::new(
                "status",
                "must be planned for a repeating call; a held call happened once",
            ));
        }
        if draft.shape() == Shape::Task && draft.due_at.is_none() {
            errors.push(FieldError::new("due_at", "is needed for a repeating task"));
        }
        let checked = match self.prepare_create(client, scope, draft).await {
            Ok(checked) => Some(checked),
            Err(WriteError::Invalid(more)) => {
                errors.extend(more);
                None
            }
            Err(error) => return Err(error),
        };
        if !errors.is_empty() {
            return Err(WriteError::Invalid(errors));
        }
        let draft = checked.ok_or(Error::Internal)?;
        let zone = jiff::tz::TimeZone::get(&repeat.timezone).map_err(|_| {
            invalid(FieldError::new(
                "repeat.timezone",
                "is not a time zone name such as Asia/Kuala_Lumpur",
            ))
        })?;
        let first = series::anchor(&draft, &zone).ok_or_else(|| {
            invalid(FieldError::new(
                "repeat",
                "needs a start time for a call or meeting, or a due date for a task",
            ))
        })?;
        let work_calendar = if repeat.working_days_only {
            let company =
                bilibi_party_ids::OrganisationId::new(draft.company.ok_or(Error::Internal)?)
                    .map_err(|_| Error::Internal)?;
            match self
                .calendars
                .default_for_on(client, scope, company)
                .await?
            {
                Some(code) => Some(code),
                None => return Err(invalid(FieldError::new(
                    "repeat.working_days_only",
                    "needs a default company work calendar, so ask your administrator to set one",
                ))),
            }
        } else {
            None
        };
        let dates = match &work_calendar {
            Some(code) => {
                let last = repeat.working_window(first);
                let days = self
                    .calendars
                    .days_on(client, scope, code, first, last)
                    .await?;
                let working: std::collections::HashMap<jiff::civil::Date, bool> = days
                    .iter()
                    .map(|day| {
                        (
                            day.date,
                            day.day_type == bilibi_work_calendar::DayType::Working,
                        )
                    })
                    .collect();
                let answer = |date: jiff::civil::Date| working.get(&date).copied();
                repeat.dates(first, Some(&answer))
            }
            None => repeat.dates(first, None),
        }
        .map_err(invalid)?;
        let occurrences = series::occurrences(&draft, &zone, &dates).map_err(invalid)?;
        let mut weekdays: Vec<i16> = repeat
            .weekdays
            .iter()
            .map(|day| i16::from(day.to_monday_one_offset()))
            .collect();
        if repeat.frequency == Frequency::Weekly && weekdays.is_empty() {
            weekdays.push(i16::from(first.weekday().to_monday_one_offset()));
        }
        weekdays.sort_unstable();
        weekdays.dedup();
        Ok(SeriesPlan {
            draft,
            occurrences,
            weekdays,
            month_day: (repeat.frequency == Frequency::Monthly).then(|| i16::from(first.day())),
            work_calendar,
        })
    }

    pub(crate) async fn create_series(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &Draft,
        repeat: &Repeat,
    ) -> WriteResult<Vec<Activity>> {
        let plan = self.prepare_series(tx.sql(), scope, draft, repeat).await?;
        self.lock_related(tx.sql(), scope, "related", plan.draft.related.as_ref())
            .await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let company = resolve_filing_company(tx.sql(), scope, plan.draft.company, true).await?;
        self.hold_assignee(tx.sql(), scope, plan.draft.assignee)
            .await?;
        let rule = repeat.clone();
        let (weekdays, month_day, work_calendar) = (
            plan.weekdays.clone(),
            plan.month_day,
            plan.work_calendar.clone(),
        );
        let series_id = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let until = rule.until.map(|until| until.to_string());
                    let id: i64 = sql
                        .query_one(
                            "INSERT INTO core_activity_series(tenant_id,frequency,every,weekdays,month_day,until,occurrences,work_calendar,timezone,created_by)
                             VALUES ($1,$2,$3,$4,$5,$6::text::date,$7,$8,$9,$10) RETURNING id",
                            &[
                                &tenant,
                                &rule.frequency.code(),
                                &rule.every,
                                &weekdays,
                                &month_day,
                                &until,
                                &rule.count,
                                &work_calendar,
                                &rule.timezone,
                                &user,
                            ],
                        )
                        .await?
                        .get(0);
                    let change = Change {
                        kind: SERIES_RECORD.into(),
                        id,
                        old: json!({}),
                        new: json!({
                            "frequency": rule.frequency.code(),
                            "every": rule.every,
                            "weekdays": weekdays,
                            "month_day": month_day,
                            "until": until,
                            "occurrences": rule.count,
                            "work_calendar": work_calendar,
                            "timezone": rule.timezone,
                        }),
                    };
                    Ok((id, vec![change]))
                })
            })
            .await?;
        let mut created = Vec::with_capacity(plan.occurrences.len());
        for (index, occurrence) in plan.occurrences.into_iter().enumerate() {
            let index = i16::try_from(index + 1).map_err(|_| Error::Internal)?;
            created.push(
                self.insert(
                    tx,
                    occurrence,
                    Filing {
                        tenant,
                        company,
                        user,
                        principal: None,
                    },
                    Some((series_id, index)),
                )
                .await?,
            );
        }
        Ok(created)
    }

    /// Each occurrence a series change reaches, with the patch it gets.
    pub(crate) async fn prepare_update_series(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
        patch: &Patch,
    ) -> WriteResult<Vec<(Activity, Patch)>> {
        let (anchor, series_id, index) = series_anchor(client, scope, id, version).await?;
        if patch.is_empty() {
            return Err(invalid(FieldError::new(
                "patch",
                "names no field to change",
            )));
        }
        if patch.status.is_some() {
            return Err(invalid(FieldError::new(
                "status",
                "changes one occurrence at a time; change it on that occurrence",
            )));
        }
        let rule = series(client, scope, series_id).await?;
        let zone =
            jiff::tz::TimeZone::get(&rule.repeat.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
        Ok(members(client, scope, series_id, apply, index)
            .await?
            .into_iter()
            .map(|member| {
                let patch = member_patch(patch, &anchor, &member, &zone);
                (member, patch)
            })
            .filter(|(_, patch)| !patch.is_empty())
            .collect())
    }

    pub(crate) async fn update_series(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
        patch: &Patch,
    ) -> WriteResult<Vec<Activity>> {
        let plans = self
            .prepare_update_series(tx.sql(), scope, id, version, apply, patch)
            .await?;
        let mut prepared = Vec::with_capacity(plans.len());
        for (member, patch) in plans {
            let (before, after) = self
                .prepare_update_write(tx.sql(), scope, member.id, member.version, &patch)
                .await?;
            prepared.push((before, after, patch.tags));
        }
        if let Some((_, after, _)) = prepared
            .iter()
            .find(|(before, after, _)| after.assignee != Some(before.assignee_user_id))
        {
            self.hold_assignee(tx.sql(), scope, after.assignee).await?;
        }
        let mut updated = Vec::with_capacity(prepared.len());
        for (before, after, tags) in prepared {
            updated.push(self.write_update(tx, scope, before, after, tags).await?);
        }
        Ok(updated)
    }

    pub(crate) async fn delete_series(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
    ) -> WriteResult<Vec<Activity>> {
        let members = prepare_delete_series(tx.sql(), scope, id, version, apply).await?;
        for member in &members {
            self.delete(tx, scope, member.id, member.version).await?;
        }
        Ok(members)
    }
}

/// The occurrences a series delete removes, each one the actor may change.
pub(crate) async fn prepare_delete_series(
    client: &dyn ReadClient,
    scope: &Scope,
    id: i64,
    version: i64,
    apply: Apply,
) -> WriteResult<Vec<Activity>> {
    let (_, series_id, index) = series_anchor(client, scope, id, version).await?;
    let members = members(client, scope, series_id, apply, index).await?;
    for member in &members {
        editable(client, scope, member.id, member.version, false).await?;
    }
    Ok(members)
}
