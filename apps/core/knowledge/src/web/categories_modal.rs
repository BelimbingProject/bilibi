//! Category management modal, confirmation dialog, and category events for `/knowledge`.
use super::{list::KnowledgeIndex, render, tabs::ConfirmTarget};
use crate::{
    categories::CheckedReaders,
    readers::{who_can_read, CategoryReaders, ReaderChoices, ReadersChange},
    Knowledge, ManagedCategory, SavedCategory,
};

use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    params, Alert, Button, ButtonVariant, Choice, Combobox, ConfirmDialog, Field, Form, Html,
    IconButton, Modal, ModalWidth, MultiSelect, StatusKind,
};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Clone, Default)]
pub(crate) struct CategoryModal {
    pub editing_id: Option<(i64, i64)>,
    pub name: String,
    pub position: i32,
    pub parent_id: String,
    /// Chosen in the form: `company-<id>`, `role-<id>` or [`ALL_STAFF`].
    pub readers: Vec<String>,
    /// The limit the category had when the form opened.
    pub limit: Option<CategoryReaders>,
    /// Whether this manager could read its articles then.
    pub hidden: bool,
    pub error: Option<String>,
    /// What the last save did, shown here because the dialog covers a toast.
    pub saved: Option<(StatusKind, String)>,
}

/// Offered only while a limit names nobody, where an empty choice means nobody.
const ALL_STAFF: &str = "all";

fn reader_values(limit: &CategoryReaders) -> Vec<String> {
    let value = |kind: &str, id: i64| format!("{kind}-{id}");
    (limit.companies.iter().map(|c| value("company", c.id)))
        .chain(limit.roles.iter().map(|r| value("role", r.id)))
        .collect()
}

impl CategoryModal {
    fn of(category: ManagedCategory) -> Self {
        Self {
            editing_id: Some((category.id, category.version)),
            position: category.position,
            name: category.name.clone(),
            parent_id: category
                .parent_id
                .map_or_else(String::new, |p| p.to_string()),
            readers: category
                .readers
                .as_ref()
                .map_or_else(Vec::new, reader_values),
            hidden: !category.readable,
            limit: category.readers,
            error: None,
            saved: None,
        }
    }

    /// Take what the form holds now.
    fn read_form(&mut self, value: &Value) -> Result<()> {
        let form = params::form_values_checked(value, "category", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        self.name = form.get("name").cloned().unwrap_or_default();
        self.parent_id = form.get("parent_id").cloned().unwrap_or_default();
        self.readers = value["category[readers][]"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|chosen| !chosen.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(())
    }

    fn parent(&self) -> Option<i64> {
        self.parent_id.parse().ok().filter(|id: &i64| *id > 0)
    }

    /// What the choice asks for. Left as it was, it changes nothing.
    fn readers_change(&self) -> ReadersChange {
        let before = self.limit.as_ref().map_or_else(Vec::new, reader_values);
        let same = before.len() == self.readers.len()
            && before.iter().all(|value| self.readers.contains(value));
        if same {
            return ReadersChange::Keep;
        }
        if self.readers.is_empty() || self.readers.iter().any(|value| value == ALL_STAFF) {
            return ReadersChange::AllStaff;
        }
        let ids = |kind: &str| -> Vec<i64> {
            self.readers
                .iter()
                .filter_map(|value| value.strip_prefix(kind)?.parse().ok())
                .collect()
        };
        ReadersChange::Only {
            companies: ids("company-"),
            roles: ids("role-"),
        }
    }

    /// What saving the form as it stands would do, for the notice above its
    /// buttons. A choice the save would refuse is left to the save to explain.
    pub(crate) async fn check(
        &self,
        knowledge: &Knowledge,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Option<CheckedReaders>> {
        let id = self.editing_id.map(|(id, _)| id);
        let change = self.readers_change();
        match knowledge
            .check_readers(client, scope, id, self.parent(), &change)
            .await
        {
            Ok(checked) => Ok(Some(checked)),
            Err(Error::Refused(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// What saving will change for the people who read the articles, this
    /// manager first. Empty when nobody notices.
    fn will_change(&self, checked: &CheckedReaders) -> String {
        let mut sentences = checked.effect.before_saving();
        if !self.hidden && !checked.readable && checked.effect.hidden_from_you == 0 {
            sentences.insert(0, CANNOT_OPEN.into());
        }
        sentences.join(" ")
    }

    /// `open` names who can read with nothing chosen, `who` everyone the choice
    /// lets in.
    fn readers_field(
        &self,
        choices: &ReaderChoices,
        open: String,
        who: Option<String>,
    ) -> MultiSelect {
        let nobody = self.limit.as_ref().is_some_and(CategoryReaders::is_empty);
        let held = self.limit.clone().unwrap_or_default();
        let mut options = Vec::new();
        if nobody {
            options.push(Choice::new("All staff", ALL_STAFF));
        }
        // A company or role the category already names stays offered.
        let mut offer =
            |kind: &str, heading: &str, now: &[crate::Reader], kept: &[crate::Reader]| {
                let gone = kept.iter().filter(|k| now.iter().all(|n| n.id != k.id));
                for reader in now.iter().chain(gone) {
                    options.push(
                        Choice::new(&reader.name, format!("{kind}-{}", reader.id)).group(heading),
                    );
                }
            };
        offer("company", "Companies", &choices.companies, &held.companies);
        offer("role", "Roles", &choices.roles, &held.roles);
        MultiSelect::new("knowledge-category-readers", "category[readers]")
            .label("Who can read")
            .placeholder(if nobody { "Nobody".into() } else { open })
            .hint(match who {
                Some(who) if !self.readers.is_empty() => format!("{who}."),
                _ => String::new(),
            })
            .options(options)
            .values(self.readers.clone())
            .wrap_chips()
    }
}

const CANNOT_OPEN: &str = "You will not be able to open articles in this category.";

/// Who can read a category with no limit, customers included.
fn without_limit(category: &ManagedCategory) -> String {
    match (category.customer_articles, category.published_count) {
        (0, _) => "All staff".into(),
        (some, all) if some == all => "All staff and customers".into(),
        (some, all) => format!("All staff. Customers can read {some} of {all} articles"),
    }
}

/// What a saved category did to who reads its articles, for the dialog.
fn saved_notice(saved: &SavedCategory, was_hidden: bool) -> (StatusKind, String) {
    let mut sentences = saved.effect.after_saving();
    if !was_hidden && !saved.readable && saved.effect.hidden_from_you == 0 {
        sentences.insert(0, "You cannot open articles in this category.".into());
    }
    let kind = match sentences.is_empty() {
        true => StatusKind::Success,
        false => StatusKind::Warning,
    };
    sentences.insert(0, "Category saved.".into());
    (kind, sentences.join(" "))
}

pub(crate) fn render_category_modal(
    state: &CategoryModal,
    categories: &[ManagedCategory],
    choices: &ReaderChoices,
    checked: Option<&CheckedReaders>,
) -> Result<Html> {
    let mut body = Html::EMPTY;
    if let Some(err) = &state.error {
        body.push(&render(Alert {
            id: "knowledge-category-error",
            kind: StatusKind::Error,
            body: Html::text(err),
            class: "mb-2",
        })?);
    }
    if let Some(saved) = &state.saved {
        body.push(&render(Alert {
            id: "knowledge-category-saved",
            kind: saved.0,
            body: Html::text(&saved.1),
            class: "mb-2",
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
            .label("Category name")
            .value(&state.name)
            .required(),
    )?;
    form_fields.push(&render(
        Combobox::new("knowledge-category-parent", "category[parent_id]")
            .label("Parent category")
            .value(&state.parent_id)
            .options(parent_choices),
    )?);
    let limits = categories
        .iter()
        .filter_map(|c| Some((c.id, c.readers.clone()?)))
        .collect();
    let who = |own: Option<&CategoryReaders>, parent: Option<i64>| {
        who_can_read(own, parent, categories, &limits)
    };
    // With nothing chosen, the limit above holds, or customers may read too.
    let open = match state.parent() {
        Some(parent) if who(None, Some(parent)).is_some() => categories
            .iter()
            .find(|c| c.id == parent)
            .map(|c| format!("Same as {}", c.name)),
        _ => None,
    };
    let editing = categories
        .iter()
        .find(|c| state.editing_id.is_some_and(|(id, _)| id == c.id));
    let open = open.unwrap_or_else(|| match editing {
        Some(c) => without_limit(c),
        None => "All staff".into(),
    });
    let chosen = checked.and_then(|checked| who(checked.after.as_ref(), state.parent()));
    form_fields.push(&render(state.readers_field(choices, open, chosen))?);
    let will_change = checked.map_or_else(String::new, |checked| state.will_change(checked));
    if !will_change.is_empty() {
        form_fields.push(&render(Alert {
            id: "knowledge-category-will-change",
            kind: StatusKind::Warning,
            body: Html::text(&will_change),
            ..Alert::default()
        })?);
    }

    let mut actions = render(Button {
        id: "knowledge-category-close",
        button_type: "button",
        event: "close_categories",
        // With nothing being edited there is nothing to cancel.
        body: Html::text(if state.editing_id.is_some() {
            "Cancel"
        } else {
            "Close"
        }),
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

    body.push(
        &Form {
            id: "knowledge-category-form",
            event: "change_category",
            change: true,
            body: form_fields,
            actions,
            ..Form::default()
        }
        .submit_event("save_category")
        .map_err(|_| Error::Internal)?,
    );

    if !categories.is_empty() {
        // no table: category summaries in the article list dialog
        let cols = bilibi_ui::ListColumns::mount(
            "knowledge-categories",
            vec![
                bilibi_ui::BuiltinColumn::new("name", "Category"),
                bilibi_ui::BuiltinColumn::new("readers", "Who can read"),
                bilibi_ui::BuiltinColumn::new("published", "Published articles"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let mut rows = Vec::new();
        for c in categories {
            let who = who(c.readers.as_ref(), c.parent_id);
            let mut actions = render(IconButton {
                id: &format!("knowledge-cat-edit-{}", c.id),
                event: "edit_category",
                name: "category_id",
                value: &c.id.to_string(),
                aria_label: &format!("Edit {}", c.name),
                ..IconButton::edit("Edit")
            })?;
            actions.push(&render(IconButton {
                id: &format!("knowledge-cat-del-{}", c.id),
                event: "ask_delete_category",
                name: "category_id",
                value: &format!("{}:{}", c.id, c.version),
                aria_label: &format!("Delete {}", c.name),
                ..IconButton::delete("Delete")
            })?);
            let mut row = bilibi_ui::FlexRow::new(c.id.to_string())
                .cell("name", bilibi_ui::flex_table::Cell::text(&c.name))
                .cell(
                    "readers",
                    bilibi_ui::flex_table::Cell::text(who.unwrap_or_else(|| without_limit(c))),
                )
                .cell(
                    "published",
                    bilibi_ui::flex_table::Cell::text(c.published_count.to_string()),
                );
            row.actions = actions;
            rows.push(row);
        }
        let mut table =
            bilibi_ui::FlexTable::new("knowledge-categories-table", cols.flex_columns(), rows);
        table.caption = "Categories";
        table.actions = true;
        table.event = "";
        body.push(&render(table)?);
    }

    render(Modal {
        id: "knowledge-categories-modal",
        title: "Categories",
        cancel_event: "close_categories",
        width: ModalWidth::Wide,
        body,
        ..Modal::default()
    })
}

pub(crate) fn render_confirm(confirm: &ConfirmTarget) -> Result<Html> {
    let (consequence, detail, verb, working, event) = match confirm {
        ConfirmTarget::Category { name, detail, .. } => (
            format!("Delete category “{name}”?"),
            detail.as_str(),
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
                let knowledge = &self.pages.knowledge;
                let cats = knowledge.managed_categories(&**client, scope).await?;
                if let Some(cat) = cats.into_iter().find(|c| c.id == id) {
                    self.category_modal = Some(CategoryModal::of(cat));
                }
            }
            "change_category" => {
                if let Some(modal) = &mut self.category_modal {
                    modal.saved = None;
                    modal.read_form(value)?;
                }
            }
            "save_category" => {
                let Some(modal) = &mut self.category_modal else {
                    return Ok(true);
                };
                modal.read_form(value)?;
                let mut payload = json!({
                    "name": modal.name.trim(),
                    "parent_id": modal.parent(),
                });
                match modal.readers_change() {
                    ReadersChange::Keep => {}
                    ReadersChange::AllStaff => payload["readers"] = Value::Null,
                    ReadersChange::Only { companies, roles } => {
                        payload["readers"] = json!({"companies": companies, "roles": roles});
                    }
                }
                if let Some((id, version)) = modal.editing_id {
                    payload["category_id"] = json!(id);
                    payload["version"] = json!(version);
                    payload["position"] = json!(modal.position);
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
                    Ok(saved) => {
                        let saved = serde_json::from_value(saved["result"].clone())
                            .map_err(|_| Error::Internal)?;
                        let form = self.category_modal.take();
                        let was_hidden = form.is_some_and(|form| form.hidden);
                        self.category_modal = Some(CategoryModal {
                            saved: Some(saved_notice(&saved, was_hidden)),
                            ..CategoryModal::default()
                        });
                    }
                    Err(err) => {
                        let msg = err.text();
                        if let Some(m) = &mut self.category_modal {
                            m.saved = None;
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
                let knowledge = &self.pages.knowledge;
                let deletion = knowledge
                    .check_deletion(&**client, scope, id, version)
                    .await;
                self.category_modal = None;
                match deletion {
                    Ok(deletion) => {
                        self.tabs_state.confirm = Some(ConfirmTarget::Category {
                            id,
                            version,
                            detail: deletion.consequence(),
                            name: deletion.name,
                        });
                    }
                    Err(error) if error.is_conflict() || matches!(error, Error::NotFound) => {
                        self.notice = Some((StatusKind::Error, bilibi_ui::stale_record().into()));
                    }
                    Err(error) => return Err(error),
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
