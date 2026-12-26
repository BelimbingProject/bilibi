//! Shared rendering for the time picker and the guest list.
use super::{render, Clock};
use crate::Diary;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{Format, Precision};
use bilibi_tenancy::Scope;
use bilibi_ui::{ActionLink, Badge, BadgeKind, Cluster, Html};
use bilibi_ui::{Card, Form};

pub(super) fn show(clock: &Clock, prefix: &str, diary: &Diary) -> Result<Html> {
    let mut body = badge(diary)?;
    body.push(&entries(clock, prefix, diary)?);
    Ok(body)
}

pub(super) fn badge(diary: &Diary) -> Result<Html> {
    let (kind, label) = if diary.busy {
        (BadgeKind::Warning, "Busy")
    } else {
        (BadgeKind::Success, "Free")
    };
    render(Badge::status(kind, label))
}

pub(super) fn entries(clock: &Clock, prefix: &str, diary: &Diary) -> Result<Html> {
    let mut body = Html::EMPTY;
    for (n, entry) in diary.entries.iter().enumerate() {
        let id = format!("{prefix}-overlap-{n}");
        let start = entry.starts_at.to_zoned(clock.tz());
        let end = entry.ends_at.to_zoned(clock.tz());
        let end_id = format!("{id}-end");
        let until = if start.date() == end.date() {
            let r = clock
                .display
                .render(entry.ends_at, Format::Time, Precision::Minute);
            let mut instant = bilibi_ui::flex_table::Instant::new(
                &r.iso,
                &r.text,
                &r.company,
                &r.utc,
                r.mode.as_str(),
            );
            instant.format = "time";
            render(super::Time {
                id: &end_id,
                i: instant,
            })?
        } else {
            clock.time(&end_id, entry.ends_at)?
        };
        let times = render(Cluster {
            parts: vec![
                clock.time(&format!("{id}-start"), entry.starts_at)?,
                Html::text("–"),
                until,
            ],
        })?;
        let mut parts = vec![Html::text(&entry.title), times];
        let details = [
            entry.location.as_deref(),
            entry.meeting_type.as_deref(),
            entry
                .direction
                .as_deref()
                .and_then(crate::Direction::parse)
                .map(|d| d.label()),
            entry.description.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        if !details.is_empty() {
            parts.push(Html::text(&details));
        }
        if let Some(url) = &entry.join_url {
            parts.push(render(ActionLink {
                id: &format!("{id}-join"),
                href: url,
                title: "Join meeting",
                body: Html::text("Join meeting"),
                ..ActionLink::default()
            })?);
        }
        body.push(&render(Cluster { parts })?);
    }
    Ok(body)
}

pub(super) async fn sharing(pages: &super::Pages, db: &Db, scope: &Scope) -> Result<Html> {
    if scope.impersonator().is_some() {
        return Ok(Html::EMPTY);
    }
    let level = pages
        .activities
        .diary_sharing(&**db.get().await?, scope)
        .await?;
    let choice =
        bilibi_ui::RadioGroup::in_form("diary", "level", bilibi_ui::choices(&crate::diary::LEVELS))
            .label("What colleagues in my company can see")
            .value(level.as_str().ok_or(Error::Internal)?)
            .hint("Private calls and meetings only show as busy.");
    render(Card {
        id: "diary-sharing",
        title: "Diary sharing",
        in_section: true,
        body: render(Form {
            id: "diary-form",
            event: "save_diary",
            change: true,
            body: render(choice)?,
            ..Form::default()
        })?,
        ..Card::default()
    })
}

pub(super) async fn planned(
    pages: &super::Pages,
    db: &Db,
    scope: &Scope,
    company: &str,
    bounds: (jiff::Timestamp, jiff::Timestamp),
    users: &[i64],
) -> Result<crate::Availability> {
    let Ok(company) = company.parse::<i64>() else {
        return Ok(crate::Availability::new());
    };
    if bounds.0 >= bounds.1 {
        return Ok(crate::Availability::new());
    }
    let connection = db.get().await?;
    pages
        .activities
        .availability_on(&**connection, scope, bounds, users, None, Some(company))
        .await
}
