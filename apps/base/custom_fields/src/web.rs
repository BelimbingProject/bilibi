//! The administration page (`base/custom_fields.pages`): `/admin/custom-fields`
//! lists the organisation's custom fields for every record type that offers
//! them, read first and edited in place. One list: the record type and the
//! status are a filter and a column, not separate pages. The list follows `base/picklists`' values page.
//!
//! Every change goes through the `base.custom_fields.*` contracts agents call
//! (`PageContracts::submit`), which recheck the capability in their own
//! transaction. A control the person may not use is hidden; a refused event is
//! a flash on the page, a refused inline edit an outcome on its field. Archive
//! and restore confirm through the shared dialog, which holds the field the
//! person picked, never a client value.
use crate::{
    definitions::{CustomFields, Definition, Kind, HELP_MAX, KEY_MAX},
    LABEL_MAX, MANAGE, PAGES,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome,
    CommitStates, CommitStatus, ConfirmDialog, CreateButton, EmptyState, Field, FilterToolbar,
    FlashMap, FlexRow, FlexTable, Form, Header, Html, IconButton, InlineEdit, InlineField,
    InputKind, ListColumns, ListSpec, ListState, Modal, Pagination, RowMode, StatusKind,
    TableEmpty, Toggle, ToolbarControl, NO_FLASH,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/custom_fields",
    static FIELDS = bilibi_table_columns::TableColumns::new("base_custom_fields")
        .key(&["record_type", "key"])
        .labels(&[("position", "Order"), ("archived_on", "Archived")])
        .shown(&[("picklist", "kind"), ("target", "kind")]);
}

pub(crate) const INDEX: &str = "/admin/custom-fields";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 50,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([
            ("record_type".into(), bilibi_ui::Filter::string("")),
            (
                "status".into(),
                bilibi_ui::Filter::one_of(&["active", "all"], "active"),
            ),
        ]),
        omit_blank: vec!["search".into(), "record_type".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("custom field list spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub fields: Arc<CustomFields>,
    pub contracts: Arc<PageContracts>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
fn flash_map(flash: &Option<(StatusKind, String)>) -> FlashMap<'_> {
    let mut map = NO_FLASH;
    if let Some((kind, message)) = flash {
        match kind {
            StatusKind::Success => map.success = message,
            StatusKind::Error => map.error = message,
            StatusKind::Warning => map.warning = message,
            StatusKind::Info => map.info = message,
        }
    }
    map
}
/// The shared dismiss, kept for every page that shows a flash.
fn clear_flash(flash: &mut Option<(StatusKind, String)>, key: Option<&str>) {
    if flash
        .as_ref()
        .is_some_and(|(kind, _)| Some(kind.name()) == key)
    {
        *flash = None;
    }
}

#[derive(Template)]
#[template(path = "custom_fields.html")]
struct View<'a> {
    id: &'a str,
    flash: FlashMap<'a>,
    header: Html,
    toolbar: Html,
    card: Html,
    dialog: Html,
}

#[derive(Template)]
#[template(
    source = r#"<span class="font-mono text-xs text-ink">{{ text }}</span>"#,
    ext = "html"
)]
struct KeyCell<'a> {
    text: &'a str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Archive,
    Restore,
}
/// The new-field dialog: what the person typed and what the contract refused.
#[derive(Default)]
struct Draft {
    values: HashMap<String, String>,
    errors: BTreeMap<String, Vec<String>>,
}

/// A contract's answer as the page reports it: done, or the sentence to show.
fn outcome(
    result: std::result::Result<Value, ContractError>,
) -> Result<std::result::Result<(), String>> {
    Ok(match result {
        Ok(_) => Ok(()),
        // Base Step-up and a lost session: the host prompts and comes back.
        Err(ContractError::Backend(
            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
        )) => return Err(error),
        Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
            Err(bilibi_ui::forbidden("change custom fields"))
        }
        Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
            Err("This field no longer exists; reload the page.".into())
        }
        Err(ContractError::InvalidInput(fields)) => Err(fields
            .iter()
            .flat_map(|(field, messages)| {
                // A whole sentence stands alone; a fragment follows its field.
                messages.iter().map(move |message| {
                    if message.starts_with(char::is_uppercase) {
                        message.clone()
                    } else {
                        format!("{} {message}", field.replace('_', " "))
                    }
                })
            })
            .collect::<Vec<_>>()
            .join("; ")),
        Err(_) => Err(
            "The change was not saved. Try again, and tell your administrator if it keeps failing."
                .into(),
        ),
    })
}

fn columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("label", "Label"),
        BuiltinColumn::new("key", "Key"),
        BuiltinColumn::new("record_type", "Record"),
        BuiltinColumn::new("kind", "Type"),
        BuiltinColumn::new("help", "Help text"),
        BuiltinColumn::new("watcher_condition", "Watcher condition"),
        BuiltinColumn::new("status", "Status"),
    ]
}

/// A field as one id: record types and keys hold no `.`, so it splits back.
fn row_id(definition: &Definition) -> String {
    format!("{}.{}", definition.record_type, definition.key)
}

struct Index {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    /// Every definition the person may see, as last read.
    definitions: Vec<Definition>,
    shown: usize,
    statuses: CommitStates,
    notice: Option<(StatusKind, String)>,
    draft: Option<Draft>,
    confirm: Option<(Confirm, Definition)>,
    flash: Option<(StatusKind, String)>,
}

impl Index {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        // columns: FIELDS
        let columns = KeptColumns::later(
            views.clone(),
            "base-custom-fields",
            ListColumns::mount("custom-fields", columns()).map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            rows_changed: true,
            definitions: Vec::new(),
            shown: 0,
            statuses: CommitStates::default(),
            notice: None,
            draft: None,
            confirm: None,
            flash: None,
        })
    }
    fn definition(&self, id: &str) -> Option<&Definition> {
        self.definitions
            .iter()
            .find(|definition| row_id(definition) == id)
    }
    fn call<'a>(
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
    ) -> Call<'a> {
        Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract,
        }
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        self.notice = None;
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self
                .columns
                .handle(
                    db,
                    scope,
                    &params::string_values_checked(value, params::FIELD_LIMIT)
                        .map_err(Error::refused)?,
                )
                .await
            {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => clear_flash(&mut self.flash, get("key")),
            "new" => self.draft = Some(Draft::default()),
            "close_new" => self.draft = None,
            "field_draft" => {
                let mut values = params::form_values_checked(value, "field", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let Some(before) = &self.draft {
                    if before.values.get("record_type") != values.get("record_type")
                        || before.values.get("picklist") != values.get("picklist")
                    {
                        values.remove("parent_field");
                    }
                    if before.values.get("kind") != values.get("kind") {
                        values.remove("picklist");
                        values.remove("parent_field");
                        values.remove("target");
                    }
                }
                self.draft = Some(Draft {
                    values,
                    errors: BTreeMap::new(),
                });
            }
            "create" => {
                let posted = params::form_values_checked(value, "field", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let text = |key: &str| posted.get(key).cloned().unwrap_or_default();
                let mut input = json!({
                    "record_type": text("record_type"),
                    "key": text("key"),
                    "label": text("label"),
                    "kind": text("kind"),
                });
                if !text("help").trim().is_empty() {
                    input["help"] = json!(text("help"));
                }
                if !text("picklist").is_empty() {
                    input["picklist"] = json!(text("picklist"));
                }
                if !text("parent_field").is_empty() {
                    input["parent_field"] = json!(text("parent_field"));
                }
                if !text("target").is_empty() {
                    input["target"] = json!(text("target"));
                }
                if text("watcher_condition") == "true" {
                    input["watcher_condition"] = json!(true);
                }
                let result = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &Self::call(scope, credential, "create", "base.custom_fields.define"),
                        input,
                    )
                    .await;
                let draft = Draft {
                    values: posted,
                    errors: BTreeMap::new(),
                };
                match result {
                    Ok(_) => {
                        self.draft = None;
                        self.flash = Some((
                            StatusKind::Success,
                            format!(
                                "“{}” was added.",
                                draft.values.get("label").map_or("", String::as_str).trim()
                            ),
                        ));
                    }
                    Err(ContractError::InvalidInput(fields)) => {
                        self.draft = Some(Draft {
                            errors: fields,
                            ..draft
                        });
                    }
                    other => {
                        self.draft = Some(draft);
                        if let Err(message) = outcome(other)? {
                            self.flash = Some((StatusKind::Error, message));
                        }
                    }
                }
            }
            "save_field" => {
                let field = get("field").unwrap_or_default();
                if !["label", "help"].contains(&field) {
                    return Err(Error::Invalid);
                }
                let id = get("id").unwrap_or_default();
                let submitted = get("value").unwrap_or_default();
                let version: i64 = get("version")
                    .unwrap_or_default()
                    .parse()
                    .map_err(|_| Error::Invalid)?;
                let Some(current) = self.definition(id).cloned() else {
                    self.notice = Some((
                        StatusKind::Error,
                        "This field no longer exists; reload the page.".into(),
                    ));
                    return Ok(());
                };
                let mut input = json!({
                    "record_type": current.record_type,
                    "key": current.key,
                    "label": current.label,
                    "version": version,
                });
                if let Some(help) = &current.help {
                    input["help"] = json!(help);
                }
                input[field] = json!(submitted);
                let result = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &Self::call(scope, credential, "save_field", "base.custom_fields.update"),
                        input,
                    )
                    .await;
                let status = match result {
                    // The refusal names the field itself; keep only the reasons.
                    Err(ContractError::InvalidInput(fields)) => {
                        let reasons: Vec<String> = fields.into_values().flatten().collect();
                        let reasons: Vec<&str> = reasons.iter().map(String::as_str).collect();
                        CommitStatus::refusal(field, submitted, &reasons)
                    }
                    other => match outcome(other)? {
                        Ok(()) => CommitStatus::Saved,
                        Err(message) if message == bilibi_ui::forbidden("change custom fields") => {
                            self.notice = Some((StatusKind::Error, message.clone()));
                            self.statuses.clear_saved();
                            CommitStatus::Error(message)
                        }
                        Err(message) => CommitStatus::refusal(field, submitted, &[&message]),
                    },
                };
                self.statuses.put(format!("{id}-{field}"), status);
            }
            "switch_watcher_condition" => {
                let Some(current) = self.definition(get("key").unwrap_or_default()).cloned() else {
                    self.notice = Some((
                        StatusKind::Error,
                        "This field no longer exists; reload the page.".into(),
                    ));
                    return Ok(());
                };
                let on = !current.watcher_condition;
                let mut input = json!({
                    "record_type": current.record_type,
                    "key": current.key,
                    "label": current.label,
                    "watcher_condition": on,
                    "version": current.version,
                });
                if let Some(help) = &current.help {
                    input["help"] = json!(help);
                }
                let result = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &Self::call(
                            scope,
                            credential,
                            "switch_watcher_condition",
                            "base.custom_fields.update",
                        ),
                        input,
                    )
                    .await;
                self.flash = Some(match outcome(result)? {
                    Ok(()) if on => (
                        StatusKind::Success,
                        format!("Watchers can now use “{}” in their conditions.", current.label),
                    ),
                    Ok(()) => (
                        StatusKind::Success,
                        format!("Watchers can no longer use “{}”. A rule that reads it stops until a new version is approved.", current.label),
                    ),
                    Err(message) => (StatusKind::Error, message),
                });
            }
            "request_archive" | "request_restore" => {
                let step = if get("type") == Some("request_archive") {
                    Confirm::Archive
                } else {
                    Confirm::Restore
                };
                if let Some(definition) = self.definition(get("key").unwrap_or_default()).cloned() {
                    self.flash = None;
                    self.confirm = Some((step, definition));
                }
            }
            "cancel_confirm" => self.confirm = None,
            "archive" | "restore" => {
                let Some((step, definition)) = self.confirm.take() else {
                    return Ok(());
                };
                let (event, contract, done) = match step {
                    Confirm::Archive => (
                        "archive",
                        "base.custom_fields.archive",
                        format!("“{}” was archived.", definition.label),
                    ),
                    Confirm::Restore => (
                        "restore",
                        "base.custom_fields.restore",
                        format!("“{}” was restored.", definition.label),
                    ),
                };
                if get("type") != Some(event) {
                    return Err(Error::Invalid);
                }
                let result = self
                    .pages
                    .contracts
                    .submit(db,
                        &Self::call(scope, credential, event, contract),
                        json!({"record_type": definition.record_type, "key": definition.key, "version": definition.version}),
                    )
                    .await;
                self.flash = Some(match outcome(result)? {
                    Ok(()) => (StatusKind::Success, done),
                    Err(message) => (StatusKind::Error, message),
                });
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn inline(
        &self,
        definition: &Definition,
        field: &str,
        label: &str,
        text: &str,
        edits: bool,
    ) -> InlineField {
        let id = row_id(definition);
        let mut inline = InlineField::new(
            format!("custom-field-{}-{field}", definition.id),
            field,
            label,
            text,
        )
        .version(definition.version)
        .status(self.statuses.get(&format!("{id}-{field}")));
        inline.id_value = id;
        if field != "label" {
            inline = inline.allow_empty();
        }
        if !edits {
            inline = inline.readonly();
        }
        inline
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let edits = effective_capabilities(&**client, scope)
            .await?
            .contains(MANAGE);
        self.definitions = pages
            .fields
            .definitions(&**client, scope, None, true)
            .await?;
        let all_status = self.state.filters.get("status").is_some_and(|s| s == "all");
        let record_type: String = self
            .state
            .filters
            .get("record_type")
            .cloned()
            .unwrap_or_default();
        let shown: Vec<Definition> = self
            .definitions
            .iter()
            .filter(|definition| all_status || !definition.archived())
            .filter(|definition| record_type.is_empty() || definition.record_type == *record_type)
            .filter(|definition| {
                bilibi_ui::matches_search(&self.state.search, &[&definition.key, &definition.label])
            })
            .cloned()
            .collect();
        let page = self.state.paginate(&shown);
        let (entries, counts) = (page.entries, page.counts);
        self.shown = entries.len();
        if self.rows_changed {
            self.columns.load(entries, row_id);
        }
        let mut actions = Html::EMPTY;
        if edits && pages.fields.record_types().next().is_some() {
            actions.push(&render(CreateButton {
                noun: "Field",
                id: "custom-field-new",
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        let header = render(Header {
            title: Html::text("Custom fields"),
            actions,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let mut records = vec![Choice::new("All records", "")];
        records.extend(
            pages
                .fields
                .record_types()
                .map(|record| Choice::new(record.label, record.id)),
        );
        let toolbar = render(FilterToolbar::new(
            "custom-fields-filters",
            vec![
                ToolbarControl::search(
                    "custom-fields-search",
                    "search",
                    "Search fields",
                    &form["search"],
                    "Search by label or key...",
                ),
                ToolbarControl::select(
                    "custom-fields-record-type",
                    "record_type",
                    "Record",
                    &form["record_type"],
                    records,
                ),
                ToolbarControl::select(
                    "custom-fields-status",
                    "status",
                    "Status",
                    &form["status"],
                    vec![
                        Choice::new("Active fields", "active"),
                        Choice::new("Include archived", "all"),
                    ],
                ),
            ],
        ))?;
        let compact = self.columns.mode() == RowMode::Compact;
        let mut rows = Vec::with_capacity(entries.len());
        for definition in entries {
            let record = pages
                .fields
                .record_type(&definition.record_type)
                .map_or(definition.record_type.as_str(), |record| record.label);
            let kind = match (&definition.picklist, &definition.target, compact) {
                (Some(list), _, false) => format!("{} · {list}", definition.kind.label()),
                (_, Some(target), false) => format!(
                    "{} · {}",
                    definition.kind.label(),
                    pages.fields.records().kind_label(target)
                ),
                _ => definition.kind.label().to_owned(),
            };
            let mut row = FlexRow::new(row_id(definition))
                .slot(
                    "label",
                    render(InlineEdit {
                        field: self.inline(definition, "label", "Label", &definition.label, edits),
                    })?,
                )
                .slot(
                    "key",
                    render(KeyCell {
                        text: &definition.key,
                    })?,
                )
                .slot("record_type", Html::text(record))
                .slot("kind", Html::text(&kind))
                .slot(
                    "help",
                    render(InlineEdit {
                        field: self.inline(
                            definition,
                            "help",
                            "Help text",
                            definition.help.as_deref().unwrap_or(""),
                            edits,
                        ),
                    })?,
                )
                .slot(
                    "watcher_condition",
                    if !definition.kind.watcher_condition_kind() {
                        Html::text("Not offered for this type")
                    } else if edits && !definition.archived() {
                        render(Toggle {
                            on: definition.watcher_condition,
                            label: &format!("Watcher condition: {}", definition.label),
                            id: &format!("custom-field-{}-rule-condition", definition.id),
                            event: "switch_watcher_condition",
                            name: "key",
                            value: &row_id(definition),
                            disabled: false,
                        })?
                    } else {
                        Html::text(if definition.watcher_condition {
                            "On"
                        } else {
                            "Off"
                        })
                    },
                )
                .slot(
                    "status",
                    render(if definition.archived() {
                        Badge::status(BadgeKind::Neutral, "Archived")
                    } else {
                        Badge::status(BadgeKind::Success, "Active")
                    })?,
                );
            if edits {
                row.actions = self.actions(definition)?;
            }
            row.dom_id = Some(format!("custom-field-{}", definition.id));
            rows.push(row);
        }
        let keys = entries.iter().map(|definition| {
            let stored =
                bilibi_table_columns::composite(&[&definition.record_type, &definition.key]);
            (row_id(definition), stored)
        });
        FIELDS
            .load_keyed(db, scope, &mut self.columns, keys)
            .await?;
        let client = db.get().await?;
        let mut table =
            FlexTable::new("custom-fields", self.columns.flex_columns(), rows).pagination(
                Pagination::new("custom-fields-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Custom fields";
        table.framed = false;
        table.actions = edits;
        if counts.total_entries == 0 {
            table.empty = Some(if pages.fields.record_types().next().is_none() {
                TableEmpty::Content(Html::text("No installed module offers custom fields yet."))
            } else if self.definitions.is_empty() {
                // Nothing exists, archived or not: the next step is adding one.
                let mut empty = EmptyState::missing("No custom fields have been added.", "");
                if edits {
                    empty.action = render(CreateButton {
                        noun: "Field",
                        id: "custom-field-new-empty",
                        event: "new",
                        button_type: "button",
                        ..CreateButton::default()
                    })?;
                }
                TableEmpty::State(empty)
            } else if self.state.search.trim().is_empty() && record_type.is_empty() && !all_status {
                // Fields exist and none is active, so every one is archived.
                TableEmpty::Content(Html::text(
                    "No active custom fields. Include archived fields to see them.",
                ))
            } else {
                TableEmpty::Content(Html::text("No field matches this search."))
            });
        }
        let card = render(Card {
            id: "custom-fields-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let dialog = match (&self.confirm, &self.draft) {
            (Some((Confirm::Archive, definition)), _) => render(ConfirmDialog{ id: "custom-field-archive-confirm",
                consequence: &format!("Archive “{}”?", definition.label),
                detail: "People stop seeing it in forms, lists and agent tools. Records keep the values already saved, and you can restore the field later.",
                confirm: "Archive",
                working: "Archiving…",
                confirm_event: "archive",
                cancel_event: "cancel_confirm",
            })?,
            (Some((Confirm::Restore, definition)), _) => render(ConfirmDialog{ id: "custom-field-restore-confirm",
                consequence: &format!("Restore “{}”?", definition.label),
                detail: "It comes back with the values records kept.",
                confirm: "Restore",
                working: "Restoring…",
                confirm_event: "restore",
                cancel_event: "cancel_confirm",
            })?,
            (None, Some(draft)) => self.new_dialog(&**client, scope, draft).await?,
            (None, None) => Html::EMPTY,
        };
        View {
            id: "custom-fields-page",
            flash: flash_map(&self.flash),
            header,
            toolbar,
            card,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// Archive or restore.
    fn actions(&self, definition: &Definition) -> Result<Html> {
        let id = row_id(definition);
        let (base, event, action) = if definition.archived() {
            (
                IconButton::new("unarchive", "Restore"),
                "request_restore",
                "restore",
            )
        } else {
            (IconButton::archive("Archive"), "request_archive", "archive")
        };
        let dom = format!("custom-field-{}-{action}", definition.id);
        render(IconButton {
            id: &dom,
            event,
            name: "key",
            value: &id,
            ..base
        })
    }

    async fn new_dialog(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        draft: &Draft,
    ) -> Result<Html> {
        let value = |key: &str| draft.values.get(key).cloned().unwrap_or_default();
        let errors = |key: &str| draft.errors.get(key).cloned().unwrap_or_default();
        let fields = &self.pages.fields;
        let mut body = Html::EMPTY;
        body.push(&render(
            Field::in_form("field", "record_type")
                .id("custom-field-new-record-type")
                .label("Record")
                .kind(InputKind::Select)
                .prompt("Choose…")
                .options(
                    fields
                        .record_types()
                        .map(|record| Choice::new(record.label, record.id))
                        .collect(),
                )
                .value(value("record_type"))
                .errors(errors("record_type"))
                .required(),
        )?);
        body.push(&render(
            Field::in_form("field", "label")
                .id("custom-field-new-label")
                .label("Label")
                .value(value("label"))
                .attr("maxlength", &LABEL_MAX.to_string())
                .errors(errors("label"))
                .required(),
        )?);
        body.push(&render(
            Field::in_form("field", "key")
                .id("custom-field-new-key")
                .label("Key")
                .value(value("key"))
                .hint("Lowercase letter then letters, digits and '_', fixed once created.")
                .attr("maxlength", &KEY_MAX.to_string())
                .errors(errors("key"))
                .required(),
        )?);
        body.push(&render(
            Field::in_form("field", "kind")
                .id("custom-field-new-kind")
                .label("Type")
                .kind(InputKind::Select)
                .prompt("Choose…")
                .options(
                    Kind::ALL
                        .into_iter()
                        .map(|kind| Choice::new(kind.label(), kind.as_str()))
                        .collect(),
                )
                .value(value("kind"))
                .hint("Fixed once created, keeping numbers exactly as written.")
                .errors(errors("kind"))
                .required(),
        )?);
        let kind = Kind::parse(&value("kind"));
        if kind.is_some_and(Kind::takes_picklist) {
            let lists = fields.choice_lists(client, scope).await?;
            let selected = value("picklist");
            body.push(&render(
                bilibi_ui::Combobox::new("custom-field-new-picklist", "field[picklist]")
                    .label("Pick-list")
                    .options(
                        lists
                            .iter()
                            .map(|list| Choice::new(&list.label, &list.key).detail(&list.key))
                            .collect(),
                    )
                    .value(&selected)
                    .hint("Manage values in Pick-lists.")
                    .errors(errors("picklist")),
            )?);
            if let Some(parent) = lists
                .iter()
                .find(|list| list.key == selected)
                .and_then(|list| list.parent.as_deref())
            {
                let record = value("record_type");
                let choices = self
                    .definitions
                    .iter()
                    .filter(|field| {
                        !field.archived()
                            && field.record_type == record
                            && field.kind == Kind::Choice
                            && field.picklist.as_deref() == Some(parent)
                    })
                    .map(|field| Choice::new(&field.label, &field.key).detail(&field.key))
                    .collect::<Vec<_>>();
                // One field can control it: choose it for the person.
                let controlling = match (value("parent_field"), choices.as_slice()) {
                    (chosen, [only]) if chosen.is_empty() => only.value.clone(),
                    (chosen, _) => chosen,
                };
                let hint = if choices.is_empty() {
                    "This list depends on another list. First add a Pick-list field that uses that list to this record."
                } else {
                    "The field whose value decides which of these choices appear."
                };
                body.push(&render(
                    bilibi_ui::Combobox::new("custom-field-new-parent", "field[parent_field]")
                        .label("Depends on")
                        .options(choices)
                        .value(controlling)
                        .hint(hint)
                        .errors(errors("parent_field")),
                )?);
            }
        }
        if kind == Some(Kind::Reference) {
            body.push(&render(
                Field::in_form("field", "target")
                    .id("custom-field-new-target")
                    .label("Kind of record")
                    .kind(InputKind::Select)
                    .prompt("Choose…")
                    .options(
                        fields
                            .reference_kinds()
                            .into_iter()
                            .map(|(key, label)| Choice::new(label, key))
                            .collect(),
                    )
                    .value(value("target"))
                    .errors(errors("target")),
            )?);
        }
        body.push(&render(
            Field::in_form("field", "help")
                .id("custom-field-new-help")
                .label("Help text")
                .value(value("help"))
                .attr("maxlength", &HELP_MAX.to_string())
                .errors(errors("help")),
        )?);
        body.push(&render(
            Field::in_form("field", "watcher_condition")
                .id("custom-field-new-rule-condition")
                .label("Watcher condition")
                .kind(InputKind::Switch)
                .value(if value("watcher_condition") == "true" {
                    "true"
                } else {
                    "false"
                })
                .hint("Offer this text, number, date, pick-list or yes/no field to watchers (otherwise watchers cannot read it).")
                .errors(errors("watcher_condition")),
        )?);
        let mut actions = render(Button {
            event: "close_new",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            variant: ButtonVariant::Primary,
            button_type: "submit",
            working: "Adding…",
            body: Html::text("Add field"),
            ..Button::default()
        })?);
        let form = Form {
            id: "custom-field-new-form",
            event: "field_draft",
            change: true,
            body,
            actions,
            ..Form::default()
        }
        .submit_event("create")
        .map_err(|_| Error::Internal)?;
        render(Modal {
            id: "custom-field-new-dialog",
            title: "New custom field",
            description: "It appears on the record straight away.",
            cancel_event: "close_new",
            flash: Some(flash_map(&self.flash)),
            body: form,
            ..Modal::default()
        })
    }
}

// ------------------------------------------------------------- live adapters

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.columns.at_address(values);
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            let mut query = self.state.to_params();
            query.extend(self.columns.params());
            Ok(LiveBody {
                html,
                query,
                rows: self.shown,
                notice: self.notice.take(),
                ..LiveBody::default()
            })
        })
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "index" => Some("Custom fields"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let html = match request.operation {
                "index" => {
                    Index::new(self.clone(), request.query)?
                        .render(request.db, scope)
                        .await?
                }
                _ => return Err(Error::NotFound),
            };
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "index" => Box::new(Index::new(self.clone(), request.query)?),
                _ => return Ok(None),
            };
            Ok(Some(state))
        })
    }
}
