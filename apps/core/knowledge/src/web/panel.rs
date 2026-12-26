//! Record-page Knowledge panel (`company.knowledge`, `person.knowledge`,
//! `record.knowledge`): lists articles linked to the host record, offers
//! optional suggestions for free-form context (`query`), links existing
//! articles via `RecordPicker`, unlinks in one click, and drafts new pre-linked
//! articles in place.
use super::{
    article_path, audience_badge_for, create_modal::NewArticleModal, event, render,
    status_badge_for, uploads, Pages, Region, REVISIONS, UPLOAD_FILES,
};
use crate::{Reference, ARTICLE_RECORD};
use bilibi_database::{Db, Error, Result};
use bilibi_records::Hit;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, params, BuiltinColumn, Button, ButtonVariant, Card, Cluster, FlexRow, FlexTable, Form,
    Html, IconButton, ListColumns, NoticeKind, PanelNotice, PickerHit, RecordPicker,
    SectionHeading, StatusKind, TableEmpty, Uploads,
};
use serde_json::{json, Value};

fn parse_panel_record(operation: &str, request: &PageRequest<'_, Scope>) -> Result<Reference> {
    let positive = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| request.path.get(*key))
            .filter(|id| id.parse::<i64>().is_ok_and(|n| n > 0))
            .cloned()
            .ok_or(Error::Invalid)
    };
    Ok(match operation {
        "company_panel" => Reference::new("company", positive(&["company_id", "id"])?),
        "person_panel" => Reference::new("person", positive(&["person_id", "id"])?),
        "record_panel" => {
            let kind = request.path.get("kind").ok_or(Error::Invalid)?;
            let id = request.path.get("id").ok_or(Error::Invalid)?;
            if kind.is_empty() || kind.len() > 100 || id.is_empty() || id.len() > 64 {
                return Err(Error::Invalid);
            }
            Reference::new(kind.as_str(), id.as_str())
        }
        _ => return Err(Error::NotFound),
    })
}

pub(crate) struct RecordKnowledgePanel {
    pages: Pages,
    record: Reference,
    anchor: String,
    framed: bool,
    suggestion_text: String,
    columns: ListColumns,
    linking: bool,
    link_query: String,
    link_hits: Vec<Hit>,
    create_modal: Option<NewArticleModal>,
    uploads: Uploads,
    notice: Option<(NoticeKind, String)>,
}

impl RecordKnowledgePanel {
    pub async fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        let anchor = request.path.get("panel").ok_or(Error::Invalid)?;
        if anchor.is_empty()
            || anchor.len() > 100
            || !anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid);
        }
        let suggestion_text = request
            .query
            .get("query")
            .or_else(|| request.path.get("query"))
            .cloned()
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect();
        Ok(Self {
            pages,
            record: parse_panel_record(request.operation, request)?,
            anchor: anchor.clone(),
            framed: request.framed,
            suggestion_text,
            // columns: REVISIONS
            columns: ListColumns::mount(
                &format!("{anchor}-table"),
                vec![
                    BuiltinColumn::new("title", "Article"),
                    BuiltinColumn::new("audience", "Audience"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("actions", "Actions"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            linking: false,
            link_query: String::new(),
            link_hits: Vec::new(),
            create_modal: None,
            uploads: uploads(),
            notice: None,
        })
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<Html> {
        let (can_author, can_publish, _can_approve, _can_manage) =
            self.pages.capabilities(db, scope).await?;
        let governed = self
            .pages
            .knowledge
            .has_active_approval_rule(db, scope)
            .await?;
        let linked = self
            .pages
            .knowledge
            .record_articles(db, scope, &self.record)
            .await?;
        let anchor = self.anchor.clone();

        let mut actions = Html::EMPTY;
        if can_author {
            actions.push(&render(Button {
                id: &format!("{anchor}-link-toggle"),
                button_type: "button",
                event: "toggle_link_picker",
                body: Html::text(if self.linking {
                    "Cancel"
                } else {
                    "Link article"
                }),
                ..Button::default()
            })?);
            actions.push(&render(Button {
                id: &format!("{anchor}-new-article"),
                button_type: "button",
                variant: ButtonVariant::Primary,
                event: "open_create",
                body: Html::text("New article"),
                ..Button::default()
            })?);
        }

        let heading_id = format!("{anchor}-heading");
        let mut body = render(SectionHeading {
            id: &heading_id,
            title: "Knowledge",
            count: Some(linked.len()),
            actions,
            ..SectionHeading::default()
        })?;

        if let Some((kind, msg)) = &self.notice {
            body.push(&render(PanelNotice {
                id: &format!("{anchor}-notice"),
                kind: *kind,
                dismiss_event: "dismiss_notice",
                body: Html::text(msg),
                ..PanelNotice::default()
            })?);
        }

        if self.linking && can_author {
            let hits: Vec<PickerHit> = self
                .link_hits
                .iter()
                .map(|h| PickerHit {
                    value: format!("{}:{}", h.kind, h.id),
                    label: h.label.clone(),
                    kind_label: String::new(),
                    instant: None,
                })
                .collect();
            let picker = RecordPicker::new(
                &format!("{anchor}-picker"),
                "panel_link",
                "article",
                "Find article to link",
                &self.link_query,
                &hits,
                None,
                ("link_record", "clear_link_search"),
                Vec::new(),
            );
            body.push(&render(Form {
                id: &format!("{anchor}-link-form"),
                event: "search_articles",
                change: true,
                body: render(picker)?,
                actions: Html::EMPTY,
                ..Form::default()
            })?);
        }

        let mut rows = Vec::with_capacity(linked.len());
        for article in &linked {
            let rev = &article.revision;

            let mut relation = Vec::new();
            if article.origin {
                relation.push(Html::text("Source record"));
            }
            if can_author && article.linked_record_id.is_some() {
                let label = if article.origin {
                    "Remove extra link"
                } else {
                    "Unlink"
                };
                relation.push(render(IconButton {
                    id: &format!("{anchor}-unlink-{}", rev.article_id),
                    event: "unlink_record",
                    name: "article_id",
                    value: &rev.article_id.to_string(),
                    aria_label: &format!("Unlink {}", rev.title),
                    ..IconButton::new("unlink", label)
                })?);
            }
            rows.push(
                FlexRow::new(rev.id.to_string())
                    .slot(
                        "title",
                        super::article_link(rev.article_id, &rev.title, self.framed)?,
                    )
                    .slot(
                        "audience",
                        audience_badge_for(&rev.audience, rev.for_support),
                    )
                    .slot("status", status_badge_for(&rev.status))
                    .slot("actions", render(Cluster { parts: relation })?),
            );
        }

        REVISIONS
            .load(
                db,
                scope,
                &mut self.columns,
                linked.iter().map(|r| r.revision.id),
            )
            .await?;
        let table_id = format!("{anchor}-table");
        let mut table = FlexTable::new(&table_id, self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.event = "panel_grid";
        table.target = &anchor;
        table.caption = "Linked knowledge articles";
        table.framed = false;
        table.class = "ui-before";
        table.empty = Some(TableEmpty::Content(Html::text(
            "No articles linked to this record yet.",
        )));
        body.push(&render(table)?);

        if !self.suggestion_text.trim().is_empty() {
            let suggestions: Vec<_> = self
                .pages
                .knowledge
                .suggest_for_text(db, scope, &self.suggestion_text, 5)
                .await?
                .into_iter()
                .filter(|s| !linked.iter().any(|l| l.revision.article_id == s.article_id))
                .collect();
            if !suggestions.is_empty() {
                let mut sug_parts = Vec::with_capacity(suggestions.len());
                for sug in &suggestions {
                    let mut pair = vec![super::article_link(
                        sug.article_id,
                        &sug.title,
                        self.framed,
                    )?];
                    if can_author {
                        pair.push(render(Button {
                            id: &format!("{anchor}-sug-link-{}", sug.article_id),
                            button_type: "button",
                            event: "link_record",
                            name: "article_id",
                            value: &sug.article_id.to_string(),
                            working: "Linking…",
                            body: Html::text("Link"),
                            ..Button::default()
                        })?);
                    }
                    sug_parts.push(render(Cluster { parts: pair })?);
                }
                body.push(&render(Cluster { parts: sug_parts })?);
            }
        }

        if let Some(modal) = &self.create_modal {
            let languages = self.pages.knowledge.languages(db, scope).await?;
            let templates = self.pages.knowledge.templates(db, scope).await?;
            let categories = {
                let client = db.get().await?;
                let fresh = self
                    .pages
                    .knowledge
                    .fresh(&**client, scope, crate::VIEW)
                    .await?;
                crate::categories::categories_on(&**client, &fresh, "internal").await?
            };
            body.push(&modal.render(
                &anchor,
                &categories,
                &languages,
                &templates,
                &self.uploads,
                governed,
                can_publish,
            )?);
        }

        let card = render(Card {
            id: &format!("{anchor}-card"),
            role: "region",
            labelledby: &heading_id,
            body,
            ..Card::default()
        })?;
        render(Region {
            id: &anchor,
            target: true,
            body: card,
        })
    }

    async fn handle_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        match event(value)? {
            "dismiss_notice" => {
                self.notice = None;
            }
            "panel_grid" => {
                let vals = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(&vals);
            }
            "toggle_link_picker" => {
                self.linking = !self.linking;
                if self.linking {
                    self.link_hits = self
                        .pages
                        .records
                        .search(db, scope, &[ARTICLE_RECORD], "")
                        .await
                        .unwrap_or_default();
                } else {
                    self.link_query.clear();
                    self.link_hits.clear();
                }
            }
            "clear_link_search" => {
                self.link_query.clear();
                self.link_hits.clear();
            }
            "search_articles" => {
                let form = params::form_values_checked(value, "panel_link", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let q: String = form
                    .get("article_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                if q != self.link_query {
                    self.link_query = q;
                    self.link_hits = if self.link_query.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.pages
                            .records
                            .search(db, scope, &[ARTICLE_RECORD], &self.link_query)
                            .await?
                    };
                }
            }
            "link_record" => {
                let article_id = if let Some(raw_rec) = value["record"].as_str() {
                    raw_rec
                        .rsplit_once(':')
                        .map_or(raw_rec, |(_, id)| id)
                        .parse::<i64>()
                        .ok()
                } else {
                    value["article_id"]
                        .as_str()
                        .and_then(|s| s.parse::<i64>().ok())
                }
                .filter(|n| *n > 0)
                .ok_or(Error::Invalid)?;

                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "link_record",
                        "core.knowledge.article.link",
                        json!({"article_id": article_id, "record": self.record}),
                        "The article could not be linked.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.linking = false;
                        self.link_query.clear();
                        self.link_hits.clear();
                        self.notice = Some((NoticeKind::Success, "Article linked.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((NoticeKind::Error, err.text()));
                    }
                }
            }
            "unlink_record" => {
                let article_id = value["article_id"]
                    .as_str()
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                let links = self
                    .pages
                    .knowledge
                    .record_articles(db, scope, &self.record)
                    .await?;
                let link = links
                    .iter()
                    .find(|link| link.revision.article_id == article_id)
                    .ok_or(Error::NotFound)?;
                let record_id = link.linked_record_id.as_deref().ok_or(Error::NotFound)?;
                let record = Reference::new(self.record.kind.as_str(), record_id);
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "unlink_record",
                        "core.knowledge.article.unlink",
                        json!({"article_id": article_id, "record": record}),
                        "The article could not be unlinked.",
                    )
                    .await?
                {
                    Ok(_) => {
                        let message = if link.origin {
                            "Link removed. This is still the source record."
                        } else {
                            "Link removed."
                        };
                        self.notice = Some((NoticeKind::Success, message.into()));
                    }
                    Err(err) => {
                        self.notice = Some((NoticeKind::Error, err.text()));
                    }
                }
            }
            "open_create" => {
                let langs = self.pages.knowledge.languages(db, scope).await?;
                let base = langs
                    .iter()
                    .find(|l| l.is_base)
                    .map_or_else(|| "en".into(), |l| l.code.clone());
                self.uploads.clear(UPLOAD_FILES);
                self.create_modal = Some(NewArticleModal::for_record(self.record.clone(), base));
            }
            "close_create" => {
                self.uploads.clear(UPLOAD_FILES);
                self.create_modal = None;
            }
            "draft_article_change" => {
                if let Some(modal) = &mut self.create_modal {
                    modal.apply_change(db, &self.pages, scope, value).await?;
                }
            }
            "create_article" => {
                if let Some(modal) = &mut self.create_modal {
                    if let Some(article_id) = modal
                        .submit(db, &self.pages, scope, credential, &mut self.uploads, value)
                        .await?
                    {
                        self.create_modal = None;
                        return Ok(Some(LiveBody {
                            redirect: Some(article_path(article_id)),
                            flash: Some((StatusKind::Success, "Article saved.".into())),
                            ..LiveBody::default()
                        }));
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}

impl LiveState<Scope, Error> for RecordKnowledgePanel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                if let Some(body) = self
                    .handle_event(request.db, request.scope, request.credential, value)
                    .await?
                {
                    return Ok(body);
                }
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?.to_string(),
                ..LiveBody::default()
            })
        })
    }

    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
