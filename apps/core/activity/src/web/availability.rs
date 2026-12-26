//! Diary presentation for Calendar settings and Guests.
use super::{Clock, render};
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
