//! Operator-only Feedback inbox (`/system/feedback`). Lists submissions from
//! both human users (status-bar quick modal) and connected AI bots
//! (`platform.feedback.submit`), with triage controls and 1-click copy for
//! scrubbed GitHub issue promotion.
use super::{feedback, render, SystemPages, INFO_VIEW};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::{Cell, Instant},
    forms::Choice,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, BadgeKind, BuiltinColumn, Button, Card, CopyButton, EmptyState, FeedbackButton, Filter,
    FilterToolbar, FlashGroup, FlashMap, FlexRow, FlexTable, Header, Html, IconButton, ListColumns,
    ListSpec, ListState, PageCounts, Pagination, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/system", static FEEDBACK =
    bilibi_table_columns::TableColumns::new("base_feedback")
        .unscoped("The operator's inbox holds every tenant's feedback; the page checks the platform capability")
        .references(&[
            ("tenant_id", "tenants"),
            ("user_id", "users"),
            ("actor_connection_id", "core_agent_connections"),
        ])
        .labels(&[
            ("tenant_id", "Tenant"),
            ("user_id", "Sent by"),
            ("actor_name", "Sender name"),
            ("actor_connection_id", "AI connection"),
            ("app_version", "Bilibi version"),
        ])
        .shown(&[("details", "summary")]);
}

pub(super) const DESCRIPTION: &str =
    "Review bug reports, friction notes and ideas from users and AI bots.";
const SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: SIZES.to_vec(),
        page_size_aliases: vec!["perPage".into()],
        filters: BTreeMap::from([
            ("status".into(), Filter::string("")),
            ("source".into(), Filter::string("")),
        ]),
        omit_blank: vec!["search".into(), "status".into(), "source".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("feedback list spec")
});

#[derive(Template)]
#[template(
    source = r#"<div class="max-w-lg space-y-0.5 whitespace-normal"><p class="font-medium text-ink">{{ summary }}</p>{% if !details.is_empty() %}<p class="whitespace-pre-wrap text-xs text-ink-muted">{{ details }}</p>{% endif %}</div>"#,
    ext = "html"
)]
struct SummaryCell<'a> {
    summary: &'a str,
    details: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"<span class="block max-w-[14rem] break-all text-xs text-ink-muted">{{ area }}</span>"#,
    ext = "html"
)]
struct AreaCell<'a> {
    area: &'a str,
}

/// The row's own status commands as icon buttons on one line: event, icon,
/// the name shown on a phone, and the tooltip.
const TRIAGE_ACTION: (&str, &str, &str, &str) = ("triage", "confirm", "Triage", "Mark as triaged");
const PROMOTE_ACTION: (&str, &str, &str, &str) =
    ("promote", "link", "GitHub", "Mark as filed on GitHub");
const DISMISS_ACTION: (&str, &str, &str, &str) = ("dismiss", "dismiss", "Dismiss", "Dismiss");

fn instant(display: &DisplayContext, at: std::time::SystemTime) -> Result<Instant> {
    let at = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    let r = display.render(at, Format::DateTime, Precision::Minute);
    Ok(Instant::new(
        &r.iso,
        &r.text,
        &r.company,
        &r.utc,
        r.mode.as_str(),
    ))
}

/// What the Source column names. For an AI submission recorded with its
/// connection, the connection's display label (or `@handle`, or agent id) or
/// its durable `AI connection #<id>`; older AI rows keep their `@handle`, and
/// ones that stored the account's name stay "AI", because that name is not the
/// AI's. Otherwise the person who sent it.
fn source_label(source: &str, actor_name: &str, actor_connection: Option<i64>) -> String {
    match source {
        "agent" => match actor_connection {
            Some(id) if actor_name.is_empty() => format!("AI connection #{id}"),
            Some(_) => actor_name.to_owned(),
            None if actor_name.starts_with('@') => actor_name.to_owned(),
            None => "AI".to_owned(),
        },
        _ if actor_name.is_empty() => "Human".to_owned(),
        _ => actor_name.to_owned(),
    }
}

pub(super) struct Inbox {
    pages: SystemPages,
    list: ListState,
    columns: KeptColumns,
    flash: Option<(StatusKind, String)>,
}

impl Inbox {
    pub(super) fn new(pages: SystemPages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        // columns: FEEDBACK
        let columns = KeptColumns::later(
            views.clone(),
            "base-system-feedback",
            ListColumns::mount(
                "system-feedback",
                [
                    ("source", "Source"),
                    ("kind", "Kind"),
                    ("summary", "Feedback"),
                    ("area", "Page / Area"),
                    ("status", "Status"),
                    ("created_at", "Submitted"),
                ]
                .into_iter()
                .map(|(id, label)| BuiltinColumn::new(id, label))
                .collect(),
            )
            .map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            flash: None,
        })
    }

    pub(super) async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let display = {
            let client = db.get().await?;
            let locale = self
                .pages
                .locales
                .resolve(&**client, scope, None)
                .await?
                .locale;
            self.pages
                .display
                .display(&**client, scope, None, locale)
                .await?
        };
        let status_filter = self.list.filters.get("status").cloned().unwrap_or_default();
        let source_filter = self.list.filters.get("source").cloned().unwrap_or_default();
        let (mut entries, mut total) = feedback::list(
            db,
            &status_filter,
            &source_filter,
            &self.list.search,
            self.list.page_size as i64,
            self.list.offset().min(i64::MAX as u64) as i64,
        )
        .await?;
        if self.list.clamp_total(total) {
            (entries, total) = feedback::list(
                db,
                &status_filter,
                &source_filter,
                &self.list.search,
                self.list.page_size as i64,
                self.list.offset().min(i64::MAX as u64) as i64,
            )
            .await?;
        }
        let ids = entries.iter().map(|entry| entry.id);
        FEEDBACK.load(db, scope, &mut self.columns, ids).await?;
        let counts = PageCounts::new(self.list.page, self.list.page_size, total);

        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            let source_label =
                source_label(&entry.source, &entry.actor_name, entry.actor_connection_id);
            let kind_badge = match entry.kind.as_str() {
                "bug" => bilibi_ui::status_badge(BadgeKind::Danger, "Bug"),
                "friction" => bilibi_ui::status_badge(BadgeKind::Warning, "Friction"),
                _ => bilibi_ui::status_badge(BadgeKind::Neutral, "Idea"),
            };
            let status_badge = match entry.status.as_str() {
                "new" => bilibi_ui::status_badge(BadgeKind::Warning, "New"),
                "triaged" => bilibi_ui::status_badge(BadgeKind::Neutral, "Triaged"),
                "promoted" => bilibi_ui::status_badges(&[
                    (BadgeKind::Neutral, "Triaged"),
                    (BadgeKind::Success, "GitHub"),
                ]),
                _ => bilibi_ui::status_badge(BadgeKind::Neutral, "Dismissed"),
            };
            let issue_md = format!(
                "### {}\n\n- **Kind:** {}\n- **Source:** {}\n- **Area:** {}\n- **Version:** {}\n\n{}\n",
                entry.summary,
                entry.kind,
                entry.source,
                if entry.area.is_empty() { "—" } else { &entry.area },
                if entry.app_version.is_empty() { "—" } else { &entry.app_version },
                entry.details,
            );
            let mut action_html = Html::EMPTY;
            action_html.push(&render(&CopyButton {
                id: &format!("feedback-copy-{}", entry.id),
                text: &issue_md,
                label: "Copy as GitHub issue markdown",
            })?);
            let id = entry.id.to_string();
            for (show, (event, icon, label, title)) in [
                (
                    entry.status != "triaged" && entry.status != "promoted",
                    TRIAGE_ACTION,
                ),
                (entry.status != "promoted", PROMOTE_ACTION),
                (entry.status != "dismissed", DISMISS_ACTION),
            ] {
                if show {
                    action_html.push(&render(&IconButton {
                        id: &format!("feedback-{event}-{id}"),
                        event,
                        data_role: "write",
                        name: "value",
                        value: &id,
                        title,
                        class: "ui-named-action",
                        ..IconButton::new(icon, label)
                    })?);
                }
            }
            let mut row = FlexRow::new(entry.id.to_string())
                .slot("source", Html::text(&source_label))
                .slot("kind", kind_badge)
                .slot(
                    "summary",
                    render(&SummaryCell {
                        summary: &entry.summary,
                        details: &entry.details,
                    })?,
                )
                .slot("area", render(&AreaCell { area: &entry.area })?)
                .slot("status", status_badge)
                .cell(
                    "created_at",
                    Cell::instant(instant(&display, entry.created_at)?),
                );
            row.actions = action_html;
            rows.push(row);
        }

        let toolbar = render(FilterToolbar::new(
            "feedback-filters",
            vec![
                ToolbarControl::search(
                    "feedback-search",
                    "search",
                    "Search",
                    &self.list.search,
                    "Search summary, details, area…",
                ),
                ToolbarControl::select(
                    "feedback-status",
                    "status",
                    "Status",
                    &status_filter,
                    vec![
                        Choice::new("All statuses", ""),
                        Choice::new("New", "new"),
                        Choice::new("Triaged", "triaged"),
                        Choice::new("GitHub", "promoted"),
                        Choice::new("Dismissed", "dismissed"),
                    ],
                ),
                ToolbarControl::select(
                    "feedback-source",
                    "source",
                    "Source",
                    &source_filter,
                    vec![
                        Choice::new("All sources", ""),
                        Choice::new("Human", "human"),
                        Choice::new("AI", "agent"),
                    ],
                ),
            ],
        ))?;

        let mut table = FlexTable::new("feedback-table", self.columns.flex_columns(), rows)
            .pagination(Pagination::new("feedback-pages", counts, &SIZES));
        table.event = "feedback_grid";
        table.caption = "Feedback";
        table.framed = false;
        table.actions = true;
        self.columns.apply_to(&mut table);
        if table.rows.is_empty() {
            table.empty = Some(TableEmpty::State(if self.list.has_filters() {
                EmptyState::missing(
                    "No feedback matches",
                    "Clear the search and filters to see all feedback.",
                )
                .action(render(&Button {
                    id: "feedback-clear",
                    button_type: "button",
                    event: "clear_filters",
                    body: Html::text("Clear search and filters"),
                    ..Button::default()
                })?)
            } else {
                EmptyState::missing(
                    "No feedback yet",
                    "Use + Feedback to report a bug, friction, or idea.",
                )
                .action(render(&FeedbackButton {
                    id: "feedback-empty-create",
                    ..FeedbackButton::default()
                })?)
            }));
        }

        let mut flash = FlashMap::default();
        if let Some((kind, ref msg)) = self.flash {
            match kind {
                StatusKind::Success => flash.success = msg,
                StatusKind::Error => flash.error = msg,
                _ => flash.info = msg,
            }
        }
        let mut content = render(&FlashGroup {
            id: "flash-group",
            flash,
        })?;
        content.push(&render(&Header {
            title: Html::text("Feedback"),
            subtitle: DESCRIPTION,
            actions: render(&FeedbackButton {
                id: "feedback-create",
                ..FeedbackButton::default()
            })?,
            ..Header::default()
        })?);
        let mut card_body = toolbar;
        card_body.push(&render(&table)?);
        content.push(&render(&Card {
            id: "system-feedback-card",
            body: card_body,
            ..Card::default()
        })?);
        Ok(render(&bilibi_ui::Page {
            id: "system-feedback-page",
            body: content,
            ..bilibi_ui::Page::default()
        })?
        .to_string())
    }
}

impl LiveState<Scope, Error> for Inbox {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![feedback::subscribe()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.pages
                .authorize(request.db, request.scope, INFO_VIEW)
                .await?;
            match &request.input {
                LiveInput::Params(q) => {
                    self.list = ListState::parse(q, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.columns.at_address(q);
                }
                LiveInput::Event(v) => {
                    let event = v.get("type").and_then(Value::as_str).unwrap_or("");
                    match event {
                        "clear-flash" => self.flash = None,
                        "feedback_grid" => {
                            let values = params::string_values_checked(v, params::FIELD_LIMIT)
                                .map_err(Error::refused)?;
                            self.columns
                                .handle(request.db, request.scope, &values)
                                .await;
                        }
                        "filters" => {
                            let values =
                                params::form_values_checked(v, "filters", params::FIELD_LIMIT)
                                    .map_err(Error::refused)?;
                            self.list.apply_filters(&values);
                        }
                        "clear_filters" => self.list.reset_filters(),
                        "page" => self.list.put_page(v.get("page").and_then(Value::as_str)),
                        "triage" | "promote" | "dismiss" => {
                            let id = params::positive_id(v.get("value").and_then(Value::as_str))
                                .ok_or(Error::Invalid)?;
                            let (next, message) = match event {
                                "triage" => ("triaged", "Marked as triaged."),
                                "promote" => ("promoted", "Marked as filed on GitHub."),
                                _ => ("dismissed", "Dismissed."),
                            };
                            feedback::set_status(
                                request.db,
                                &self.pages.boundary,
                                request.scope,
                                id,
                                next,
                            )
                            .await?;
                            self.flash = Some((StatusKind::Success, message.into()));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            let html = self.body(request.db, request.scope).await?;
            let mut query = self.list.to_params();
            query.extend(self.columns.params());
            Ok(LiveBody {
                html,
                query,
                ..LiveBody::default()
            })
        })
    }
}
