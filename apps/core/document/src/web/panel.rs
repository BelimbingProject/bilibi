//! The Documents panel on a record page: the documents linked to the record
//! (newest revision first), read through `Documents::list`, which decides
//! which of them the reader may see. Its one write is Add document, which
//! files a document already related to the record through
//! `core.document.create`, from the one-step dialog or, after More details,
//! the New document dialog. Linking, unlinking and everything else happen on
//! the Documents list and record page, so there is one door; View all leads
//! there.
//!
//! Record pages find this panel by the embeds in `contributions.rs` and pass
//! the record in the panel path: `company_id` or `person_id` from the Core
//! company and person pages, `kind` and `id` from a Domain's own record page
//! (the `record.documents` slot).
use super::{
    dialog::{self, NewDocument, QuickDocument},
    event, no_desk_alert, path, render, Pages, Region, INDEX,
};
use crate::{Filter, Reference, LIST_CATEGORY};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::Cell, lists::RecordLink, page::*, params, ActionLink, BuiltinColumn, Button, Card,
    FlexRow, FlexTable, Html, ListColumns, NoticeKind, PanelNotice, SectionHeading, TableEmpty,
};
use serde_json::Value;
use std::collections::HashMap;

bilibi_table_columns::table_columns! { "core/document",
    static DOCUMENTS = bilibi_table_columns::TableColumns::new("core_documents")
        .references(&[
            ("expiry_activity_id", "core_activities"),
            ("expiry_user_id", "users"),
        ]);
}

/// Rows shown; View all opens the Documents list filtered to the record.
const ROWS: i64 = 10;

/// The record the panel is about, from the path its host page passes.
fn record(operation: &str, request: &PageRequest<'_, Scope>) -> Result<Reference> {
    let positive = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| request.path.get(*key))
            .filter(|id| id.parse::<i64>().is_ok_and(|id| id > 0))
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

/// One mounted panel: the record it is about and where it sits on the page.
pub(crate) struct Panel {
    pages: Pages,
    record: Reference,
    anchor: String,
    framed: bool,
    columns: KeptColumns,
    quick: Option<QuickDocument>,
    dialog: Option<NewDocument>,
    uploads: Uploads,
    notice: Option<(NoticeKind, String)>,
}

impl Panel {
    pub(crate) async fn new(
        db: &Db,
        pages: Pages,
        scope: &Scope,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Self> {
        let anchor = request.path.get("panel").ok_or(Error::Invalid)?;
        if anchor.is_empty()
            || !anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid);
        }
        let uploads = dialog::uploads(pages.documents.upload_limit(db, scope).await?);
        // columns: DOCUMENTS
        let columns = ListColumns::mount(
            &format!("{anchor}-table"),
            vec![
                BuiltinColumn::new("name", "Name").grid_field("documents.name"),
                BuiltinColumn::new("category", "Category").grid_field("documents.category"),
                BuiltinColumn::new("revision", "Revision").grid_field("documents.revision"),
                BuiltinColumn::new("publish_date", "Published")
                    .grid_field("documents.publish_date"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::open(
            pages.views.clone(),
            db,
            scope,
            "core-document-panel",
            columns,
            &HashMap::new(),
        )
        .await?;
        Ok(Self {
            pages,
            record: record(request.operation, request)?,
            anchor: anchor.clone(),
            framed: request.framed,
            columns,
            quick: None,
            dialog: None,
            uploads,
            notice: None,
        })
    }

    /// The Add document dialog, opened for this record when the reader may see it.
    async fn open_quick(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        if !self.pages.documents.may_manage(db, scope).await? {
            self.notice = Some((NoticeKind::Error, bilibi_ui::forbidden("create documents")));
            return Ok(());
        }
        if scope.current_company().is_none() {
            self.notice = Some((NoticeKind::Error, crate::model::NO_DESK.into()));
            return Ok(());
        }
        let fixed = self
            .pages
            .records
            .resolve(db, scope, std::slice::from_ref(&self.record))
            .await?
            .into_iter()
            .next();
        if fixed.is_none() {
            self.notice = Some((
                NoticeKind::Error,
                "This record could not be found, so a document cannot be added to it.".into(),
            ));
            return Ok(());
        }
        self.uploads.clear(dialog::UPLOAD);
        self.quick = Some(QuickDocument::new(db, &self.pages, scope, fixed).await?);
        Ok(())
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<Html> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "documents").await?;

        let anchor = &self.anchor.clone();
        let page = self
            .pages
            .documents
            .list(
                db,
                scope,
                &Filter {
                    related: Some(self.record.clone()),
                    page_size: ROWS,
                    ..Filter::default()
                },
            )
            .await?;
        let clock = self.pages.clock(db, scope).await?;
        let codes: Vec<_> = page
            .entries
            .iter()
            .filter_map(|d| d.category.as_deref())
            .collect();
        let categories = self
            .pages
            .picklists
            .labels_for_codes(&**db.get().await?, scope, LIST_CATEGORY, &codes)
            .await?;
        let mut rows = Vec::with_capacity(page.entries.len());
        for d in &page.entries {
            let id = d.id.to_string();
            let category = d
                .category
                .as_deref()
                .map(|code| super::stored_label(code, categories.get(code)))
                .unwrap_or_default();
            rows.push(
                FlexRow::new(&id)
                    .slot(
                        "name",
                        render(RecordLink {
                            workspace: self.framed,
                            kind: crate::MODULE,
                            record_id: &id,
                            href: &path(d.id),
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(&d.name),
                        })?,
                    )
                    .cell(
                        "category",
                        Cell::text(if category.is_empty() {
                            "—"
                        } else {
                            &category
                        }),
                    )
                    .cell("revision", Cell::text(d.revision.to_string()))
                    .cell("publish_date", Cell::text(clock.date(d.publish_date))),
            );
        }
        let list = format!("{INDEX}?related={}:{}", self.record.kind, self.record.id);
        let may_manage = self.pages.documents.may_manage(db, scope).await?;
        let has_desk = scope.current_company().is_some();
        let mut actions = Html::EMPTY;
        if may_manage && has_desk {
            actions.push(&render(Button {
                id: &format!("{anchor}-quick"),
                button_type: "button",
                event: "quick",
                body: Html::text("Add document"),
                ..Button::default()
            })?);
        }
        let heading_id = format!("{anchor}-heading");
        let mut body = render(SectionHeading {
            id: &heading_id,
            title: "Documents",
            actions,
            ..SectionHeading::default()
        })?;
        if may_manage && !has_desk {
            let can_manage_desks = self.pages.can_manage_desks(db, scope).await?;
            body.push(&no_desk_alert(
                &format!("{anchor}-no-desk"),
                can_manage_desks,
            )?);
        }
        let table_id = format!("{anchor}-table");
        DOCUMENTS
            .load(
                db,
                scope,
                &mut self.columns,
                page.entries.iter().map(|document| document.id),
            )
            .await?;
        let client = db.get().await?;
        let mut table = FlexTable::new(&table_id, self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.event = "grid";
        table.target = anchor;
        table.caption = "Documents";
        table.framed = false;
        table.empty = Some(TableEmpty::Content(Html::text("No documents to show.")));
        body.push(&render(table)?);
        if page.total > ROWS {
            body.push(&render(ActionLink {
                id: &format!("{anchor}-all"),
                href: &list,
                body: Html::text(&format!("View all {}", page.total)),
                ..ActionLink::default()
            })?);
        }
        let mut card = Html::EMPTY;
        if let Some((kind, message)) = &self.notice {
            card.push(&render(PanelNotice {
                id: &format!("{anchor}-notice"),
                kind: *kind,
                dismiss_event: "clear_notice",
                class: "mb-2",
                body: Html::text(message),
            })?);
        }
        card.push(&render(Card {
            id: &format!("{anchor}-card"),
            role: "region",
            labelledby: &heading_id,
            body,
            ..Card::default()
        })?);
        if let Some(quick) = &self.quick {
            card.push(&quick.render(
                &self.uploads,
                &words,
                &format!("{anchor}-quick"),
                "close_quick",
                self.framed,
            )?);
        }
        if let Some(dialog) = &self.dialog {
            let revision_words =
                bilibi_grid::RecordWords::load(&**client, scope, "document_revisions").await?;
            card.push(
                &dialog
                    .render(
                        db,
                        &self.pages,
                        scope,
                        &self.uploads,
                        (&words, &revision_words),
                        self.framed,
                    )
                    .await?,
            );
        }
        render(Region {
            id: anchor,
            target: true,
            timezone_request: None,
            body: card,
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    /// Every wakeup, refresh and address change rereads with the reader's
    /// access. Its events are the table's own column and zoom controls and
    /// the Add document and New document dialogs.
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                self.handle(request.db, request.scope, request.credential, value)
                    .await?;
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

impl Panel {
    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let name = event(value)?;
        if let Some(dialog) = &mut self.dialog {
            if dialog
                .event(db, &self.pages, scope, name, value, &mut self.uploads)
                .await?
            {
                return Ok(());
            }
        }
        if let Some(quick) = &mut self.quick {
            if quick.event(db, &self.pages, scope, name, value).await? {
                return Ok(());
            }
        }
        match name {
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(db, scope, &values).await;
            }
            "quick" => self.open_quick(db, scope).await?,
            "close_quick" => {
                if let Some(mut quick) = self.quick.take() {
                    quick.discard(db, &self.pages, scope).await;
                }
                self.uploads.clear(dialog::UPLOAD);
            }
            "quick_create" => {
                let pages = self.pages.shared();
                let Some(quick) = &mut self.quick else {
                    return Ok(());
                };
                if value.get("more").is_some() {
                    let dialog = quick
                        .expand(db, &pages, scope, &mut self.uploads, value)
                        .await?;
                    self.quick = None;
                    self.dialog = Some(dialog);
                } else if let Some(added) = quick
                    .submit(db, &pages, scope, credential, &mut self.uploads, value)
                    .await?
                {
                    self.quick = None;
                    self.notice = Some((
                        NoticeKind::Success,
                        format!("Document “{}” added.", added.name),
                    ));
                }
            }
            "close_modal" => {
                if let Some(mut dialog) = self.dialog.take() {
                    dialog.discard(db, &self.pages, scope).await;
                }
                self.uploads.clear(dialog::UPLOAD);
            }
            "create" => {
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(());
                };
                if dialog
                    .submit(db, &pages, scope, credential, value)
                    .await?
                    .is_some()
                {
                    self.dialog = None;
                    self.notice = Some((NoticeKind::Success, "Document created.".into()));
                }
            }
            "clear_notice" => self.notice = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}
