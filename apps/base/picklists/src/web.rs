//! The operator page (`base/picklists.pages`): `/admin/picklists` lists the
//! mounted pick-lists the person may see, and `/admin/picklists/{key}` one
//! list's values, read first and edited in place. The list follows `base/events`' page and the in-row editors follow
//! `core/affiliation`'s.
//!
//! Every change goes through the `base.picklists.value.*` contracts agents
//! call (`PageContracts::submit`), which recheck the capability, the list's
//! own capability and the platform operator in their own transaction. A
//! control the person may not use is hidden; a refused event is a flash on
//! the page, a refused inline edit an outcome on its field. Retire and
//! restore confirm through the shared dialog, which holds the value the
//! person picked, never a client value.
mod index;

use crate::{
    declaration::Reach,
    values::{home, required, PickLists, PickValue},
    ListInfo, PAGES,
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
    params, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Choice,
    ColumnsOutcome, Combobox, CommitStates, CommitStatus, ConfirmDialog, CreateButton, Field,
    FilterToolbar, FlashMap, FlexRow, FlexTable, Form, Header, Html, IconButton, InlineChoice,
    InlineEdit, InlineField, ListColumns, ListSpec, ListState, Modal, MultiSelect, Pagination,
    StatusKind, TableEmpty, ToolbarControl, NO_FLASH,
};
use index::Index;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/picklists",
    static STORED = bilibi_table_columns::TableColumns::new("base_picklist_values")
        .labels(&[
            ("is_default", "Default"),
            ("position", "Order"),
            ("retired_on", "Retired"),
        ])
        .shown(&[("parent_codes", "parents"), ("labels", "translation")])
        .exclude(&[("list", "Every row is of the list this page shows")]);
}

pub(crate) const INDEX: &str = "/admin/picklists";
pub(crate) const VALUES: &str = "/admin/picklists/{key}";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
/// The translation column shows no language until the person picks one.
const NO_LANGUAGE: &str = "none";

fn languages() -> Vec<&'static str> {
    bilibi_locale::SUPPORTED
        .iter()
        .map(|entry| entry.language)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
/// A language's name, from the first catalogue entry that speaks it.
fn language_name(language: &str) -> &'static str {
    bilibi_locale::SUPPORTED
        .iter()
        .find(|entry| entry.language == language)
        .map_or("", |entry| {
            entry.label.split(" (").next().unwrap_or(entry.label)
        })
}
static VALUES_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    let mut allowed = vec![NO_LANGUAGE];
    allowed.extend(languages());
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 100,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([
            (
                "status".into(),
                bilibi_ui::Filter::one_of(&["active", "all"], "active"),
            ),
            (
                "language".into(),
                bilibi_ui::Filter::one_of(&allowed, NO_LANGUAGE),
            ),
        ]),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("pick-list values spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub lists: Arc<PickLists>,
    pub contracts: Arc<PageContracts>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
/// A list key as an element id, one-to-one: letters and digits stay, and
/// `-`, `.` and `_` become `-h`, `-d` and `-u`, so `a.b`, `a_b` and `a-b`
/// never share an id. Value rows use the value's numeric id instead.
fn dom(key: &str) -> String {
    let mut id = String::with_capacity(key.len());
    for c in key.chars() {
        match c {
            '-' => id.push_str("-h"),
            '.' => id.push_str("-d"),
            '_' => id.push_str("-u"),
            c => id.push(c),
        }
    }
    id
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
#[template(path = "picklists.html")]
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

#[derive(Template)]
#[template(
    source = r#"{% for badge in badges %}{{ badge }} {% endfor %}"#,
    ext = "html"
)]
struct Badges {
    badges: Vec<Html>,
}

/// What the person may do with lists, read once per render.
struct Standing {
    capabilities: BTreeSet<&'static str>,
    tenant: i64,
}
impl Standing {
    async fn load(client: &impl tokio_postgres::GenericClient, scope: &Scope) -> Result<Self> {
        Ok(Self {
            capabilities: effective_capabilities(client, scope).await?,
            tenant: scope.tenant(),
        })
    }
    fn sees(&self, list: &ListInfo) -> bool {
        list.capability
            .is_none_or(|capability| self.capabilities.contains(capability))
    }
    /// The facade's rule (`values::required`) read against the effective
    /// set: hides the editors only, the contract decides in its transaction.
    /// The installation list's home is the operator's tenant.
    fn edits(&self, list: &ListInfo, home: Option<i64>) -> bool {
        let required = required(list);
        self.capabilities.contains(required.capability)
            && required
                .list_capability
                .is_none_or(|capability| self.capabilities.contains(capability))
            && (!required.operator || home == Some(self.tenant))
    }
}

// --------------------------------------------------------------- the values

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Retire,
    Restore,
}
/// The new-value dialog: what the person typed and what the contract refused.
#[derive(Default)]
struct Draft {
    values: HashMap<String, String>,
    errors: BTreeMap<String, Vec<String>>,
}

struct Values {
    pages: Pages,
    list: ListInfo,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    /// Every value of the list, retired ones included, as last read.
    values: Vec<PickValue>,
    shown: usize,
    statuses: CommitStates,
    notice: Option<(StatusKind, String)>,
    draft: Option<Draft>,
    /// The rename dialog of a list the organisation created.
    rename: Option<Draft>,
    confirm: Option<(Confirm, PickValue)>,
    flash: Option<(StatusKind, String)>,
}

fn values_columns(list: &ListInfo) -> Vec<BuiltinColumn> {
    let mut columns = vec![
        BuiltinColumn::new("code", "Code"),
        BuiltinColumn::new("label", "Label"),
        BuiltinColumn::new("translation", "Translation"),
        BuiltinColumn::new("hint", "Hint"),
    ];
    if list.parent.is_some() {
        columns.push(BuiltinColumn::new("parents", "Belongs to"));
    }
    columns.push(BuiltinColumn::new("status", "Status"));
    columns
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
            Err(bilibi_ui::forbidden("change this list"))
        }
        Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
            Err("This value no longer exists; reload the page.".into())
        }
        Err(ContractError::InvalidInput(fields)) => Err(fields
            .iter()
            .flat_map(|(field, messages)| {
                messages
                    .iter()
                    .map(move |message| format!("{} {message}", field.replace('_', " ")))
            })
            .collect::<Vec<_>>()
            .join("; ")),
        Err(_) => Err(
            "The change was not saved. Try again, and tell your administrator if it keeps failing."
                .into(),
        ),
    })
}

impl Values {
    fn new(pages: Pages, list: ListInfo, query: &HashMap<String, String>) -> Result<Self> {
        // columns: STORED
        let columns = ListColumns::mount("picklist-values", values_columns(&list))
            .map_err(|_| Error::Internal)?;
        // Lists with a parent have one more column, so they keep their own.
        let page = if list.parent.is_some() {
            "base-picklists-parented-values"
        } else {
            "base-picklists-values"
        };
        let columns = KeptColumns::later(pages.views.clone(), page, columns, query);
        Ok(Self {
            pages,
            list: list.clone(),
            state: ListState::parse(query, VALUES_SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            rows_changed: true,
            values: Vec::new(),
            shown: 0,
            statuses: CommitStates::default(),
            notice: None,
            draft: None,
            rename: None,
            confirm: None,
            flash: None,
        })
    }
    fn language(&self) -> Option<&str> {
        self.state
            .filters
            .get("language")
            .map(String::as_str)
            .filter(|language| *language != NO_LANGUAGE)
    }
    fn value(&self, code: &str) -> Option<&PickValue> {
        self.values.iter().find(|value| value.code == code)
    }
    async fn reload(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        self.values = self
            .pages
            .lists
            .rows(&**client, scope, &self.list, "")
            .await?;
        Ok(())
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
    /// A confirmed or one-click write: its outcome is the page's flash.
    async fn submit(
        &mut self,
        db: &mut Db,
        call: Call<'_>,
        input: Value,
        done: impl Into<String>,
    ) -> Result<()> {
        let result = self.pages.contracts.submit(db, &call, input).await;
        self.flash = Some(match outcome(result)? {
            Ok(()) => (StatusKind::Success, done.into()),
            Err(message) => (StatusKind::Error, message),
        });
        Ok(())
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let key = self.list.key.clone();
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
            "create" => {
                let posted = params::form_values_checked(value, "value", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let mut input = json!({
                    "list": key,
                    "label": posted.get("label").cloned().unwrap_or_default(),
                });
                if let Some(code) = posted.get("code").filter(|code| !code.trim().is_empty()) {
                    input["code"] = json!(code);
                }
                if let Some(hint) = posted.get("hint").filter(|hint| !hint.trim().is_empty()) {
                    input["hint"] = json!(hint);
                }
                if let Some(parent) = posted.get("parent").filter(|parent| !parent.is_empty()) {
                    input["parents"] = json!([parent]);
                }
                let result = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &Self::call(scope, credential, "create", "base.picklists.value.create"),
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
                        // A refused parent is the parent field's error.
                        let errors = fields
                            .into_iter()
                            .map(|(field, messages)| {
                                (
                                    if field == "parents" {
                                        "parent".into()
                                    } else {
                                        field
                                    },
                                    messages,
                                )
                            })
                            .collect();
                        self.draft = Some(Draft { errors, ..draft });
                    }
                    other => {
                        self.draft = Some(draft);
                        if let Err(message) = outcome(other)? {
                            self.flash = Some((StatusKind::Error, message));
                        }
                    }
                }
            }
            "rename" => {
                self.rename = Some(Draft {
                    values: HashMap::from([("label".to_owned(), self.list.label.clone())]),
                    errors: BTreeMap::new(),
                })
            }
            "close_rename" => self.rename = None,
            "rename_list" => {
                let posted = params::form_values_checked(value, "list", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let result = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &Self::call(
                            scope,
                            credential,
                            "rename_list",
                            "base.picklists.list.rename",
                        ),
                        json!({"list": key, "label": posted.get("label").cloned().unwrap_or_default()}),
                    )
                    .await;
                match result {
                    Ok(saved) => {
                        if let Some(label) = saved["result"]["label"].as_str() {
                            self.list.label = label.to_owned();
                        }
                        self.rename = None;
                        self.flash = Some((StatusKind::Success, "Pick-list renamed.".into()));
                    }
                    Err(ContractError::InvalidInput(errors)) => {
                        self.rename = Some(Draft {
                            values: posted,
                            errors,
                        });
                    }
                    other => {
                        self.rename = Some(Draft {
                            values: posted,
                            errors: BTreeMap::new(),
                        });
                        if let Err(message) = outcome(other)? {
                            self.flash = Some((StatusKind::Error, message));
                        }
                    }
                }
            }
            "save_field" => {
                let field = get("field").unwrap_or_default();
                if !["label", "translation", "hint", "parents"].contains(&field) {
                    return Err(Error::Invalid);
                }
                let code = get("id").unwrap_or_default();
                let submitted = get("value").unwrap_or_default();
                let version: i64 = get("version")
                    .unwrap_or_default()
                    .parse()
                    .map_err(|_| Error::Invalid)?;
                let Some(current) = self.value(code).cloned() else {
                    self.notice = Some((
                        StatusKind::Error,
                        "This value no longer exists; reload the page.".into(),
                    ));
                    return Ok(());
                };
                let mut labels = current.labels.clone();
                let mut input = json!({
                    "list": key,
                    "code": code,
                    "label": current.label,
                    "version": version,
                    "parents": current.parents,
                });
                if let Some(hint) = &current.hint {
                    input["hint"] = json!(hint);
                }
                match field {
                    "label" => input["label"] = json!(submitted),
                    "hint" => input["hint"] = json!(submitted),
                    "parents" => {
                        input["parents"] = json!(submitted
                            .split(',')
                            .map(str::trim)
                            .filter(|code| !code.is_empty())
                            .collect::<Vec<_>>())
                    }
                    _ => {
                        let language = self.language().ok_or(Error::Invalid)?.to_owned();
                        labels.insert(language, submitted.to_owned());
                    }
                }
                input["labels"] = json!(labels);
                let result = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &Self::call(
                            scope,
                            credential,
                            "save_field",
                            "base.picklists.value.update",
                        ),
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
                        Err(message) if message == bilibi_ui::forbidden("change this list") => {
                            self.notice = Some((StatusKind::Error, message.clone()));
                            self.statuses.clear_saved();
                            CommitStatus::Error(message)
                        }
                        Err(message) => CommitStatus::refusal(field, submitted, &[&message]),
                    },
                };
                self.statuses.put(format!("{code}-{field}"), status);
            }
            "move_up" | "move_down" => {
                let event = if get("type") == Some("move_up") {
                    "move_up"
                } else {
                    "move_down"
                };
                let code = get("key").unwrap_or_default();
                let mut codes: Vec<String> =
                    self.values.iter().map(|value| value.code.clone()).collect();
                let Some(at) = codes.iter().position(|c| c == code) else {
                    return Ok(());
                };
                let to = match event {
                    "move_up" if at > 0 => at - 1,
                    "move_down" if at + 1 < codes.len() => at + 1,
                    _ => return Ok(()),
                };
                codes.swap(at, to);
                self.submit(
                    db,
                    Self::call(scope, credential, event, "base.picklists.value.reorder"),
                    json!({"list": key, "codes": codes}),
                    "The order was saved.",
                )
                .await?;
            }
            "make_default" => {
                let code = get("key").unwrap_or_default().to_owned();
                self.submit(
                    db,
                    Self::call(
                        scope,
                        credential,
                        "make_default",
                        "base.picklists.value.default",
                    ),
                    json!({"list": key, "code": code}),
                    format!("{code} now pre-fills new records."),
                )
                .await?;
            }
            "clear_default" => {
                self.submit(
                    db,
                    Self::call(
                        scope,
                        credential,
                        "clear_default",
                        "base.picklists.value.default",
                    ),
                    json!({"list": key}),
                    "New records start with no value chosen.",
                )
                .await?;
            }
            "request_retire" | "request_restore" => {
                let step = if get("type") == Some("request_retire") {
                    Confirm::Retire
                } else {
                    Confirm::Restore
                };
                if let Some(value) = self.value(get("key").unwrap_or_default()).cloned() {
                    self.flash = None;
                    self.confirm = Some((step, value));
                }
            }
            "cancel_confirm" => self.confirm = None,
            "retire" | "restore" => {
                let Some((step, value)) = self.confirm.take() else {
                    return Ok(());
                };
                let (event, contract, done) = match step {
                    Confirm::Retire => (
                        "retire",
                        "base.picklists.value.retire",
                        format!("“{}” was retired.", value.label),
                    ),
                    Confirm::Restore => (
                        "restore",
                        "base.picklists.value.restore",
                        format!("“{}” was restored.", value.label),
                    ),
                };
                if get("type") != Some(event) {
                    return Err(Error::Invalid);
                }
                self.submit(
                    db,
                    Self::call(scope, credential, event, contract),
                    json!({"list": key, "code": value.code, "version": value.version}),
                    done,
                )
                .await?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn inline(
        &self,
        value: &PickValue,
        field: &str,
        label: &str,
        text: &str,
        edits: bool,
    ) -> InlineField {
        let mut inline =
            InlineField::new(format!("picklist-{}-{field}", value.id), field, label, text)
                .version(value.version)
                .status(self.statuses.get(&format!("{}-{field}", value.code)));
        inline.id_value = value.code.clone();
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
        let list = &self.list.clone();
        let client = db.get().await?;
        let standing = Standing::load(&**client, scope).await?;
        if !standing.sees(list) {
            return Err(Error::Forbidden);
        }
        let edits = standing.edits(list, home(&**client, scope, list).await?);
        self.reload(db, scope).await?;
        let language = self.language().map(str::to_owned);
        let all_status = self.state.filters.get("status").is_some_and(|s| s == "all");
        let shown: Vec<PickValue> = self
            .values
            .iter()
            .filter(|value| all_status || !value.retired())
            .filter(|value| {
                bilibi_ui::matches_search(&self.state.search, &[&value.code, &value.label])
            })
            .cloned()
            .collect();
        let page = self.state.paginate(&shown);
        let (entries, counts) = (page.entries, page.counts);
        self.shown = entries.len();
        if self.rows_changed {
            self.columns.load(entries, |value| value.code.clone());
        }
        let back = render(BackLink {
            href: INDEX,
            id: "picklist-back",
            title: "All pick-lists",
            class: "",
        })?;
        let mut actions = back;
        if edits {
            actions.push(&render(CreateButton {
                noun: "Value",
                id: "picklist-new",
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        let subtitle = match list.reach {
            Reach::Tenant => "Codes cannot be changed. Rename or retire values as needed.",
            Reach::Installation => {
                "This list is shared across organisations and managed by the platform operator."
            }
        };
        // A list the organisation created can be renamed; a mounted list
        // keeps the name its module declares.
        let renames = edits && list.declaration.is_none();
        let title_actions = if renames {
            render(IconButton {
                id: "picklist-rename",
                event: "rename",
                button_type: "button",
                context: bilibi_ui::IconContext::Inline,
                ..IconButton::edit("Rename this pick-list")
            })?
        } else {
            Html::EMPTY
        };
        let header = render(Header {
            title: Html::text(&list.label),
            title_actions,
            subtitle,
            actions,
        })?;
        let form = self.state.filters_form();
        let mut languages = vec![Choice::new("No translation", NO_LANGUAGE)];
        languages.extend(languages_choices());
        let toolbar = render(FilterToolbar::new(
            "picklist-filters",
            vec![
                ToolbarControl::search(
                    "picklist-search",
                    "search",
                    "Search values",
                    &form["search"],
                    "Search by code or label...",
                ),
                ToolbarControl::select(
                    "picklist-status",
                    "status",
                    "Status",
                    &form["status"],
                    vec![
                        Choice::new("Active values", "active"),
                        Choice::new("Include retired", "all"),
                    ],
                ),
                ToolbarControl::select(
                    "picklist-language",
                    "language",
                    "Translation",
                    &form["language"],
                    languages,
                ),
            ],
        ))?;
        let translation_label = match &language {
            Some(language) => format!("Label in {}", language_name(language)),
            None => "Translation".into(),
        };
        let last = self.values.len().saturating_sub(1);
        let parents = match list.parent.as_deref() {
            Some(parent) => self.parent_options(&**client, scope, parent).await?,
            None => Vec::new(),
        };
        let mut rows = Vec::with_capacity(entries.len());
        for value in entries {
            let position = self
                .values
                .iter()
                .position(|v| v.code == value.code)
                .unwrap_or_default();
            let translation = match &language {
                Some(language) => render(InlineEdit {
                    field: self.inline(
                        value,
                        "translation",
                        &translation_label,
                        value.labels.get(language).map_or("", String::as_str),
                        edits,
                    ),
                })?,
                None => Html::text(
                    &value
                        .labels
                        .iter()
                        .map(|(language, label)| format!("{language}: {label}"))
                        .collect::<Vec<_>>()
                        .join(" · "),
                ),
            };
            let mut badges = vec![if value.retired() {
                render(Badge::status(BadgeKind::Neutral, "Retired"))?
            } else {
                render(Badge::status(BadgeKind::Success, "Active"))?
            }];
            if value.default {
                badges.push(render(Badge::status(BadgeKind::Plain, "Default"))?);
            }
            if value.locked {
                badges.push(render(Badge::status(BadgeKind::Warning, "Locked"))?);
            }
            let mut row = FlexRow::new(value.code.clone())
                .slot("code", render(KeyCell { text: &value.code })?)
                .slot(
                    "label",
                    render(InlineEdit {
                        field: self.inline(value, "label", "Label", &value.label, edits),
                    })?,
                )
                .slot("translation", translation)
                .slot(
                    "hint",
                    render(InlineEdit {
                        field: self.inline(
                            value,
                            "hint",
                            "Hint",
                            value.hint.as_deref().unwrap_or(""),
                            edits,
                        ),
                    })?,
                )
                .slot("status", render(Badges { badges })?);
            if list.parent.is_some() {
                let field = self.inline(
                    value,
                    "parents",
                    "Belongs to",
                    &value.parents.join(","),
                    edits,
                );
                let mut options = Vec::new();
                let mut labels = Vec::new();
                for (choice, retired) in &parents {
                    let held = value.parents.contains(&choice.value);
                    if held {
                        labels.push(choice.label.as_str());
                    }
                    if held || !retired {
                        options.push(choice.clone());
                    }
                }
                let editor = MultiSelect::new(format!("picklist-parents-{}", value.id), "parents")
                    .label("Belongs to")
                    .in_fact()
                    .options(options)
                    .values(value.parents.clone());
                row = row.slot(
                    "parents",
                    render(InlineChoice {
                        field,
                        display: Html::text(&labels.join(", ")),
                        editor: render(editor)?,
                    })?,
                );
            }
            if edits {
                row.actions = self.actions(value, position, last)?;
            }
            row.dom_id = Some(format!("picklist-value-{}", value.id));
            rows.push(row);
        }
        let keys = entries
            .iter()
            .map(|value| (value.code.clone(), value.id.to_string()));
        STORED
            .load_keyed(db, scope, &mut self.columns, keys)
            .await?;
        let mut table = FlexTable::new("picklist-values", self.columns.flex_columns(), rows)
            .pagination(Pagination::new("picklist-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.caption = &list.label;
        table.framed = false;
        table.actions = edits;
        if counts.total_entries == 0 {
            let empty_search = self.state.search.trim().is_empty();
            table.empty = Some(TableEmpty::Content(Html::text(
                if empty_search && self.values.is_empty() && edits {
                    "No values yet. Use + Value to add the first."
                } else if empty_search && (all_status || self.values.is_empty()) {
                    "This list has no values."
                } else if empty_search {
                    "No active values. Include retired values to see them."
                } else {
                    "No value matches this search."
                },
            )));
        }
        let card = render(Card {
            id: "picklist-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let dialog = match (&self.confirm, &self.draft) {
            (Some((Confirm::Retire, value)), _) => render(ConfirmDialog{ id: "picklist-retire-confirm",
                consequence: &format!("Retire “{}”?", value.label),
                detail: "New records cannot use this value. Existing records keep it, marked as retired. You can restore it later.",
                confirm: "Retire",
                working: "Retiring…",
                confirm_event: "retire",
                cancel_event: "cancel_confirm",
            }.destructive())?,
            (Some((Confirm::Restore, value)), _) => render(ConfirmDialog{ id: "picklist-restore-confirm",
                consequence: &format!("Restore “{}”?", value.label),
                detail: "New records can choose it again.",
                confirm: "Restore",
                working: "Restoring…",
                confirm_event: "restore",
                cancel_event: "cancel_confirm",
            })?,
            (None, Some(draft)) => self.new_dialog(db, scope, draft).await?,
            (None, None) => match &self.rename {
                Some(draft) if renames => self.rename_dialog(draft)?,
                _ => Html::EMPTY,
            },
        };
        View {
            id: "picklist-values-page",
            flash: flash_map(&self.flash),
            header,
            toolbar,
            card,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// Move up and down, make or clear the default, retire or restore.
    fn actions(&self, value: &PickValue, position: usize, last: usize) -> Result<Html> {
        let id = |action: &str| format!("picklist-{}-{action}", value.id);
        let mut html = Html::EMPTY;
        let mut button =
            |base: IconButton<'_>, event: &str, action: &str, writes: bool| -> Result<()> {
                let id = id(action);
                html.push(&render(IconButton {
                    id: &id,
                    event,
                    data_role: if writes { "write" } else { "" },
                    name: "key",
                    value: &value.code,
                    ..base
                })?);
                Ok(())
            };
        if position > 0 {
            button(
                IconButton::new("sort-asc", "Move up"),
                "move_up",
                "up",
                false,
            )?;
        }
        if position < last {
            button(
                IconButton::new("sort-desc", "Move down"),
                "move_down",
                "down",
                false,
            )?;
        }
        if value.retired() {
            button(
                IconButton::new("unarchive", "Restore"),
                "request_restore",
                "restore",
                false,
            )?;
        } else {
            if value.default {
                button(
                    IconButton::new("close", "Stop pre-filling this value"),
                    "clear_default",
                    "clear-default",
                    true,
                )?;
            } else {
                button(
                    IconButton::new("confirm", "Pre-fill new records with this value"),
                    "make_default",
                    "default",
                    true,
                )?;
            }
            if !value.locked {
                button(
                    IconButton::archive("Retire"),
                    "request_retire",
                    "retire",
                    false,
                )?;
            }
        }
        Ok(html)
    }

    /// What a new value may belong to: every active value of the parent
    /// list. Not `choices`, which a record's form narrows by the parent's own
    /// parent: curation has no chosen ancestor, so a list two levels down
    /// would get no options. When the parent list is itself dependent, each
    /// option names its own parents, so equal labels stay apart.
    async fn parent_options(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        parent: &str,
    ) -> Result<Vec<(Choice, bool)>> {
        let lists = &self.pages.lists;
        let parent = lists.resolve(client, scope, parent).await?;
        let language = lists.language(client, scope).await?;
        let above: HashMap<String, String> = match parent.parent.as_deref() {
            Some(grandparent) => lists
                .rows(
                    client,
                    scope,
                    &lists.resolve(client, scope, grandparent).await?,
                    "",
                )
                .await?
                .into_iter()
                .map(|value| (value.code.clone(), value.label_in(language).to_owned()))
                .collect(),
            None => HashMap::new(),
        };
        Ok(lists
            .rows(client, scope, &parent, "")
            .await?
            .into_iter()
            .map(|value| {
                let mut label = value.label_in(language).to_owned();
                if !value.parents.is_empty() && parent.parent.is_some() {
                    let under: Vec<&str> = value
                        .parents
                        .iter()
                        .map(|code| above.get(code).map_or(code.as_str(), String::as_str))
                        .collect();
                    label = format!("{label} — under {}", under.join(", "));
                }
                let retired = value.retired();
                if retired {
                    label.push_str(" (Retired)");
                }
                (Choice::new(label, &value.code).detail(value.code), retired)
            })
            .collect())
    }

    fn rename_dialog(&self, draft: &Draft) -> Result<Html> {
        let body = render(
            Field::in_form("list", "label")
                .id("picklist-rename-name")
                .label("Name")
                .value(draft.values.get("label").cloned().unwrap_or_default())
                .attr("maxlength", "120")
                .errors(draft.errors.get("label").cloned().unwrap_or_default())
                .required(),
        )?;
        let mut actions = render(Button {
            event: "close_rename",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            variant: ButtonVariant::Primary,
            button_type: "submit",
            working: "Saving…",
            body: Html::text("Rename"),
            ..Button::default()
        })?);
        render(Modal {
            id: "picklist-rename-dialog",
            title: "Rename pick-list",
            description: "Renames the list without changing the key or values.",
            cancel_event: "close_rename",
            flash: Some(flash_map(&self.flash)),
            body: render(Form {
                id: "picklist-rename-form",
                event: "rename_list",
                body,
                actions,
                ..Form::default()
            })?,
            ..Modal::default()
        })
    }

    async fn new_dialog(&self, db: &Db, scope: &Scope, draft: &Draft) -> Result<Html> {
        let value = |key: &str| draft.values.get(key).cloned().unwrap_or_default();
        let errors = |key: &str| draft.errors.get(key).cloned().unwrap_or_default();
        let mut body = Html::EMPTY;
        body.push(&render(
            Field::in_form("value", "label")
                .id("picklist-new-label")
                .label("Label")
                .value(value("label"))
                .attr("maxlength", "160")
                .errors(errors("label"))
                .required(),
        )?);
        body.push(&render(
            Field::in_form("value", "code")
                .id("picklist-new-code")
                .label("Code")
                .value(value("code"))
                .hint("Blank generates the code from the label, and it never changes.")
                .attr("maxlength", "64")
                .errors(errors("code")),
        )?);
        if let Some(parent) = self.list.parent.as_deref() {
            let client = db.get().await?;
            let options = self
                .parent_options(&**client, scope, parent)
                .await?
                .into_iter()
                .filter_map(|(choice, retired)| (!retired).then_some(choice))
                .collect();
            body.push(&render(
                Combobox::new("picklist-new-parent", "value[parent]")
                    .label("Belongs to")
                    .placeholder("Choose…")
                    .options(options)
                    .value(value("parent"))
                    .hint("Add more parents after saving.")
                    .errors(errors("parent")),
            )?);
        }
        body.push(&render(
            Field::in_form("value", "hint")
                .id("picklist-new-hint")
                .label("Hint")
                .value(value("hint"))
                .attr("maxlength", "255")
                .errors(errors("hint")),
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
            body: Html::text("Add value"),
            ..Button::default()
        })?);
        let form = render(Form {
            id: "picklist-new-form",
            event: "create",
            body,
            actions,
            ..Form::default()
        })?;
        render(Modal {
            id: "picklist-new-dialog",
            title: "New value",
            description: "People can choose it in new records straight away.",
            cancel_event: "close_new",
            flash: Some(flash_map(&self.flash)),
            body: form,
            ..Modal::default()
        })
    }
}

fn languages_choices() -> Vec<Choice> {
    languages()
        .into_iter()
        .map(|language| Choice::new(language_name(language), language))
        .collect()
}

// ------------------------------------------------------------- live adapters

impl LiveState<Scope, Error> for Values {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state = ListState::parse(values, VALUES_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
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

impl Pages {
    async fn list(&self, request: &PageRequest<'_, Scope>) -> Result<ListInfo> {
        let key = request.path.get("key").ok_or(Error::NotFound)?;
        let client = request.db.get().await?;
        let scope = request.scope.ok_or(Error::Unauthorized)?;
        self.lists.resolve(&**client, scope, key).await
    }
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "A pick-list is a set of choices offered in forms.";
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "index" => Some("Pick-lists"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let (html, title) = match request.operation {
                "index" => (
                    Index::new(self.clone(), request.query, request.framed)?
                        .render(request.db, scope)
                        .await?,
                    None,
                ),
                "values" => {
                    let list = self.list(&request).await?;
                    (
                        Values::new(self.clone(), list.clone(), request.query)?
                            .render(request.db, scope)
                            .await?,
                        Some(list.label.to_owned()),
                    )
                }
                _ => return Err(Error::NotFound),
            };
            Ok(PageBody {
                html,
                live: true,
                title,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "index" => Box::new(Index::new(self.clone(), request.query, request.framed)?),
                "values" => Box::new(Values::new(
                    self.clone(),
                    self.list(&request).await?,
                    request.query,
                )?),
                _ => return Ok(None),
            };
            Ok(Some(state))
        })
    }
}
