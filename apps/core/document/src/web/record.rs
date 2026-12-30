//! `/documents/{id}`: one document, read first and edited in place, with its
//! revisions (newest first, New revision) and the records it relates to
//! (link with the picker, Unlink). Unlink and Delete ask first; every write
//! calls its contract through `PageContracts`.
mod custom;
mod events;
mod facts;
mod sections;
use super::{
    customers::{self, Sharing},
    dialog::{self, NewRevision},
    event, file_path, path, reminder, render, size, Clock, Pages, Refusal, Region, INDEX,
};
use crate::{
    store, Document, Duplicate, Link, Marks, Reference, Revision, Source, LIST_CATEGORY,
    LIST_STATUS, LIST_SUB_CATEGORY, LIST_TYPE, RECORD,
};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_records::Hit;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, params, ActionLink, BackLink, BuiltinColumn, Button, ButtonVariant, Card, Choice,
    CommitOutcome, CommitStates, CommitStatus, ConfirmDialog, Fact, Facts, Field, FlashGroup,
    FlexRow, FlexTable, Form, Header, Html, IconButton, InlineChoice, InlineEdit, InlineField,
    InputKind, ListColumns, PageVariant, RecordPicker, SectionHeading, StatusKind, TableEmpty,
    NO_FLASH,
};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_table_columns::table_columns! { "core/document",
    static REVISIONS = bilibi_table_columns::TableColumns::new("core_document_revisions")
        .labels(&[
            ("byte_size", "Size"),
            ("content_type", "File type"),
            ("created_by_principal", "Added by program"),
            ("external_url", "Web address"),
            ("file_id", "Stored file"),
            ("scan_status", "Virus scan"),
            ("sha256", "File checksum"),
        ])
        .shown(&[
            ("replaces_revision_id", "replaces"),
            ("file_name", "file"),
            ("byte_size", "size"),
            ("created_by", "by"),
            ("created_at", "at"),
        ])
        .exclude(&[
            ("artifact_id", "An internal key of the program"),
            ("document_id", "Every row is of the document this page shows"),
            ("scan_job_id", "The background queue's own number"),
            ("source", "The same as the document's"),
        ]);
}

#[derive(Template)]
#[template(path = "documents_detail.html")]
struct View<'a> {
    id: &'a str,
    body: Html,
}

#[derive(Clone, PartialEq, Eq)]
enum Confirm {
    Delete,
    Unlink(Reference),
    Unshare(i64),
    /// Merge this duplicate into the document on the page.
    Merge(i64),
}

/// The fields a page edit may change, and their labels.
const FIELDS: &[(&str, &str)] = &[
    ("name", "Name"),
    ("publish_date", "Publish date"),
    ("category", "Category"),
    ("sub_category", "Sub-category"),
    ("document_type", "Type"),
    ("status", "Status"),
    ("expires_on", "Expires"),
    ("sync_id", "Integration sync ID"),
    ("related_document_id", "Related document"),
    ("related_revision_id", "Related revision"),
    ("relation", "Relation"),
];
fn label(field: &str) -> &'static str {
    FIELDS
        .iter()
        .find(|(key, _)| *key == field)
        .map_or("Field", |(_, label)| label)
}

pub(crate) struct Detail {
    pages: Pages,
    id: i64,
    framed: bool,
    statuses: CommitStates,
    confirm: Option<Confirm>,
    dialog: Option<NewRevision>,
    uploads: Uploads,
    revisions: KeptColumns,
    query: String,
    hits: Vec<Hit>,
    flash: Option<(StatusKind, String)>,
    staff_sharing: super::sharing::StaffSharing,
    cover: reminder::CoverState,
    customers: Sharing,
    references: HashMap<String, String>,
}

/// The form a record custom field's picker posts its search in.
const REFERENCE_FORM: &str = "custom_reference";
/// Every record custom field's pick and clear events, with the field's key
/// as `key`: fixed names, so the page declares them with their contract.
const PICK_CUSTOM: &str = "pick_custom_reference";
const CLEAR_CUSTOM: &str = "clear_custom_reference";

impl Detail {
    pub async fn new(db: &Db, pages: Pages, scope: &Scope, id: i64, framed: bool) -> Result<Self> {
        // The page opens only for a document the reader may see.
        pages.documents.get(db, scope, id).await?;
        let uploads = dialog::uploads(pages.documents.upload_limit(db, scope).await?);
        // columns: REVISIONS
        let revisions = KeptColumns::later(
            pages.views.clone(),
            "core-document-revisions",
            ListColumns::mount(
                "document-revisions",
                vec![
                    BuiltinColumn::new("revision", "Revision")
                        .grid_field("document_revisions.revision"),
                    BuiltinColumn::new("label", "Label").grid_field("document_revisions.label"),
                    BuiltinColumn::new("replaces", "Replaces")
                        .grid_field("document_revisions.replaces_revision_id"),
                    BuiltinColumn::new("file", "File").grid_field("document_revisions.file_name"),
                    BuiltinColumn::new("size", "Size").grid_field("document_revisions.byte_size"),
                    BuiltinColumn::new("change_log", "Change log")
                        .grid_field("document_revisions.change_log"),
                    BuiltinColumn::new("retention", "Retention"),
                    BuiltinColumn::new("by", "By").grid_field("document_revisions.created_by"),
                    BuiltinColumn::new("at", "Added").grid_field("document_revisions.created_at"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            &Default::default(),
        );
        Ok(Self {
            pages,
            id,
            framed,
            statuses: CommitStates::default(),
            confirm: None,
            dialog: None,
            uploads,
            revisions,
            query: String::new(),
            hits: Vec::new(),
            flash: None,
            staff_sharing: super::sharing::StaffSharing::default(),
            cover: reminder::CoverState::default(),
            customers: Sharing::default(),
            references: HashMap::new(),
        })
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.revisions.ready(db, scope).await?;
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "documents").await?;
        let revision_words =
            bilibi_grid::RecordWords::load(&**client, scope, "document_revisions").await?;
        db.release();

        let clock = self.pages.clock(db, scope).await?;
        let d = self.pages.documents.get(db, scope, self.id).await?;
        let editable = self.pages.documents.may_change(db, scope, &d).await?;
        let mut actions = Html::EMPTY;
        let marks = self.marks(db, scope).await?;
        for (id, event, mark, on, off) in [
            (
                "document-favourite",
                "mark",
                "favourite",
                "Remove favourite",
                "Favourite",
            ),
            ("document-follow", "mark", "following", "Unfollow", "Follow"),
        ] {
            let active = if mark == "favourite" {
                marks.favourite
            } else {
                marks.following
            };
            actions.push(&render(Button {
                id,
                button_type: "button",
                event,
                working: "Saving…",
                name: "mark",
                value: mark,
                body: Html::text(if active { on } else { off }),
                ..Button::default()
            })?);
        }
        if self.pages.documents.may_manage(db, scope).await? && scope.current_company().is_some() {
            actions.push(&render(IconButton {
                id: "document-copy",
                event: "copy",
                data_role: "write",
                ..IconButton::duplicate("Copy document")
            })?);
        }
        if editable {
            actions.push(&render(Button {
                id: "document-delete",
                button_type: "button",
                event: "request_delete",
                variant: ButtonVariant::Danger,
                body: Html::text("Delete"),
                ..Button::default()
            })?);
        }
        actions.push(&render(BackLink {
            href: INDEX,
            id: "document-back",
            title: "Back to documents",
            ..BackLink::default()
        })?);
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Warning => flash.warning = message,
                _ => flash.error = message,
            }
        }
        let mut body = render(FlashGroup {
            id: "document-flash",
            flash,
        })?;
        body.push(&render(Header {
            title: Html::text(&d.name),
            actions,
            ..Header::default()
        })?);
        let mut details = render(SectionHeading {
            id: "document-details-heading",
            title: "Details",
            ..SectionHeading::default()
        })?;
        details.push(&self.facts(db, scope, &words, &clock, &d, editable).await?);
        body.push(&render(Card {
            id: "document-details",
            role: "region",
            labelledby: "document-details-heading",
            body: details,
            ..Card::default()
        })?);
        let revisions = self.pages.documents.revisions(db, scope, self.id).await?;
        let retention = if editable {
            self.pages
                .documents
                .retention_statuses(db, scope, self.id)
                .await?
        } else {
            HashMap::new()
        };
        body.push(
            &self
                .revisions(db, scope, &clock, &d, &revisions, &retention, editable)
                .await?,
        );
        let links = self.pages.documents.links(db, scope, self.id).await?;
        body.push(&self.related(db, scope, &links, editable).await?);
        let duplicates = self.pages.documents.duplicates(db, scope, self.id).await?;
        if !duplicates.is_empty() {
            let may_merge = self.pages.documents.may_merge(db, scope, &d).await?;
            body.push(&self.duplicates(&duplicates, may_merge)?);
        }
        let zone = store::filing_zone(&**db.get().await?, scope, d.company_id).await?;
        if let Ok(grants) = self.pages.documents.access(db, scope, self.id).await {
            body.push(
                &self
                    .staff_sharing
                    .render(db, &self.pages, scope, &clock, &zone, &grants)
                    .await?,
            );
        }
        if let Some(card) = self
            .customers
            .render(db, &self.pages, scope, &clock, &d, &zone, self.framed)
            .await?
        {
            body.push(&card);
        }
        let merge_name = match &self.confirm {
            Some(Confirm::Merge(id)) => self
                .pages
                .documents
                .get(db, scope, *id)
                .await
                .ok()
                .map(|d| d.name),
            _ => None,
        };
        if let Some(confirm) = &self.confirm {
            let (consequence, detail, verb, working, event) = match confirm {
                Confirm::Merge(_) => (
                    format!(
                        "“{}” will be merged into “{}”.",
                        merge_name.as_deref().unwrap_or("This document"),
                        d.name
                    ),
                    "Its revisions follow this document's latest, with their change logs. Links, access for active accounts and favourites combine, then the duplicate is removed.",
                    "Merge",
                    "Merging…",
                    "merge",
                ),
                Confirm::Delete => (
                    format!(
                        "“{}” will be deleted with all {} revisions.",
                        d.name,
                        revisions.len()
                    ),
                    "Every revision's file is deleted too, and the document leaves every record it relates to.",
                    "Delete",
                    "Deleting…",
                    "delete",
                ),
                Confirm::Unlink(_) => (
                    format!("“{}” will no longer relate to this record.", d.name),
                    "The document and the record both stay.",
                    "Unlink",
                    "Unlinking…",
                    "unlink",
                ),
                Confirm::Unshare(_) => (
                    "This person will lose access to the document.".into(),
                    "They will no longer find, view or download it through this grant.",
                    "Remove access",
                    "Removing…",
                    "unshare",
                ),
            };
            let dialog = ConfirmDialog {
                id: "document-confirm",
                consequence: &consequence,
                detail,
                confirm: verb,
                working,
                confirm_event: event,
                cancel_event: "cancel_confirm",
            };
            body.push(&match confirm {
                Confirm::Unlink(_) => render(dialog)?,
                Confirm::Delete | Confirm::Merge(_) | Confirm::Unshare(_) => {
                    render(dialog.destructive())?
                }
            });
        }
        body.push(&self.cover.render_modal()?);
        if let Some(dialog) = &self.dialog {
            body.push(&dialog.render(
                &self.uploads,
                &revision_words,
                "document-revision",
                "close_modal",
            )?);
        }
        let region = render(Region {
            id: "document-region",
            target: false,
            timezone_request: None,
            body,
        })?;
        let id = self.id.to_string();
        let html = render(bilibi_ui::Page {
            id: "document-detail",
            variant: PageVariant::Detail,
            body: render(View {
                id: &id,
                body: region,
            })?,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        Ok(LiveBody {
            html,
            rows: 1,
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for Detail {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                if let Some(body) = self
                    .handle(request.db, request.scope, request.credential, value)
                    .await?
                {
                    return Ok(body);
                }
            }
            self.view(request.db, request.scope).await
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
