//! Secondary sections of `/knowledge/articles/{id}`: attachments, related
//! records, translations, revision history, and the translation creation modal.
use super::{
    article::{ArticlePage, LocalizeModal},
    render, revision_path, status_badge_for, Clock, Pages, UPLOAD_FILES,
};
use crate::{ArticleView, Language, Localizations, Revision, ARTICLE_RECORD};

use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::Cell, status_badge, ActionLink, Alert, BadgeKind, BuiltinColumn, Button,
    ButtonVariant, Card, Choice, Cluster, Combobox, ExpandableCard, Field, FlexRow, FlexTable,
    Form, Html, IconButton, InputKind, ListColumns, Modal, ModalWidth, PickerHit, RecordPicker,
    SectionHeading, StatusKind,
};

impl ArticlePage {
    pub(crate) async fn render_files_card(
        &self,
        db: &Db,
        scope: &Scope,
        view: &ArticleView,
        editable: bool,
    ) -> Result<Html> {
        let key = format!("{}:{}", view.revision.id, view.revision.version);
        let mut body = render(SectionHeading {
            id: "knowledge-files-heading",
            title: "Attachments",
            count: (!view.files.is_empty()).then_some(view.files.len()),
            ..SectionHeading::default()
        })?;

        if view.files.is_empty() && !editable {
            body.push(&Html::text("No attachments."));
        } else if !view.files.is_empty() {
            let client = db.get().await?;
            let fresh = self
                .pages
                .knowledge
                .fresh(&**client, scope, crate::VIEW)
                .await?;
            let mut parts = Vec::with_capacity(view.files.len());
            for f in &view.files {
                let readable = self
                    .pages
                    .knowledge
                    .attachment_readable(&**client, &fresh, &f.public_id)
                    .await?;
                let file = if readable {
                    render(ActionLink {
                        id: &format!("knowledge-file-dl-{}", f.public_id),
                        icon: "arrow-down-tray",
                        href: &format!("/media/attachments/{}", f.public_id),
                        title: &format!("Download {}", f.name),
                        body: Html::text(&f.name),
                        ..ActionLink::default()
                    })?
                } else {
                    Html::text(&format!("{} (unavailable)", f.name))
                };
                let mut row = vec![file];
                if editable {
                    row.push(render(IconButton {
                        id: &format!("knowledge-file-rm-{}", f.public_id),
                        event: "remove_file",
                        data_role: "write",
                        name: "key",
                        value: &format!("{}:{key}", f.public_id),
                        aria_label: &format!("Remove {}", f.name),
                        ..IconButton::delete("Remove")
                    })?);
                }
                parts.push(render(Cluster { parts: row })?);
            }
            body.push(&render(Cluster { parts })?);
        }

        if editable {
            let file_input = self
                .uploads
                .input(UPLOAD_FILES, "knowledge-article-upload")
                .label("Add files");
            let actions = if self.uploads.ready(UPLOAD_FILES).is_empty() {
                Html::EMPTY
            } else {
                render(Button {
                    id: "knowledge-upload-submit",
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    working: "Attaching…",
                    body: Html::text("Attach files"),
                    ..Button::default()
                })?
            };
            let mut fields = render(file_input)?;
            fields.push(&render(
                Field::named("key")
                    .id("knowledge-upload-revision")
                    .kind(InputKind::Hidden)
                    .value(&key),
            )?);
            body.push(&render(Form {
                id: "knowledge-upload-form",
                event: "upload_files",
                body: fields,
                actions,
                ..Form::default()
            })?);
        }

        render(Card {
            id: "knowledge-article-files-card",
            role: "region",
            labelledby: "knowledge-files-heading",
            body,
            ..Card::default()
        })
    }

    pub(crate) async fn render_links_card(
        &self,
        db: &mut Db,
        scope: &Scope,
        view: &ArticleView,
        can_author: bool,
    ) -> Result<Html> {
        let source = view.revision.source.as_ref();
        let refs: Vec<_> = source
            .into_iter()
            .chain(
                view.links
                    .iter()
                    .map(|link| &link.record)
                    .filter(|record| Some(*record) != source),
            )
            .cloned()
            .collect();
        let resolved = if refs.is_empty() {
            Vec::new()
        } else {
            self.pages.records.resolve(db, scope, &refs).await?
        };

        let mut body = render(SectionHeading {
            id: "knowledge-links-heading",
            title: "Related records",
            count: (!resolved.is_empty()).then_some(resolved.len()),
            ..SectionHeading::default()
        })?;

        if resolved.is_empty() && !can_author {
            body.push(&Html::text("No related records."));
        } else if !resolved.is_empty() {
            let mut pills = Vec::with_capacity(resolved.len());
            let source_record = resolved.first().filter(|_| source.is_some());
            for (idx, item) in resolved.iter().enumerate() {
                let is_source = source_record.is_some_and(|source| {
                    source.reference.kind == item.reference.kind && source.id == item.id
                });
                let mut pair = vec![render(
                    item.pill(format!("knowledge-related-pill-{idx}"), self.framed),
                )?];
                if is_source {
                    pair.push(Html::text("Source record"));
                }
                if let Some(link) = view
                    .links
                    .iter()
                    .find(|link| can_author && link.record == item.reference)
                {
                    let label = if is_source {
                        "Remove extra link"
                    } else {
                        "Unlink record"
                    };
                    pair.push(render(IconButton {
                        id: &format!("knowledge-unlink-{}", link.id),
                        event: "unlink_record",
                        data_role: "write",
                        name: "link_id",
                        value: &link.id.to_string(),
                        aria_label: label,
                        ..IconButton::new("unlink", label)
                    })?);
                }
                pills.push(render(Cluster { parts: pair })?);
            }
            body.push(&render(Cluster { parts: pills })?);
        }

        if can_author {
            let hits: Vec<PickerHit> =
                search_all_records(db, &self.pages, scope, &self.record_query)
                    .await?
                    .into_iter()
                    .map(|h| PickerHit {
                        value: format!("{}:{}", h.kind, h.id),
                        label: h.label,
                        kind_label: h.kind,
                        instant: None,
                    })
                    .collect();
            let picker = RecordPicker::new(
                "knowledge-link-picker",
                "related",
                "record",
                "Link a record",
                &self.record_query,
                &hits,
                None,
                ("link_record", "clear_record_search"),
                Vec::new(),
            );
            body.push(&render(Form {
                id: "knowledge-link-form",
                event: "search_records",
                change: true,
                body: render(picker)?,
                actions: Html::EMPTY,
                ..Form::default()
            })?);
        }

        render(Card {
            id: "knowledge-article-links-card",
            role: "region",
            labelledby: "knowledge-links-heading",
            body,
            ..Card::default()
        })
    }

    pub(crate) fn render_translations_card(
        &self,
        rev: &Revision,
        locs: &Localizations,
        languages: &[Language],
        can_author: bool,
        can_approve: bool,
    ) -> Result<Html> {
        let taken: Vec<&str> = locs
            .source_language
            .as_deref()
            .into_iter()
            .chain(locs.items.iter().map(|i| i.language.as_str()))
            .collect();
        let can_add_translation = can_author
            && locs.source_language.is_some()
            && languages.iter().any(|l| !taken.contains(&l.code.as_str()));

        let mut actions = Html::EMPTY;
        if let (Some(parent_id), Some(language), Some(source_id), Some(version)) = (
            rev.parent_article_id,
            locs.source_language.as_deref(),
            locs.source_revision_id,
            locs.source_version,
        ) {
            actions.push(&render(ActionLink {
                id: "knowledge-source-article-link",
                href: &revision_path(parent_id, source_id),
                body: Html::text(&format!("Source article ({language})")),
                ..ActionLink::default()
            })?);
            if can_approve
                && locs.source_published
                && rev.active_revision_id == Some(rev.id)
                && locs
                    .source_number
                    .is_some_and(|number| rev.certified_source_number != Some(number))
            {
                actions.push(&render(Button {
                    id: "knowledge-mark-current-btn",
                    button_type: "button",
                    event: "mark_current",
                    data_key: &format!("{source_id}:{version}/{}:{}", rev.id, rev.version),
                    working: "Saving…",
                    body: Html::text("Mark up to date"),
                    ..Button::default()
                })?);
            }
        }
        if can_add_translation {
            actions.push(&render(Button {
                id: "knowledge-open-localize",
                button_type: "button",
                event: "open_localize",
                body: Html::text("Add translation"),
                ..Button::default()
            })?);
        }

        let lang_name = languages
            .iter()
            .find(|l| l.code == rev.language)
            .map_or(rev.language.as_str(), |l| l.name.as_str());
        let summary = if locs.items.is_empty() {
            format!("Written in {lang_name}")
        } else if locs.items.len() == 1 {
            "1 translation".into()
        } else {
            format!("{} translations", locs.items.len())
        };

        let mut body = Html::EMPTY;
        if !actions.is_empty() {
            body.push(&actions);
        }
        if locs.source_language.is_none() {
            body.push(&Html::text("The source article is unavailable."));
        }
        if locs.items.is_empty() {
            body.push(&Html::text("No translations yet."));
        } else {
            let mut parts = Vec::with_capacity(locs.items.len());
            for item in &locs.items {
                let mut row = vec![
                    super::revision_link(
                        item.article_id,
                        item.revision_id,
                        &format!("{} ({})", item.title, item.language),
                        self.framed,
                    )?,
                    status_badge_for(&item.status),
                ];
                if item.outdated {
                    row.push(status_badge(BadgeKind::Warning, "Needs review"));
                }
                parts.push(render(Cluster { parts: row })?);
            }
            body.push(&render(Cluster { parts })?);
        }

        render(ExpandableCard {
            id: "knowledge-translations-card",
            title: "Translations",
            summary: &summary,
            open: rev.parent_article_id.is_some() || !locs.items.is_empty(),
            body,
            ..ExpandableCard::default()
        })
    }

    pub(crate) fn render_revisions_card(
        &self,
        revisions: &[Revision],
        current_number: i32,
        clock: &Clock,
    ) -> Result<Html> {
        // no table: revision history rows of the article already open on this page
        let cols = ListColumns::mount(
            "knowledge-article-revisions",
            vec![
                BuiltinColumn::new("number", "Revision"),
                BuiltinColumn::new("status", "Status"),
                BuiltinColumn::new("created", "Created"),
                BuiltinColumn::new("open", "View"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let mut rows = Vec::with_capacity(revisions.len());
        for r in revisions {
            let open_cell = if r.number == current_number {
                status_badge(BadgeKind::Neutral, "Showing")
            } else {
                render(ActionLink {
                    id: &format!("knowledge-rev-open-{}", r.number),
                    href: &super::revision_path(self.article_id, r.id),
                    body: Html::text("Open"),
                    ..ActionLink::default()
                })?
            };
            rows.push(
                FlexRow::new(r.id.to_string())
                    .cell("number", Cell::text(format!("#{}", r.number)))
                    .slot("status", status_badge_for(&r.status))
                    .cell("created", clock.instant_cell(&r.created_at))
                    .slot("open", open_cell),
            );
        }
        let mut table = FlexTable::new("knowledge-revisions-table", cols.flex_columns(), rows);
        table.framed = false;
        table.caption = "Article revisions";
        table.event = "";
        let summary = if revisions.len() == 1 {
            "1 revision".into()
        } else {
            format!("{} revisions", revisions.len())
        };
        render(ExpandableCard {
            id: "knowledge-revisions-card",
            title: "Revisions",
            summary: &summary,
            open: false,
            body: render(table)?,
            ..ExpandableCard::default()
        })
    }

    pub(crate) fn render_localize_modal(
        state: &LocalizeModal,
        languages: &[Language],
        locs: &Localizations,
        current_lang: &str,
    ) -> Result<Html> {
        let taken: Vec<&str> = locs
            .source_language
            .as_deref()
            .into_iter()
            .chain(std::iter::once(current_lang))
            .chain(locs.items.iter().map(|i| i.language.as_str()))
            .collect();
        let choices: Vec<Choice> = languages
            .iter()
            .filter(|l| !taken.contains(&l.code.as_str()))
            .map(|l| Choice::new(format!("{} ({})", l.name, l.code), &l.code))
            .collect();
        let mut body = Html::EMPTY;
        if let Some(err) = &state.error {
            body.push(&render(Alert {
                id: "knowledge-localize-error",
                kind: StatusKind::Error,
                body: Html::text(err),
                ..Alert::default()
            })?);
        }
        body.push(&render(
            Combobox::new("knowledge-localize-language", "localize[language]")
                .label("Language")
                .value(&state.language)
                .options(choices),
        )?);
        body.push(&render(
            Field::in_form("localize", "title")
                .id("knowledge-localize-title")
                .label("Translated title")
                .value(&state.title)
                .required(),
        )?);
        let mut actions = render(Button {
            id: "knowledge-localize-cancel",
            button_type: "button",
            event: "close_localize",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "knowledge-localize-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Creating…",
            body: Html::text("Create draft"),
            ..Button::default()
        })?);
        let form = render(Form {
            id: "knowledge-localize-form",
            event: "localize_article",
            body,
            actions,
            ..Form::default()
        })?;
        render(Modal {
            id: "knowledge-localize-modal",
            title: "Add translation",
            cancel_event: "close_localize",
            width: ModalWidth::Narrow,
            body: form,
            ..Modal::default()
        })
    }
}

async fn search_all_records(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    text: &str,
) -> Result<Vec<bilibi_records::Hit>> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let kinds: Vec<&str> = pages
        .records
        .kinds()
        .map(|k| k.key)
        .filter(|k| *k != ARTICLE_RECORD)
        .take(bilibi_records::MAX_SEARCH_KINDS)
        .collect();
    if kinds.is_empty() {
        return Ok(Vec::new());
    }
    pages.records.search(db, scope, &kinds, text).await
}
