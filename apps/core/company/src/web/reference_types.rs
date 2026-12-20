//! `/companies/legal-entity-types` and `/companies/department-types`
//! : one modal table for both
//! global catalogs. The route picks a [`Spec`]: nouns, DOM ids and whether the
//! category filter is on. Reads are the operator's; every write goes through
//! the reviewed Company operation, which asks `admin.company.create`, `.update`
//! or `.delete` again at the moment of the call, so a `can_*` here only decides which
//! controls render, and a refusal is a flash, never a page-clearing error.
//! A legal entity type's `code` and `is_active` show the restricted marker to
//! a reader restricted from them, whose controls to set them are hidden.
use super::{render, Flash};
use crate::reference_types::{
    self, check_new, check_update, DepartmentType, Direction, LegalEntityType, NewType, TypeSort,
    TypeUpdate, CATEGORIES,
};
use crate::FieldError;
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    params, summary_sentence, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant,
    Card, Choice, ConfirmDialog, CreateButton, EmptyState, Field, FlashMap, FlexRow, FlexTable,
    Header, Html, IconButton, InputKind, ListColumns, Modal, Restricted, RestrictedField,
    StatusKind, TableEmpty,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

bilibi_table_columns::table_columns! { "core/company",
    static DEPARTMENT_KINDS = bilibi_table_columns::TableColumns::new("company_department_types")
        .labels(&[("is_active", "Status")])
        .unscoped("The types are one list for the whole installation; every tenant reads them");
    static LEGAL_KINDS = bilibi_table_columns::TableColumns::new("company_legal_entity_types")
        .labels(&[("is_active", "Status")])
        .unscoped("The types are one list for the whole installation; every tenant reads them");
}

const DENIED: &str = "You do not have permission to change company administration data.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    LegalEntityType,
    DepartmentType,
}

/// What differs between the two catalogs' screens.
pub(super) struct Spec {
    kind: Kind,
    form_as: &'static str,
    page_title: &'static str,
    add_label: &'static str,
    caption: &'static str,
    empty_title: &'static str,
    empty_reason: &'static str,
    new_title: &'static str,
    edit_title: &'static str,
    code_placeholder: &'static str,
    name_placeholder: &'static str,
    not_found: &'static str,
    created: &'static str,
    updated: &'static str,
    deleted: &'static str,
    confirm_noun: &'static str,
    confirm_detail: &'static str,
    in_use: &'static str,
    dom_page: &'static str,
    dom_back: &'static str,
    dom_new: &'static str,
    dom_new_empty: &'static str,
    dom_card: &'static str,
    dom_table: &'static str,
    dom_toggle: &'static str,
    dom_edit: &'static str,
    dom_delete: &'static str,
    dom_modal: &'static str,
    dom_form: &'static str,
    dom_field: &'static str,
    dom_confirm: &'static str,
}
impl Spec {
    fn category(&self) -> bool {
        self.kind == Kind::DepartmentType
    }
}
pub(super) static DEPARTMENT_TYPES: Spec = Spec {
    kind: Kind::DepartmentType,
    form_as: "department_type",
    page_title: "Department Types",
    add_label: "Department Type",
    caption: "Department Types",
    empty_title: "No department types yet",
    empty_reason: "Add a department type so a company can choose it for a department.",
    new_title: "New Department Type",
    edit_title: "Edit Department Type",
    code_placeholder: "e.g. ENG, HR, FIN",
    name_placeholder: "Example: Engineering",
    not_found: "Department type not found.",
    created: "Department type created.",
    updated: "Department type updated.",
    deleted: "Department type deleted.",
    confirm_noun: "Department type",
    confirm_detail: "It can no longer be chosen for a department. This cannot be undone.",
    in_use: " was not deleted: one or more company departments still use it. Change those departments' type first.",
    dom_page: "department-types-index",
    dom_back: "department-types-back",
    dom_new: "new-department-type-btn",
    dom_new_empty: "new-department-type-empty-btn",
    dom_card: "department-types-card",
    dom_table: "department-types",
    dom_toggle: "toggle-dept-type",
    dom_edit: "edit-dept-type",
    dom_delete: "delete-dept-type",
    dom_modal: "department-type-modal",
    dom_form: "department-type-form",
    dom_field: "department-type",
    dom_confirm: "delete-dept-type-confirm",
};
pub(super) static LEGAL_ENTITY_TYPES: Spec = Spec {
    kind: Kind::LegalEntityType,
    form_as: "legal_entity_type",
    page_title: "Legal Entity Types",
    add_label: "Legal Entity Type",
    caption: "Legal Entity Types",
    empty_title: "No legal entity types yet",
    empty_reason: "Add a legal entity type so a company can choose it.",
    new_title: "New Legal Entity Type",
    edit_title: "Edit Legal Entity Type",
    code_placeholder: "e.g. LLC, CORP, PT",
    name_placeholder: "Example: Limited Liability Company",
    not_found: "Legal entity type not found.",
    created: "Legal entity type created.",
    updated: "Legal entity type updated.",
    deleted: "Legal entity type deleted.",
    confirm_noun: "Legal entity type",
    confirm_detail: "It can no longer be chosen for a company. This cannot be undone.",
    in_use: " was not deleted: one or more companies still use it. Change those companies' legal entity type first.",
    dom_page: "legal-entity-types-index",
    dom_back: "legal-entity-types-back",
    dom_new: "new-legal-entity-type-btn",
    dom_new_empty: "new-legal-entity-type-empty-btn",
    dom_card: "legal-entity-types-card",
    dom_table: "legal-entity-types",
    dom_toggle: "toggle-type",
    dom_edit: "edit-type",
    dom_delete: "delete-type",
    dom_modal: "legal-entity-type-modal",
    dom_form: "legal-entity-type-form",
    dom_field: "legal-entity-type",
    dom_confirm: "delete-type-confirm",
};

/// Either catalog's row as the table draws it.
#[derive(Clone, Debug)]
struct TypeRow {
    id: i64,
    code: String,
    name: String,
    category: Option<String>,
    description: Option<String>,
    is_active: bool,
    version: i64,
}
impl From<LegalEntityType> for TypeRow {
    fn from(value: LegalEntityType) -> Self {
        Self {
            id: value.id,
            code: value.code,
            name: value.name,
            category: None,
            description: value.description,
            is_active: value.is_active,
            version: value.version,
        }
    }
}
impl From<DepartmentType> for TypeRow {
    fn from(value: DepartmentType) -> Self {
        Self {
            id: value.id,
            code: value.code,
            name: value.name,
            category: Some(value.category),
            description: value.description,
            is_active: value.is_active,
            version: value.version,
        }
    }
}

enum ModalAction {
    New,
    /// The row the dialog loaded: its code is shown read-only and its
    /// version fences the save.
    Edit {
        id: i64,
        code: String,
        version: i64,
    },
}
struct Draft {
    action: ModalAction,
    values: HashMap<String, String>,
    errors: Vec<FieldError>,
}

#[derive(Template)]
#[template(path = "reference_types.html")]
struct View<'a> {
    flash: FlashMap<'a>,
    page_id: &'a str,
    header: Html,
    categories: Vec<Html>,
    card: Html,
    modal: Html,
    confirm: Html,
}
#[derive(Template)]
#[template(path = "reference_type_form.html")]
struct FormView<'a> {
    form_id: &'a str,
    save_event: &'a str,
    code: Html,
    name: Field,
    category: Option<Field>,
    description: Field,
    active: Option<Html>,
}

pub(super) struct ReferenceTypes {
    contracts: Arc<PageContracts>,
    spec: &'static Spec,
    columns: ListColumns,
    /// `all` or one of `CATEGORIES`; department types only.
    category: String,
    rows: Vec<TypeRow>,
    /// The catalog fields the reader is restricted from.
    restricted: HashSet<String>,
    flash: Flash,
    draft: Option<Draft>,
    open_new_on_load: bool,
    pending_delete: Option<TypeRow>,
}

fn builtins(spec: &Spec) -> Vec<BuiltinColumn> {
    let mut columns = vec![
        BuiltinColumn::new("code", "Code"),
        BuiltinColumn::new("name", "Label"),
    ];
    if spec.category() {
        columns.push(BuiltinColumn::new("category", "Category"));
    }
    columns.push(BuiltinColumn::new("description", "Description"));
    columns.push(BuiltinColumn::new("is_active", "Status"));
    if spec.kind == Kind::LegalEntityType {
        for column in &mut columns {
            if matches!(column.id.as_str(), "code" | "name" | "is_active") {
                column.field = format!("legal_entity_types.{}", column.id);
            }
        }
    }
    columns
}
pub(super) fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
fn category_options() -> Vec<Choice> {
    CATEGORIES
        .iter()
        .map(|category| Choice::new(capitalize(category), *category))
        .collect()
}

impl ReferenceTypes {
    pub fn new(
        contracts: Arc<PageContracts>,
        spec: &'static Spec,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        Ok(Self {
            contracts,
            spec,
            // columns: DEPARTMENT_KINDS, LEGAL_KINDS
            columns: ListColumns::mount(spec.dom_table, builtins(spec))
                .map_err(|_| Error::Internal)?,
            category: "all".into(),
            rows: Vec::new(),
            restricted: HashSet::new(),
            flash: Flash::default(),
            draft: None,
            open_new_on_load: query.get("new").map(String::as_str) == Some("1"),
            pending_delete: None,
        })
    }

    async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        bilibi_authz::authorize_operator(&**client, scope, crate::LIST).await?;
        self.restricted =
            reference_types::restrictions(&**client, scope, self.spec.kind == Kind::DepartmentType)
                .await?;
        self.rows = match self.spec.kind {
            Kind::LegalEntityType => {
                reference_types::list_legal_entity_types(&**client, TypeSort::Name, Direction::Asc)
                    .await?
                    .into_iter()
                    .map(TypeRow::from)
                    .collect()
            }
            Kind::DepartmentType => reference_types::list_department_types(
                &**client,
                Some(self.category.as_str()).filter(|category| *category != "all"),
                false,
                TypeSort::Name,
                Direction::Asc,
            )
            .await?
            .into_iter()
            .map(TypeRow::from)
            .collect(),
        };
        self.columns.load(&self.rows, |row| row.id.to_string());
        Ok(())
    }

    async fn fetch(&self, db: &Db, id: i64) -> Result<Option<TypeRow>> {
        let client = db.get().await?;
        Ok(match self.spec.kind {
            Kind::LegalEntityType => reference_types::get_legal_entity_type(&**client, id)
                .await?
                .map(TypeRow::from),
            Kind::DepartmentType => reference_types::get_department_type(&**client, id)
                .await?
                .map(TypeRow::from),
        })
    }

    fn close_modal(&mut self) {
        self.draft = None;
    }
    fn write_forbidden(&mut self) {
        self.draft = None;
        self.pending_delete = None;
        self.flash.put(StatusKind::Error, DENIED);
    }

    fn open_new(&mut self) {
        self.flash.clear();
        let mut values = HashMap::new();
        if !self.restricted.contains("is_active") {
            values.insert("is_active".into(), "true".into());
        }
        if self.spec.category() {
            values.insert("category".into(), "operational".into());
        }
        self.draft = Some(Draft {
            action: ModalAction::New,
            values,
            errors: Vec::new(),
        });
    }
    async fn open_edit(&mut self, db: &Db, id: Option<&str>) -> Result<()> {
        let Some(id) = params::positive_id(id) else {
            return Ok(());
        };
        let Some(row) = self.fetch(db, id).await? else {
            self.flash.put(StatusKind::Error, self.spec.not_found);
            return Ok(());
        };
        self.flash.clear();
        let mut values = HashMap::from([
            ("name".into(), row.name.clone()),
            (
                "description".into(),
                row.description.clone().unwrap_or_default(),
            ),
        ]);
        if let Some(category) = &row.category {
            values.insert("category".into(), category.clone());
        }
        self.draft = Some(Draft {
            action: ModalAction::Edit {
                id: row.id,
                code: row.code,
                version: row.version,
            },
            values,
            errors: Vec::new(),
        });
        Ok(())
    }

    fn new_type(values: &HashMap<String, String>, category: bool) -> NewType {
        let text = |key: &str| values.get(key).cloned();
        NewType {
            code: text("code").unwrap_or_default(),
            name: text("name").unwrap_or_default(),
            category: if category {
                Some(text("category").unwrap_or_default())
            } else {
                None
            },
            description: text("description"),
            // A reader restricted from availability posts none: the type starts active.
            is_active: values
                .get("is_active")
                .map(|value| value.as_str() == "true"),
        }
    }
    fn type_update(values: &HashMap<String, String>, category: bool, version: i64) -> TypeUpdate {
        let text = |key: &str| values.get(key).cloned();
        TypeUpdate {
            name: text("name").unwrap_or_default(),
            category: if category { text("category") } else { None },
            description: text("description"),
            version,
        }
    }

    /// The form changed: keep what it posted and show what a save would
    /// refuse.
    fn validate(&mut self, posted: HashMap<String, String>) {
        let category = self.spec.category();
        let Some(draft) = &mut self.draft else {
            return;
        };
        draft.values.extend(posted);
        draft.errors = match &draft.action {
            ModalAction::New => check_new(&Self::new_type(&draft.values, category), category),
            ModalAction::Edit { version, .. } => check_update(
                &Self::type_update(&draft.values, category, *version),
                category,
            ),
        };
    }

    /// Returns whether the catalog must be read again.
    async fn save(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        posted: HashMap<String, String>,
    ) -> Result<bool> {
        let category = self.spec.category();
        let spec = self.spec;
        let Some(draft) = &mut self.draft else {
            return Ok(false);
        };
        draft.values.extend(posted);
        match &draft.action {
            ModalAction::New => {
                let new = Self::new_type(&draft.values, category);
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "create_reference_type",
                    contract: crate::agent_operations::administration::REFERENCE_CREATE,
                };
                let mut input = serde_json::json!({
                    "kind": if spec.kind == Kind::LegalEntityType { "legal_entity_type" } else { "department_type" },
                    "code": new.code,
                    "name": new.name,
                    "category": new.category,
                    "description": new.description,
                    "is_active": new.is_active,
                });
                if let Some(fields) = input.as_object_mut() {
                    fields.retain(|_, value| !value.is_null());
                }
                let outcome = self.contracts.submit(db, &call, input).await;
                match outcome {
                    Ok(_) => {
                        self.draft = None;
                        self.flash.put(StatusKind::Success, spec.created);
                        Ok(true)
                    }
                    Err(ContractError::InvalidInput(errors)) => {
                        draft.errors = errors
                            .into_iter()
                            .flat_map(|(field, messages)| {
                                messages.into_iter().map(move |message| {
                                    FieldError::new_owned(field.clone(), message)
                                })
                            })
                            .collect();
                        Ok(false)
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => Err(Error::Unauthorized),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.write_forbidden();
                        Ok(true)
                    }
                    Err(_) => {
                        self.flash
                            .put(StatusKind::Error, "Could not save the type.");
                        Ok(false)
                    }
                }
            }
            ModalAction::Edit { id, version, .. } => {
                let update = Self::type_update(&draft.values, category, *version);
                let id = *id;
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "update_reference_type",
                    contract: crate::agent_operations::administration::REFERENCE_UPDATE,
                };
                let mut input = serde_json::json!({
                    "kind": if spec.kind == Kind::LegalEntityType { "legal_entity_type" } else { "department_type" },
                    "id": id,
                    "version": update.version,
                    "name": update.name,
                    "category": update.category,
                    "description": update.description,
                });
                if let Some(fields) = input.as_object_mut() {
                    fields.retain(|_, value| !value.is_null());
                }
                let outcome = self.contracts.submit(db, &call, input).await;
                match outcome {
                    Ok(_) => {
                        self.draft = None;
                        self.flash.put(StatusKind::Success, spec.updated);
                        Ok(true)
                    }
                    Err(ContractError::InvalidInput(errors)) => {
                        draft.errors = errors
                            .into_iter()
                            .flat_map(|(field, messages)| {
                                messages.into_iter().map(move |message| {
                                    FieldError::new_owned(field.clone(), message)
                                })
                            })
                            .collect();
                        Ok(false)
                    }
                    Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
                        self.draft = None;
                        self.flash.put(StatusKind::Error, spec.not_found);
                        Ok(true)
                    }
                    Err(ContractError::Backend(Error::Conflict | Error::Stale { .. })) => {
                        self.draft = None;
                        self.flash.put(
                            StatusKind::Error,
                            "The record changed while you were editing. Review the current values and try again.",
                        );
                        Ok(true)
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => Err(Error::Unauthorized),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.write_forbidden();
                        Ok(true)
                    }
                    Err(_) => {
                        self.flash
                            .put(StatusKind::Error, "Could not save the type.");
                        Ok(false)
                    }
                }
            }
        }
    }

    async fn toggle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        id: Option<&str>,
    ) -> Result<()> {
        let Some(id) = params::positive_id(id) else {
            return Ok(());
        };
        let Some(row) = self.rows.iter().find(|row| row.id == id) else {
            return Ok(());
        };
        let call = Call {
            scope,
            credential,
            service: "core/company.pages",
            event: "toggle_active",
            contract: crate::agent_operations::administration::REFERENCE_TOGGLE,
        };
        let result = self.contracts.submit(db, &call, serde_json::json!({"kind":if self.spec.kind == Kind::LegalEntityType { "legal_entity_type" } else { "department_type" },"id":row.id,"version":row.version,"is_active":!row.is_active})).await;
        match result {
            Ok(_) => self.flash.put(StatusKind::Success, "Status updated."),
            Err(ContractError::Backend(Error::Unauthorized)) => return Err(Error::Unauthorized),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.write_forbidden()
            }
            Err(_) => self
                .flash
                .put(StatusKind::Error, "Could not update status."),
        }
        Ok(())
    }

    fn delete_refused(&mut self, name: &str, err: ContractError) -> Result<()> {
        match err {
            ContractError::InvalidInput(fields)
                if fields.values().flatten().any(|message| {
                    message == crate::agent_operations::administration::REFERENCE_IN_USE
                }) =>
            {
                self.flash
                    .put(StatusKind::Error, format!("{name}{}", self.spec.in_use));
            }
            ContractError::Backend(Error::Conflict | Error::Stale { .. }) => self.flash.put(
                StatusKind::Error,
                "The record changed before deletion. Review the current values and try again.",
            ),
            ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
                self.flash.put(StatusKind::Error, self.spec.not_found);
            }
            ContractError::Backend(Error::Unauthorized) => return Err(Error::Unauthorized),
            ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
                self.write_forbidden();
            }
            _ => self
                .flash
                .put(StatusKind::Error, "The type was not deleted."),
        }
        Ok(())
    }

    /// Deleting confirms through the shared dialog only when the delete preview
    /// succeeds: in-use, stale, missing or forbidden deletes are refused first.
    async fn request_delete(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        id: Option<&str>,
    ) -> Result<()> {
        let Some(id) = params::positive_id(id) else {
            return Ok(());
        };
        let Some(row) = self.fetch(db, id).await? else {
            self.flash.put(StatusKind::Error, self.spec.not_found);
            return Ok(());
        };
        let call = Call {
            scope,
            credential,
            service: "core/company.pages",
            event: "request_delete",
            contract: crate::agent_operations::administration::REFERENCE_DELETE,
        };
        let kind = if self.spec.kind == Kind::LegalEntityType {
            "legal_entity_type"
        } else {
            "department_type"
        };
        match self
            .contracts
            .preview(
                db,
                &call,
                serde_json::json!({"kind": kind, "id": row.id, "version": row.version}),
            )
            .await
        {
            Ok(_) => {
                self.flash.clear();
                self.pending_delete = Some(row);
            }
            Err(err) => self.delete_refused(&row.name, err)?,
        }
        Ok(())
    }
    async fn delete(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<()> {
        let Some(row) = self.pending_delete.take() else {
            return Ok(());
        };
        let call = Call {
            scope,
            credential,
            service: "core/company.pages",
            event: "delete",
            contract: crate::agent_operations::administration::REFERENCE_DELETE,
        };
        let result = self.contracts.submit(db, &call, serde_json::json!({"kind":if self.spec.kind == Kind::LegalEntityType { "legal_entity_type" } else { "department_type" },"id":row.id,"version":row.version})).await;
        match result {
            Ok(_) => self.flash.put(StatusKind::Success, self.spec.deleted),
            Err(err) => self.delete_refused(&row.name, err)?,
        }
        Ok(())
    }

    fn form(&self, draft: &Draft) -> Result<Html> {
        let spec = self.spec;
        // Each error line names its field (`summary_sentence`): "Code: Use only
        // letters…" for a sentence, "Label can't be blank." for a rule.
        let field = |key: &str, label: &str| {
            let identity = if spec.kind == Kind::LegalEntityType && matches!(key, "code" | "name") {
                format!("legal_entity_types.{key}")
            } else {
                String::new()
            };
            Field::in_form(spec.form_as, key)
                .grid_field(identity)
                .id(format!("{}-{}", spec.dom_field, key.replace('_', "-")))
                .label(label)
                .value(draft.values.get(key).cloned().unwrap_or_default())
                .errors(
                    draft
                        .errors
                        .iter()
                        .filter(|error| error.field == key)
                        .map(|error| summary_sentence(label, &error.message))
                        .collect(),
                )
                .attr("data-debounce", "300")
        };
        let editing = matches!(draft.action, ModalAction::Edit { .. });
        let code = if self.restricted.contains("code") {
            render(
                &RestrictedField::new(format!("{}-code", spec.dom_field), "Code")
                    .grid_field("legal_entity_types.code"),
            )?
        } else {
            let mut code = field("code", "Code")
                .placeholder(spec.code_placeholder)
                .hint("Letters, digits, '_', '-' and '.'; fixed once created.")
                .required();
            if let ModalAction::Edit { code: loaded, .. } = &draft.action {
                code = code.value(loaded.clone()).disabled();
            }
            render(&code)?
        };
        let name = field("name", "Label")
            .hint(spec.name_placeholder)
            .required();
        let category = spec.category().then(|| {
            field("category", "Category")
                .kind(InputKind::Select)
                .options(category_options())
                .required()
        });
        let description = field("description", "Description").kind(InputKind::Textarea);
        let active = if editing {
            None
        } else if self.restricted.contains("is_active") {
            Some(render(
                &RestrictedField::new(format!("{}-active", spec.dom_field), "Active")
                    .grid_field("legal_entity_types.is_active"),
            )?)
        } else {
            Some(render(
                &Field::in_form(spec.form_as, "is_active")
                    .grid_field(if spec.kind == Kind::LegalEntityType {
                        "legal_entity_types.is_active"
                    } else {
                        ""
                    })
                    .id(format!("{}-active", spec.dom_field))
                    .kind(InputKind::Switch)
                    .label("Active")
                    .value(
                        if draft.values.get("is_active").map(String::as_str) == Some("true") {
                            "true"
                        } else {
                            "false"
                        },
                    ),
            )?)
        };
        render(&FormView {
            form_id: spec.dom_form,
            save_event: if editing {
                "update_reference_type"
            } else {
                "create_reference_type"
            },
            code,
            name,
            category,
            description,
            active,
        })
    }

    pub async fn view(&mut self, db: &mut Db, scope: &Scope, requery: bool) -> Result<String> {
        if requery {
            self.load(db, scope).await?;
        }
        let spec = self.spec;
        let client = db.get().await?;
        let can_create = bilibi_authz::holds(&**client, scope, crate::CREATE).await?;
        let can_update = bilibi_authz::holds(&**client, scope, crate::UPDATE).await?;
        let can_delete = bilibi_authz::holds(&**client, scope, crate::DELETE).await?;

        let mut actions = render(&BackLink {
            id: spec.dom_back,
            href: "/companies",
            title: "Back to companies",
            ..BackLink::default()
        })?;
        // A new type always sets its code, which a restricted reader may not.
        let can_add = can_create && !self.restricted.contains("code");
        if std::mem::take(&mut self.open_new_on_load) && can_add && self.draft.is_none() {
            self.open_new();
        }
        if can_add {
            actions.push(&render(&CreateButton {
                noun: spec.add_label,
                id: spec.dom_new,
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        let header = render(&Header {
            title: Html::text(spec.page_title),
            actions: render(&super::views::Actions {
                class: "flex items-center gap-3",
                body: actions,
            })?,
            ..Header::default()
        })?;

        let mut categories = Vec::new();
        if spec.category() {
            for (key, label) in std::iter::once(("all", "All".to_owned())).chain(
                CATEGORIES
                    .iter()
                    .map(|category| (*category, capitalize(category))),
            ) {
                categories.push(render(&Button {
                    variant: if self.category == key {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    button_type: "button",
                    event: "filter_category",
                    name: "category",
                    value: key,
                    body: Html::text(&label),
                    ..Button::default()
                })?);
            }
        }

        let mut rows = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let id = row.id.to_string();
            let code = if self.restricted.contains("code") {
                render(&Restricted::new(format!("{}-{id}-code", spec.dom_field)))?
            } else {
                Html::raw(format!(
                    "<code class=\"text-xs font-medium\">{}</code>",
                    Html::text(&row.code)
                ))
            };
            let status = if self.restricted.contains("is_active") {
                render(&Restricted::new(format!("{}-{id}-active", spec.dom_field)))?
            } else {
                render(&Badge::status(
                    if row.is_active {
                        BadgeKind::Success
                    } else {
                        BadgeKind::Neutral
                    },
                    if row.is_active { "active" } else { "inactive" },
                ))?
            };
            let mut flex = FlexRow::new(&id)
                .slot("code", code)
                .slot(
                    "name",
                    Html::raw(format!(
                        "<span class=\"font-medium text-ink-strong\">{}</span>",
                        Html::text(&row.name)
                    )),
                )
                .slot(
                    "description",
                    Html::raw(format!(
                        "<span class=\"text-xs text-ink-subtle\">{}</span>",
                        Html::text(row.description.as_deref().unwrap_or("—"))
                    )),
                )
                .slot("is_active", status);
            if let Some(category) = &row.category {
                flex = flex.slot(
                    "category",
                    render(&Badge {
                        kind: BadgeKind::Neutral,
                        dot: false,
                        class: "",
                        body: Html::text(&capitalize(category)),
                    })?,
                );
            }
            let mut actions = Html::EMPTY;
            if can_update {
                // Availability the reader is restricted from offers no toggle.
                if !self.restricted.contains("is_active") {
                    actions.push(&Html::raw(format!(
                        "<button type=\"button\" id=\"{}-{id}\" data-event=\"toggle_active\" data-id=\"{id}\" class=\"text-xs text-ink-subtle hover:text-ink hover:underline\">{}</button>",
                        spec.dom_toggle,
                        if row.is_active { "Deactivate" } else { "Activate" }
                    )));
                }
                let button_id = format!("{}-{id}", spec.dom_edit);
                let label = format!("Edit {}", row.name);
                actions.push(&render(&IconButton {
                    id: &button_id,
                    event: "edit",
                    name: "id",
                    value: &id,
                    ..IconButton::edit(&label)
                })?);
            }
            if can_delete {
                let button_id = format!("{}-{id}", spec.dom_delete);
                let label = format!("Delete {}", row.name);
                actions.push(&render(&IconButton {
                    id: &button_id,
                    event: "request_delete",
                    name: "id",
                    value: &id,
                    ..IconButton::delete(&label)
                })?);
            }
            flex.actions = Html::raw(format!(
                "<div class=\"flex items-center gap-2\">{}</div>",
                actions.as_str()
            ));
            rows.push(flex);
        }
        let table = if spec.category() {
            &DEPARTMENT_KINDS
        } else {
            &LEGAL_KINDS
        };
        let ids = self.rows.iter().map(|row| row.id);
        table.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new(spec.dom_table, self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.caption = spec.caption;
        table.framed = false;
        table.actions = true;
        if self.rows.is_empty() {
            table.empty = Some(TableEmpty::State(if self.category != "all" {
                EmptyState::missing(
                    "No department types in this category",
                    "Show every category, or pick another one.",
                )
                .action(render(&Button {
                    id: "department-types-show-all",
                    button_type: "button",
                    event: "filter_category",
                    name: "category",
                    value: "all",
                    body: Html::text("Show all categories"),
                    ..Button::default()
                })?)
            } else {
                let empty = EmptyState::missing(spec.empty_title, spec.empty_reason);
                if can_add {
                    empty.action(render(&CreateButton {
                        noun: spec.add_label,
                        id: spec.dom_new_empty,
                        event: "new",
                        button_type: "button",
                        ..CreateButton::default()
                    })?)
                } else {
                    empty
                }
            }));
        }
        let card = render(&Card {
            id: spec.dom_card,
            inner_class: "p-0",
            body: render(&table)?,
            ..Card::default()
        })?;

        let modal = match &self.draft {
            Some(draft) => {
                let editing = matches!(draft.action, ModalAction::Edit { .. });
                render(&Modal {
                    id: spec.dom_modal,
                    title: if editing {
                        spec.edit_title
                    } else {
                        spec.new_title
                    },
                    cancel_event: "close_modal",
                    flash: Some(self.flash.map()),
                    body: self.form(draft)?,
                    ..Modal::default()
                })?
            }
            None => Html::EMPTY,
        };
        let confirm = match &self.pending_delete {
            Some(row) => render(
                &(ConfirmDialog {
                    id: spec.dom_confirm,
                    consequence: &format!("{} “{}” will be deleted.", spec.confirm_noun, row.name),
                    detail: spec.confirm_detail,
                    confirm: "Delete",
                    working: "Deleting…",
                    confirm_event: "delete",
                    cancel_event: "cancel_delete",
                }
                .destructive()),
            )?,
            None => Html::EMPTY,
        };
        View {
            flash: self.flash.map(),
            page_id: spec.dom_page,
            header,
            categories,
            card,
            modal,
            confirm,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for ReferenceTypes {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut requery = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    if query.get("new").map(String::as_str) == Some("1") {
                        self.open_new_on_load = true;
                    }
                }
                LiveInput::Event(event) => {
                    let get = |key: &str| event.get(key).and_then(Value::as_str);
                    match get("type") {
                        Some("grid") => {
                            self.columns.handle(
                                &params::string_values_checked(event, params::FIELD_LIMIT)
                                    .map_err(Error::refused)?,
                            );
                            requery = false;
                        }
                        Some("filter_category") if self.spec.category() => {
                            let category = get("category").unwrap_or("all");
                            if category == "all" || CATEGORIES.contains(&category) {
                                self.category = category.into();
                            }
                        }
                        Some("new") => {
                            self.open_new();
                            requery = false;
                        }
                        Some("edit") => {
                            self.open_edit(request.db, get("id")).await?;
                            requery = false;
                        }
                        Some("close_modal") => {
                            self.close_modal();
                            requery = false;
                        }
                        Some("validate") => {
                            self.validate(
                                params::form_values_checked(
                                    event,
                                    self.spec.form_as,
                                    params::FIELD_LIMIT,
                                )
                                .map_err(Error::refused)?,
                            );
                            requery = false;
                        }
                        Some("create_reference_type" | "update_reference_type") => {
                            requery = self
                                .save(
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    params::form_values_checked(
                                        event,
                                        self.spec.form_as,
                                        params::FIELD_LIMIT,
                                    )
                                    .map_err(Error::refused)?,
                                )
                                .await?;
                        }
                        Some("toggle_active") => {
                            self.toggle(request.db, request.scope, request.credential, get("id"))
                                .await?
                        }
                        Some("request_delete") => {
                            self.request_delete(
                                request.db,
                                request.scope,
                                request.credential,
                                get("id"),
                            )
                            .await?;
                            requery = self.pending_delete.is_none();
                        }
                        Some("cancel_delete") => {
                            self.pending_delete = None;
                            requery = false;
                        }
                        Some("delete") => {
                            self.delete(request.db, request.scope, request.credential)
                                .await?
                        }
                        Some("clear-flash") => {
                            self.flash.dismiss(get("key"));
                            requery = false;
                        }
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self.view(request.db, request.scope, requery).await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}
