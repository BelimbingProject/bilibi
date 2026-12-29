//! Category management modal, confirmation dialog, and category events for `/knowledge`.
use super::{list::KnowledgeIndex, render, tabs::ConfirmTarget};
use crate::Category;

use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    params, Alert, Button, ButtonVariant, Choice, Cluster, Combobox, ConfirmDialog, Field, Form,
    Html, IconButton, Modal, ModalWidth, StatusKind,
};
use serde_json::{json, Value};

#[derive(Clone, Default)]
pub(crate) struct CategoryModal {
    pub editing_id: Option<(i64, i64)>,
    pub name: String,
    pub position: i32,
    pub parent_id: String,
    pub error: Option<String>,
}

pub(crate) fn render_category_modal(
    state: &CategoryModal,
    categories: &[Category],
) -> Result<Html> {
    let mut body = Html::EMPTY;
    if let Some(err) = &state.error {
        body.push(&render(Alert {
            id: "knowledge-category-error",
            kind: StatusKind::Error,
            body: Html::text(err),
            ..Alert::default()
        })?);
    }
    let mut parent_choices = vec![Choice::new("Top level", "")];
    for c in categories {
        if state.editing_id.is_none_or(|(id, _)| id != c.id) {
            parent_choices.push(Choice::new(&c.name, c.id.to_string()));
        }
    }
    let mut form_fields = render(
        Field::in_form("category", "name")
            .id("knowledge-category-name")
            .label(if state.editing_id.is_some() {
                "Rename category"
            } else {
                "Category name"
            })
            .value(&state.name)
            .required(),
    )?;
    form_fields.push(&render(
        Combobox::new("knowledge-category-parent", "category[parent_id]")
            .label("Parent category")
            .value(&state.parent_id)
            .options(parent_choices),
    )?);

    let mut actions = render(Button {
        id: "knowledge-category-close",
        button_type: "button",
        event: "close_categories",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    if state.editing_id.is_some() {
        actions.push(&render(Button {
            id: "knowledge-category-reset",
            button_type: "button",
            event: "reset_category_edit",
            body: Html::text("New instead"),
            ..Button::default()
        })?);
    }
    actions.push(&render(Button {
        id: "knowledge-category-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text(if state.editing_id.is_some() {
            "Save category"
        } else {
            "Add category"
        }),
        ..Button::default()
    })?);

    body.push(&render(Form {
        id: "knowledge-category-form",
        event: "save_category",
        body: form_fields,
        actions,
        ..Form::default()
    })?);

    if !categories.is_empty() {
        // no table: category summaries in the article list dialog
        let cols = bilibi_ui::ListColumns::mount(
            "knowledge-categories",
            vec![
                bilibi_ui::BuiltinColumn::new("name", "Category"),
                bilibi_ui::BuiltinColumn::new("published", "Published"),
                bilibi_ui::BuiltinColumn::new("actions", "Actions"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let mut rows = Vec::new();
        for c in categories {
            let edit_btn = render(IconButton {
                id: &format!("knowledge-cat-edit-{}", c.id),
                event: "edit_category",
                name: "category_id",
                value: &c.id.to_string(),
                aria_label: &format!("Rename {}", c.name),
                ..IconButton::edit("Rename")
            })?;
            let del_btn = render(IconButton {
                id: &format!("knowledge-cat-del-{}", c.id),
                event: "ask_delete_category",
                name: "category_id",
                value: &format!("{}:{}", c.id, c.version),
                aria_label: &format!("Delete {}", c.name),
                ..IconButton::delete("Delete")
            })?;
            rows.push(
                bilibi_ui::FlexRow::new(c.id.to_string())
                    .cell("name", bilibi_ui::flex_table::Cell::text(&c.name))
                    .cell(
                        "published",
                        bilibi_ui::flex_table::Cell::text(c.published_count.to_string()),
                    )
                    .slot(
                        "actions",
                        render(Cluster {
                            parts: vec![edit_btn, del_btn],
                        })?,
                    ),
            );
        }
        let mut table =
            bilibi_ui::FlexTable::new("knowledge-categories-table", cols.flex_columns(), rows);
        table.caption = "Categories";
        table.event = "";
        body.push(&render(table)?);
    }

    render(Modal {
        id: "knowledge-categories-modal",
        title: "Categories",
        cancel_event: "close_categories",
        width: ModalWidth::Narrow,
        body,
        ..Modal::default()
    })
}

pub(crate) fn render_confirm(confirm: &ConfirmTarget) -> Result<Html> {
    let (consequence, detail, verb, working, event) = match confirm {
        ConfirmTarget::Category { name, .. } => (
            format!("Delete category “{name}”?"),
            "Articles in this category stay and become uncategorised.",
            "Delete",
            "Deleting…",
            "delete_category",
        ),
        ConfirmTarget::Template { name, .. } => (
            format!("Delete template “{name}”?"),
            "Existing articles created from this template are unchanged.",
            "Delete",
            "Deleting…",
            "delete_template",
        ),
        ConfirmTarget::Language { name, code, .. } => (
            format!("Remove {name} ({code})?"),
            "Existing articles in this language stay intact.",
            "Remove",
            "Removing…",
            "remove_language",
        ),
    };
    render(
        ConfirmDialog {
            id: "knowledge-index-confirm",
            consequence: &consequence,
            detail,
            confirm: verb,
            working,
            confirm_event: event,
            cancel_event: "cancel_confirm",
        }
        .destructive(),
    )
}

impl KnowledgeIndex {
    pub(crate) async fn handle_category_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        kind: &str,
        value: &Value,
    ) -> Result<bool> {
        match kind {
            "open_categories" | "reset_category_edit" => {
                self.category_modal = Some(CategoryModal::default());
            }
            "close_categories" => {
                self.category_modal = None;
            }
            "edit_category" => {
                let id = value["category_id"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let client = db.get().await?;
                let fresh = self
                    .pages
                    .knowledge
                    .fresh(&**client, scope, crate::VIEW)
                    .await?;
                let cats = crate::categories::categories_on(&**client, &fresh, "internal").await?;
                if let Some(cat) = cats.into_iter().find(|c| c.id == id) {
                    self.category_modal = Some(CategoryModal {
                        editing_id: Some((cat.id, cat.version)),
                        position: cat.position,
                        name: cat.name,
                        parent_id: cat.parent_id.map_or_else(String::new, |p| p.to_string()),
                        error: None,
                    });
                }
            }
            "save_category" => {
                let form = params::form_values_checked(value, "category", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let name = form.get("name").cloned().unwrap_or_default();
                let parent_id = form
                    .get("parent_id")
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|n| *n > 0);
                let mut payload = json!({
                    "name": name.trim(),
                    "parent_id": parent_id,
                });
                if let Some(CategoryModal {
                    editing_id: Some((id, ver)),
                    position,
                    ..
                }) = &self.category_modal
                {
                    payload["category_id"] = json!(id);
                    payload["version"] = json!(ver);
                    payload["position"] = json!(position);
                }
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_category",
                        "core.knowledge.category.save",
                        payload,
                        "The category could not be saved.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.category_modal = Some(CategoryModal::default());
                        self.notice = Some((StatusKind::Success, "Category saved.".into()));
                    }
                    Err(err) => {
                        let msg = err.text();
                        if let Some(m) = &mut self.category_modal {
                            m.name = name;
                            m.parent_id = parent_id.map_or_else(String::new, |p| p.to_string());
                            m.error = Some(msg);
                        }
                    }
                }
            }
            "ask_delete_category" => {
                let raw = value["category_id"].as_str().ok_or(Error::Invalid)?;
                let (id_s, ver_s) = raw.split_once(':').ok_or(Error::Invalid)?;
                let id = id_s.parse::<i64>().map_err(|_| Error::Invalid)?;
                let version = ver_s.parse::<i64>().map_err(|_| Error::Invalid)?;
                let client = db.get().await?;
                let fresh = self
                    .pages
                    .knowledge
                    .fresh(&**client, scope, crate::VIEW)
                    .await?;
                let cats = crate::categories::categories_on(&**client, &fresh, "internal").await?;
                if let Some(cat) = cats.into_iter().find(|c| c.id == id) {
                    self.category_modal = None;
                    self.tabs_state.confirm = Some(ConfirmTarget::Category {
                        id,
                        version,
                        name: cat.name,
                    });
                }
            }
            "delete_category" => {
                if let Some(ConfirmTarget::Category { id, version, .. }) =
                    self.tabs_state.confirm.take()
                {
                    match self
                        .pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "delete_category",
                            "core.knowledge.category.delete",
                            json!({"category_id": id, "version": version}),
                            "The category could not be deleted.",
                        )
                        .await?
                    {
                        Ok(_) => {
                            self.notice = Some((StatusKind::Success, "Category deleted.".into()));
                        }
                        Err(err) => {
                            self.notice = Some((StatusKind::Error, err.text()));
                        }
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
