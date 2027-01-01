//! `/knowledge/articles/{id}`: read-first, edit-in-place article record page,
//! with inline facts (`InlineEdit`, `InlineChoice`), rendered CommonMark
//! (`bilibi_ui::Markdown`) + in-place section editing (`InlineSection`),
//! usefulness votes, private attachments, related records, translations,
//! revisions.
use super::{
    audience_badge_for, audience_label, render, revision_path, status_badge_for, tags::TagsEdit,
    uploads, Clock, DetailShell, Pages, INDEX,
};
use crate::{Category, RatingSummary, Revision};

use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, status_badge, ActionLink, Alert, BackLink, BadgeKind, Button, ButtonVariant, Card,
    Choice, Cluster, Combobox, CommitStates, ConfirmDialog, Fact, Facts, Field, Form, Header, Html,
    IconButton, IconContext, InlineChoice, InlineEdit, InlineField, InlineSection, InputKind,
    LivePanelStack, Markdown, PageVariant, SectionHeading, StatusKind, Uploads,
};
use std::collections::HashMap;

#[derive(Clone, Default)]
pub(crate) struct LocalizeModal {
    pub language: String,
    pub title: String,
    pub error: Option<String>,
}

pub(crate) struct ArticlePage {
    pub(crate) pages: Pages,
    pub(crate) article_id: i64,
    pub(crate) selected_revision: Option<i64>,
    pub(crate) framed: bool,
    pub(crate) browser_zone: Option<String>,
    zone_request: String,
    pub(crate) statuses: CommitStates,
    pub(crate) editing_body: bool,
    pub(crate) shown: (i64, i64),
    pub(crate) edit_base: (i64, i64),
    pub(crate) body_draft: String,
    pub(crate) questions_draft: String,
    pub(crate) body_error: Option<String>,
    pub(super) tags_edit: Option<TagsEdit>,
    pub(crate) confirm_delete: Option<(i64, i64)>,
    pub(crate) localize_modal: Option<LocalizeModal>,
    pub(crate) record_query: String,
    pub(crate) uploads: Uploads,
    pub(crate) notice: Option<(StatusKind, String)>,
}

pub(crate) const INLINE_FIELDS: &[(&str, &str)] = &[
    ("title", "Title"),
    ("audience", "Audience"),
    ("category_id", "Category"),
    ("summary", "Summary"),
    ("review_due_on", "Review due"),
    ("expires_at", "Expires"),
];

pub(crate) fn field_label(key: &str) -> &'static str {
    INLINE_FIELDS
        .iter()
        .find(|(k, _)| *k == key)
        .map_or("Field", |(_, label)| label)
}

/// Sample questions as one per line; one that spans lines is quoted.
pub(super) fn format_questions(questions: &[String]) -> String {
    questions
        .iter()
        .map(|question| {
            if question.starts_with('"') || question.contains(['\r', '\n']) {
                serde_json::Value::String(question.clone()).to_string()
            } else {
                question.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn parse_questions(mut input: &str) -> Option<Vec<String>> {
    let space = |c: char| c != '\n' && c.is_whitespace();
    let mut questions = Vec::new();
    loop {
        input = input.trim_start_matches(space);
        if input.starts_with('"') {
            let mut quoted = serde_json::Deserializer::from_str(input).into_iter::<String>();
            questions.push(quoted.next()?.ok()?);
            input = input[quoted.byte_offset()..].trim_start_matches(space);
            if input.is_empty() {
                return Some(questions);
            }
            input = input.strip_prefix('\n')?;
        } else {
            let (question, rest) = input.split_once('\n').unwrap_or((input, ""));
            let question = question.trim();
            if !question.is_empty() {
                questions.push(question.to_owned());
            }
            if rest.is_empty() {
                return Some(questions);
            }
            input = rest;
        }
    }
}

pub(super) fn selected_revision(query: &HashMap<String, String>) -> Result<Option<i64>> {
    query
        .get("revision")
        .map(|value| {
            value
                .parse()
                .ok()
                .filter(|id| *id > 0)
                .ok_or(Error::NotFound)
        })
        .transpose()
}

pub(super) fn can_edit_revision(
    rev: &Revision,
    user: i64,
    can_author: bool,
    can_manage: bool,
) -> bool {
    can_author
        && rev.status != "in_review"
        && (matches!(rev.status.as_str(), "published" | "expired")
            || rev.author_id == user
            || can_manage)
}

impl ArticlePage {
    pub async fn new(
        db: &mut Db,
        pages: Pages,
        scope: &Scope,
        article_id: i64,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let mut selected_revision = selected_revision(query)?;
        {
            let client = db.get().await?;
            let fresh = pages.knowledge.fresh(&**client, scope, crate::VIEW).await?;
            if let Some(id) = selected_revision {
                let revision = crate::store::revision(&**client, &fresh, id).await?;
                if revision.article_id != article_id {
                    return Err(Error::NotFound);
                }
            } else {
                let active = pages
                    .knowledge
                    .revision_on(&**client, &fresh, article_id, None)
                    .await?;
                // The canonical address follows the same live-first choice as global search.
                selected_revision = active.published_revision_id.filter(|id| *id != active.id);
            }
        }
        if selected_revision.is_none() {
            let _ = pages.knowledge.record_view(db, scope, article_id).await;
        }
        Ok(Self {
            pages,
            article_id,
            selected_revision,
            framed,
            browser_zone: None,
            zone_request: uuid::Uuid::new_v4().to_string(),
            statuses: CommitStates::default(),
            editing_body: false,
            shown: (0, 0),
            edit_base: (0, 0),
            body_draft: String::new(),
            questions_draft: String::new(),
            body_error: None,
            tags_edit: None,
            confirm_delete: None,
            localize_modal: None,
            record_query: String::new(),
            uploads: uploads(),
            notice: None,
        })
    }

    pub(crate) fn apply_params(&mut self, query: &HashMap<String, String>) -> Result<()> {
        self.selected_revision = selected_revision(query)?;
        Ok(())
    }

    pub(crate) async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let (can_author, can_publish, can_approve, can_manage) =
            self.pages.capabilities(db, scope).await?;
        let governed = self
            .pages
            .knowledge
            .has_active_approval_rule(db, scope)
            .await?;
        let clock = self.pages.clock(db, scope).await?;

        let (view, active_rev, categories, who_can_read) = {
            let client = db.get().await?;
            let fresh = self
                .pages
                .knowledge
                .fresh(&**client, scope, crate::VIEW)
                .await?;
            let active_rev = self
                .pages
                .knowledge
                .revision_on(&**client, &fresh, self.article_id, None)
                .await?;
            let revision = if let Some(id) = self.selected_revision {
                let revision = crate::store::revision(&**client, &fresh, id).await?;
                if revision.article_id != self.article_id {
                    return Err(Error::NotFound);
                }
                revision
            } else {
                active_rev.clone()
            };
            let view = self
                .pages
                .knowledge
                .article_view_for_revision_on(&**client, &fresh, revision, false, &[])
                .await?;
            let cats = crate::categories::categories_on(&**client, &fresh, "internal").await?;
            let who = match view.revision.category_id {
                Some(id) => {
                    let limits = crate::readers::readers_on(&**client, fresh.tenant()).await?;
                    crate::readers::who_can_read(id, &cats.iter().collect::<Vec<_>>(), &limits)
                }
                None => None,
            };
            (view, active_rev, cats, who)
        };
        let rev = &view.revision;
        self.shown = (rev.id, rev.version);
        let is_active_view = rev.id == active_rev.id;
        let editable =
            is_active_view && can_edit_revision(rev, scope.user(), can_author, can_manage);
        if !editable {
            self.tags_edit = None;
        }

        let languages = self.pages.knowledge.languages(db, scope).await?;
        let localizations = self
            .pages
            .knowledge
            .localizations(db, scope, self.article_id)
            .await?;
        let revisions = self
            .pages
            .knowledge
            .revisions(db, scope, self.article_id)
            .await?;
        let rating = self
            .pages
            .knowledge
            .rating(db, scope, self.article_id)
            .await?;
        let names = self.pages.user_names(db, scope, &[rev.author_id]).await?;
        let author_name = names
            .get(&rev.author_id)
            .cloned()
            .unwrap_or_else(|| format!("#{}", rev.author_id));

        let mut title_actions = status_badge_for(&rev.status);
        title_actions.push(&Html::text(" "));
        title_actions.push(&audience_badge_for(&rev.audience, rev.for_support));
        if rev
            .published_revision_id
            .is_some_and(|pub_id| pub_id != rev.id)
        {
            title_actions.push(&Html::text(" "));
            title_actions.push(&status_badge(
                BadgeKind::Success,
                "Another revision is live",
            ));
        }

        let mut header_actions = render(BackLink {
            id: "knowledge-article-back",
            href: INDEX,
            title: "Back to knowledge",
            ..BackLink::default()
        })?;
        let hidden_draft = if is_active_view && can_manage {
            let client = db.get().await?;
            self.pages
                .knowledge
                .clearable_draft(&**client, scope, self.article_id)
                .await?
        } else {
            None
        };
        if is_active_view && !self.editing_body {
            let key = format!("{}:{}", rev.id, rev.version);
            if rev.status == "draft" && (can_publish || (governed && can_author)) {
                let (label, working) = if governed {
                    ("Submit for review", "Submitting…")
                } else {
                    ("Publish", "Publishing…")
                };
                header_actions.push(&render(Button {
                    id: "knowledge-article-publish",
                    button_type: "button",
                    variant: ButtonVariant::Primary,
                    event: "transition_article",
                    name: "key",
                    value: &format!("{}:{key}", if governed { "in_review" } else { "publish" }),
                    working,
                    body: Html::text(label),
                    ..Button::default()
                })?);
            } else if rev.status == "approved" && can_publish {
                header_actions.push(&render(Button {
                    id: "knowledge-article-publish-now",
                    button_type: "button",
                    variant: ButtonVariant::Primary,
                    event: "transition_article",
                    name: "key",
                    value: &format!("publish:{key}"),
                    working: "Publishing…",
                    body: Html::text("Publish now"),
                    ..Button::default()
                })?);
            } else if rev.status == "in_review" && (rev.author_id == scope.user() || can_manage) {
                header_actions.push(&render(Button {
                    id: "knowledge-article-recall",
                    button_type: "button",
                    event: "transition_article",
                    name: "key",
                    value: &format!("draft:{key}"),
                    working: "Returning…",
                    body: Html::text("Return to draft"),
                    ..Button::default()
                })?);
            }
            if let Some(id) = rev
                .published_revision_id
                .filter(|_| can_publish || can_approve)
            {
                let version = if id == rev.id {
                    rev.version
                } else {
                    let client = db.get().await?;
                    crate::store::revision(&**client, scope, id).await?.version
                };
                header_actions.push(&render(Button {
                    id: "knowledge-article-unpublish",
                    button_type: "button",
                    event: "transition_article",
                    name: "key",
                    value: &format!("unpublish:{id}:{version}"),
                    working: "Unpublishing…",
                    body: Html::text("Unpublish"),
                    ..Button::default()
                })?);
            }
            if let Some((id, version)) = hidden_draft {
                header_actions.push(&render(Button {
                    id: "knowledge-article-delete-hidden",
                    button_type: "button",
                    variant: ButtonVariant::Danger,
                    event: "ask_delete_article",
                    name: "key",
                    value: &format!("{id}:{version}"),
                    body: Html::text("Delete hidden draft"),
                    ..Button::default()
                })?);
            }
            if !matches!(rev.status.as_str(), "published" | "in_review")
                && can_author
                && (rev.author_id == scope.user() || can_manage)
            {
                header_actions.push(&render(Button {
                    id: "knowledge-article-delete",
                    button_type: "button",
                    variant: ButtonVariant::Danger,
                    event: "ask_delete_article",
                    name: "key",
                    value: &key,
                    body: Html::text(if rev.status == "draft" {
                        "Delete draft"
                    } else {
                        "Delete revision"
                    }),
                    ..Button::default()
                })?);
            }
        }

        let mut page_body = render(Header {
            title: Html::text(&format!("#{} · {}", rev.article_id, rev.title)),
            title_actions,
            actions: header_actions,
            ..Header::default()
        })?;

        let mut parts = Vec::new();
        if !is_active_view {
            let mut alert_body = Html::text(&format!("Revision #{}. ", rev.number));
            alert_body.push(&render(ActionLink {
                id: "knowledge-open-current-revision",
                href: &revision_path(self.article_id, active_rev.id),
                body: Html::text(if active_rev.status == "draft" {
                    "Open draft"
                } else {
                    "Open latest revision"
                }),
                ..ActionLink::default()
            })?);
            parts.push(render(Alert {
                id: "knowledge-historical-banner",
                kind: StatusKind::Info,
                body: alert_body,
                ..Alert::default()
            })?);
        }

        parts.push(self.render_body_card(rev, &rating, editable, can_publish, governed)?);
        parts.push(self.render_facts_card(
            rev,
            &categories,
            who_can_read.as_deref(),
            &languages,
            &clock,
            &author_name,
            editable,
        )?);
        parts.push(self.render_files_card(db, scope, &view, editable).await?);
        parts.push(self.render_links_card(db, scope, &view, can_author).await?);
        parts.push(self.render_translations_card(
            rev,
            &localizations,
            &languages,
            can_author,
            can_approve,
        )?);
        parts.push(self.render_revisions_card(&revisions, rev.number, &clock)?);

        page_body.push(&render(LivePanelStack {
            parts: &parts,
            panel_ids: &[],
        })?);

        let clears_hidden = self.confirm_delete.is_some() && self.confirm_delete == hidden_draft;
        if !clears_hidden && self.confirm_delete.is_some_and(|base| base != self.shown) {
            self.confirm_delete = None;
            self.notice = Some((StatusKind::Error, bilibi_ui::stale_record().into()));
        }
        if self.confirm_delete.is_some() {
            let consequence = if clears_hidden {
                format!("Delete the hidden draft of “{}”?", rev.title)
            } else {
                format!("Delete revision #{} of “{}”?", rev.number, rev.title)
            };
            page_body.push(&render(
                ConfirmDialog {
                    id: "knowledge-article-confirm-delete",
                    consequence: &consequence,
                    detail: if clears_hidden {
                        "You cannot read this draft, because it is in a category limited to others. The published article stays."
                    } else if revisions.len() <= 1 {
                        "This deletes the entire article."
                    } else {
                        ""
                    },
                    confirm: "Delete",
                    working: "Deleting…",
                    confirm_event: "delete_article",
                    cancel_event: "cancel_delete_article",
                }
                .destructive(),
            )?);
        }

        if localizations.source_language.is_none() {
            self.localize_modal = None;
        }
        if let Some(modal) = &self.localize_modal {
            page_body.push(&Self::render_localize_modal(
                modal,
                &languages,
                &localizations,
                &rev.language,
            )?);
        }

        let id_str = self.article_id.to_string();
        let html = render(bilibi_ui::Page {
            id: "knowledge-article-page",
            variant: PageVariant::Detail,
            body: render(DetailShell {
                id: &id_str,
                timezone_request: if self.browser_zone.is_none() {
                    &self.zone_request
                } else {
                    ""
                },
                body: page_body,
            })?,
            ..bilibi_ui::Page::default()
        })?
        .to_string();

        let split = rev.published_revision_id.is_some()
            && rev.published_revision_id != rev.active_revision_id;
        let query = match self.selected_revision.or(split.then_some(rev.id)) {
            Some(num) => HashMap::from([("revision".into(), num.to_string())]),
            None => HashMap::new(),
        };
        Ok(LiveBody {
            html,
            query,
            notice: self.notice.take(),
            rows: 1,
            ..LiveBody::default()
        })
    }

    fn inline_field(
        &self,
        rev: &Revision,
        name: &str,
        label: &str,
        value: impl Into<String>,
        editable: bool,
    ) -> InlineField {
        let mut f = InlineField::new(format!("knowledge-fact-{name}"), name, label, value)
            .version(rev.version)
            .status(self.statuses.get(name));
        f.id_value = rev.id.to_string();
        if !editable {
            f = f.readonly();
        }
        f
    }

    fn render_facts_card(
        &self,
        rev: &Revision,
        categories: &[Category],
        who_can_read: Option<&str>,
        languages: &[crate::Language],
        clock: &Clock,
        author_name: &str,
        editable: bool,
    ) -> Result<Html> {
        let cat_label = rev
            .category_id
            .and_then(|id| categories.iter().find(|c| c.id == id))
            .map_or("No category", |c| c.name.as_str());
        let mut cat_choices = vec![Choice::new("No category", "")];
        for c in categories {
            cat_choices.push(Choice::new(&c.name, c.id.to_string()));
        }
        let cat_val = rev
            .category_id
            .map_or_else(String::new, |id| id.to_string());

        let instant = crate::publishing::parse_instant(&rev.expires_at)?;
        let zone = clock
            .0
            .clock(self.browser_zone.as_deref(), jiff::Timestamp::now())
            .timezone;
        let tz = jiff::tz::TimeZone::get(&zone).map_err(|_| Error::Internal)?;
        let local = instant
            .map(|at| at.to_zoned(tz).strftime("%Y-%m-%dT%H:%M").to_string())
            .unwrap_or_default();
        let mut expiry = self
            .inline_field(rev, "expires_at", "Expires", local, editable)
            .input_type("datetime-local")
            .allow_empty();
        expiry.timezone = zone;
        expiry.comparison_value = Some(instant.map(|at| at.to_string()).unwrap_or_default());
        expiry.display_html = Some(clock.instant_html("knowledge-expires-at", &rev.expires_at)?);
        let mut items = vec![
            Fact {
                title: "Title",
                id: "knowledge-fact-cell-title",
                value: render(InlineEdit {
                    field: self.inline_field(rev, "title", "Title", &rev.title, editable),
                })?,
            },
            Fact {
                title: "Audience",
                id: "knowledge-fact-cell-audience",
                value: render(InlineChoice {
                    field: self.inline_field(rev, "audience", "Audience", &rev.audience, editable),
                    display: Html::text(audience_label(&rev.audience)),
                    editor: render(
                        Combobox::new("knowledge-edit-audience", "audience")
                            .value(&rev.audience)
                            .options(vec![
                                Choice::new("Internal", "internal"),
                                Choice::new("Partner (staff only)", "partner"),
                                Choice::new("External", "external"),
                            ]),
                    )?,
                })?,
            },
        ];

        if rev.audience != "external" {
            items.push(Fact {
                title: "Support playbook",
                id: "knowledge-fact-cell-support",
                value: render(bilibi_ui::Toggle {
                    id: "knowledge-toggle-support",
                    label: "Support playbook",
                    on: rev.for_support,
                    event: "toggle_support",
                    disabled: !editable,
                    name: "key",
                    value: &format!("{}:{}:{}", !rev.for_support, rev.id, rev.version),
                })?,
            });
        }

        items.extend([Fact {
            title: "Category",
            id: "knowledge-fact-cell-category",
            value: render(InlineChoice {
                field: self
                    .inline_field(rev, "category_id", "Category", &cat_val, editable)
                    .allow_empty(),
                display: Html::text(cat_label),
                editor: render(
                    Combobox::new("knowledge-edit-category", "category_id")
                        .value(&cat_val)
                        .options(cat_choices),
                )?,
            })?,
        }]);
        // A limit also keeps customers out, whatever the audience says.
        if let Some(who) = who_can_read {
            let who = if rev.audience == "external" {
                format!("{who}. Customers cannot read this article.")
            } else {
                who.to_owned()
            };
            items.push(Fact {
                title: "Who can read",
                id: "knowledge-fact-cell-readers",
                value: Html::text(&who),
            });
        }
        items.extend([
            Fact {
                title: "Summary",
                id: "knowledge-fact-cell-summary",
                value: render(InlineEdit {
                    field: self
                        .inline_field(rev, "summary", "Summary", &rev.summary, editable)
                        .allow_empty()
                        .placeholder("Add a short summary"),
                })?,
            },
            Fact {
                title: "Tags",
                id: "knowledge-fact-cell-tags",
                value: self.tags_fact(rev, editable)?,
            },
            Fact {
                title: "Review due",
                id: "knowledge-fact-cell-review-due",
                value: render(InlineEdit {
                    field: self
                        .inline_field(
                            rev,
                            "review_due_on",
                            "Review due",
                            &rev.review_due_on,
                            editable,
                        )
                        .input_type("date")
                        .display_value(if rev.review_due_on.is_empty() {
                            "—".into()
                        } else {
                            clock.date_text(&rev.review_due_on)
                        })
                        .allow_empty(),
                })?,
            },
            Fact {
                title: "Expires",
                id: "knowledge-fact-cell-expires",
                value: render(InlineEdit { field: expiry })?,
            },
            Fact {
                title: "Language",
                id: "knowledge-fact-cell-language",
                value: Html::text(
                    &languages
                        .iter()
                        .find(|l| l.code == rev.language)
                        .map_or_else(
                            || rev.language.clone(),
                            |l| format!("{} ({})", l.name, l.code),
                        ),
                ),
            },
            Fact {
                title: "Sample questions",
                id: "knowledge-fact-cell-questions",
                value: Html::text(&if rev.questions.is_empty() {
                    "—".into()
                } else {
                    rev.questions.join(" · ")
                }),
            },
            Fact {
                title: "Revision",
                id: "knowledge-fact-cell-revision",
                value: Html::text(&format!("#{}", rev.number)),
            },
            Fact {
                title: "Author",
                id: "knowledge-fact-cell-author",
                value: Html::text(author_name),
            },
            Fact {
                title: "Published",
                id: "knowledge-fact-cell-published",
                value: clock.instant_html("knowledge-published-at", &rev.published_at)?,
            },
            Fact {
                title: "Views",
                id: "knowledge-fact-cell-views",
                value: Html::text(&rev.view_count.to_string()),
            },
        ]);

        let mut body = render(SectionHeading {
            id: "knowledge-facts-heading",
            title: "Details",
            ..SectionHeading::default()
        })?;
        body.push(&render(Facts {
            id: "knowledge-article-facts",
            items,
        })?);
        render(Card {
            id: "knowledge-article-facts-card",
            role: "region",
            labelledby: "knowledge-facts-heading",
            body,
            ..Card::default()
        })
    }

    fn render_body_card(
        &self,
        rev: &Revision,
        rating: &RatingSummary,
        editable: bool,
        can_publish: bool,
        governed: bool,
    ) -> Result<Html> {
        let revision_key = format!("{}:{}", rev.id, rev.version);
        let mut heading_actions = Html::EMPTY;
        if editable && !self.editing_body {
            heading_actions.push(&render(IconButton {
                id: "knowledge-edit-body-btn",
                context: IconContext::Inline,
                event: "open_edit_body",
                name: "key",
                value: &revision_key,
                aria_label: "Edit article",
                ..IconButton::edit("Edit")
            })?);
        }
        let mut inner = render(SectionHeading {
            id: "knowledge-body-heading",
            title: "Article",
            actions: heading_actions,
            ..SectionHeading::default()
        })?;

        if self.editing_body {
            let mut fields = Html::EMPTY;
            if let Some(err) = &self.body_error {
                fields.push(&render(Alert {
                    id: "knowledge-body-error",
                    kind: StatusKind::Error,
                    body: Html::text(err),
                    ..Alert::default()
                })?);
            }
            fields.push(&render(
                Field::in_form("content", "body_markdown")
                    .id("knowledge-body-textarea")
                    .kind(InputKind::Textarea)
                    .label("Body")
                    .value(&self.body_draft),
            )?);
            fields.push(&render(
                Field::in_form("content", "questions")
                    .id("knowledge-questions-textarea")
                    .kind(InputKind::Textarea)
                    .label("Sample questions (one per line)")
                    .hint(r#"For a question with a line break, use double quotes and type \n for the break."#)
                    .value(&self.questions_draft),
            )?);
            let mut actions = render(Button {
                id: "knowledge-body-cancel",
                button_type: "button",
                event: "cancel_edit_body",
                body: Html::text("Cancel"),
                ..Button::default()
            })?;
            actions.push(&render(Button {
                id: "knowledge-body-save",
                button_type: "submit",
                working: "Saving…",
                body: Html::text("Save draft"),
                ..Button::default()
            })?);
            if editable && (governed || can_publish) {
                actions.push(&render(Button {
                    id: "knowledge-body-publish",
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    name: "content[mode]",
                    value: if governed { "in_review" } else { "publish" },
                    working: "Saving…",
                    body: Html::text(if governed {
                        "Submit for review"
                    } else {
                        "Publish"
                    }),
                    ..Button::default()
                })?);
            }
            inner.push(&render(Form {
                id: "knowledge-body-form",
                event: "save_article",
                body: fields,
                actions,
                ..Form::default()
            })?);
        } else {
            if rev.body_markdown.trim().is_empty() {
                if editable {
                    inner.push(&render(Button {
                        id: "knowledge-write-body-btn",
                        button_type: "button",
                        event: "open_edit_body",
                        data_key: &revision_key,
                        body: Html::text("Write article"),
                        ..Button::default()
                    })?);
                } else {
                    inner.push(&Html::text("No content yet."));
                }
            } else {
                inner.push(&render(Markdown::new(&rev.body_markdown))?);
            }

            inner.push(&render(bilibi_ui::CommitOutcome::saved(
                "knowledge-body-saved",
                self.statuses.get("body_markdown"),
            ))?);

            if rev.published_revision_id == Some(rev.id) && rating.revision_id == rev.id {
                let yes_variant = if rating.own_vote == Some(true) {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                };
                let no_variant = if rating.own_vote == Some(false) {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                };
                let yes_val = if rating.own_vote == Some(true) {
                    "clear"
                } else {
                    "yes"
                };
                let no_val = if rating.own_vote == Some(false) {
                    "clear"
                } else {
                    "no"
                };
                let vote_parts = vec![
                    Html::text("Helpful?"),
                    render(Button {
                        id: "knowledge-rate-yes",
                        button_type: "button",
                        variant: yes_variant,
                        event: "rate_article",
                        name: "vote",
                        data_key: &rev.id.to_string(),
                        value: yes_val,
                        working: "Saving…",
                        body: Html::text(&format!("Useful ({})", rating.useful_count)),
                        ..Button::default()
                    })?,
                    render(Button {
                        id: "knowledge-rate-no",
                        button_type: "button",
                        variant: no_variant,
                        event: "rate_article",
                        name: "vote",
                        data_key: &rev.id.to_string(),
                        value: no_val,
                        working: "Saving…",
                        body: Html::text(&format!("Not useful ({})", rating.not_useful_count)),
                        ..Button::default()
                    })?,
                ];
                inner = render(super::Stack {
                    parts: vec![inner, render(Cluster { parts: vote_parts })?],
                })?;
            }
        }

        let section = render(InlineSection {
            id: "knowledge-body-inline-section".into(),
            editing: self.editing_body,
            cancel_event: "cancel_edit_body".into(),
            body: inner,
        })?;
        render(Card {
            id: "knowledge-article-body-card",
            role: "region",
            labelledby: "knowledge-body-heading",
            body: section,
            ..Card::default()
        })
    }
}
