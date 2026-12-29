//! Diary presentation for Calendar settings and Guests.
use super::{render, Clock};
use crate::Diary;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{Badge, BadgeKind, Cluster, Html};
use bilibi_ui::{Card, Form};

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
        let times = render(Cluster {
            parts: vec![
                clock.time(&format!("{id}-start"), entry.starts_at)?,
                Html::text("–"),
                clock.time(&format!("{id}-end"), entry.ends_at)?,
            ],
        })?;
        body.push(&render(Cluster {
            parts: vec![Html::text(&entry.title), times],
        })?);
        let mut details = Vec::new();
        if let Some(direction) = entry.direction {
            details.push(format!("Call: {}", direction.label()));
        }
        if let Some(meeting_type) = &entry.meeting_type {
            details.push(format!("Meeting type: {meeting_type}"));
        }
        if let Some(location) = &entry.location {
            details.push(format!("Location: {location}"));
        }
        if !details.is_empty() {
            body.push(&render(Cluster {
                parts: vec![Html::text(&details.join(" · "))],
            })?);
        }
        if let Some(description) = &entry.description {
            body.push(&render(Cluster {
                parts: vec![Html::text(description)],
            })?);
        }
    }
    if diary.more_entries {
        body.push(&render(Cluster {
            parts: vec![Html::text("More overlaps in this time.")],
        })?);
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
            .hint("Private calls and meetings only show as busy, and join links are never shared.");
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
