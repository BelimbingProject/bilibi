//! The Templates page (`/admin/templates`): a read-only list of every wording
//! template and print layout in the system, so a company can see which ones it
//! has not customised yet. It reads the template operations agents call
//! (`PageContracts::read`), so each read keeps its own capability checks, and it
//! has no editor: an AI assistant changes and renders templates.
use crate::{operations::owner, Text};
use askama::Template;
use bilibi_agent_api::{page::PageContracts, Error as ContractError};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    inline::{InlineField, InlineLongText},
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, ActionLink, Alert, BuiltinColumn, Button, Card, Choice, ColumnsOutcome, FilterToolbar,
    FlashMap, FlexRow, FlexTable, Header, Html, IconButton, ListColumns, ListSpec, ListState,
    Modal, ModalWidth, Pagination, SectionHeading, StatusKind, TableEmpty, ToolbarControl,
    NO_FLASH,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

pub(crate) const INDEX: &str = "/admin/templates";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
/// The audit capability that lets a reader open the change trail.
const AUDIT_LIST: &str = "admin.audit.log.list";

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 50,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([
            (
                "kind".into(),
                bilibi_ui::Filter::one_of(&["all", "wording", "print"], "all"),
            ),
            (
                "status".into(),
                bilibi_ui::Filter::one_of(&["all", "standard", "customised"], "all"),
            ),
        ]),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("templates list spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    pub db: Db,
    pub contracts: Arc<PageContracts>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Wording,
    Print,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Self::Wording => "wording",
            Self::Print => "print",
        }
    }
    fn noun(self) -> &'static str {
        match self {
            Self::Wording => "Wording",
            Self::Print => "Print layout",
        }
    }
}

#[derive(Clone)]
struct Row {
    id: String,
    key: String,
    kind: Kind,
    label: String,
    used_for: String,
    customised: bool,
    language: String,
}

/// What the open "View wording and preview" dialog shows.
struct Detail {
    title: String,
    wording: String,
    preview: Option<String>,
    sample_pdf: Option<String>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id="templates-page") %}{{ header }}{{ help }}{{ toolbar }}{{ card }}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct View<'a> {
    flash: FlashMap<'a>,
    header: Html,
    help: Html,
    toolbar: Html,
    card: Html,
    dialog: Html,
}

/// The feature a template belongs to, read from its owner-prefixed key
/// (`core.user.password_reset` is the "User" area).
fn area(key: &str) -> String {
    let word = key.split('.').nth(1).unwrap_or(key).replace('_', " ");
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn wording_use(entry: &Value) -> String {
    let outputs = entry["outputs"].as_array().cloned().unwrap_or_default();
    let what = if outputs.iter().any(|output| output == "portal_notice") {
        "notice on the customer portal"
    } else {
        match entry["audience"].as_str() {
            Some("staff") => "email to staff",
            Some("customer") => "email to customers",
            _ => "email to anyone",
        }
    };
    let key = entry["key"].as_str().unwrap_or_default();
    if entry["editable"] == false {
        format!("{}: {what} · fixed wording", area(key))
    } else {
        format!("{}: {what}", area(key))
    }
}

fn slot_text(slots: &Value) -> String {
    slots
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(slot, value)| Some(format!("{slot}: {}", value.as_str()?)))
        .collect::<Vec<_>>()
        .join("\n")
}

struct Index {
    pages: Pages,
    state: ListState,
    columns: ListColumns,
    rows: Vec<Row>,
    detail: Option<Detail>,
    rows_changed: bool,
    shown: usize,
    flash: Option<(StatusKind, String)>,
}

impl Index {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            pages,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount(
                "templates",
                vec![
                    BuiltinColumn::new("label", "Label"),
                    BuiltinColumn::new("kind", "Type"),
                    BuiltinColumn::new("used_for", "Used for"),
                    BuiltinColumn::new("status", "Status"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            detail: None,
            rows_changed: true,
            shown: 0,
            flash: None,
        })
    }

    async fn read(&self, scope: &Scope, operation: &str, input: &Value) -> Result<Value> {
        match self.pages.contracts.read(scope, operation, input).await {
            Ok(reply) => Ok(reply["result"].clone()),
            Err(ContractError::Backend(error)) => Err(error),
            Err(ContractError::Forbidden) => Err(Error::Forbidden),
            Err(ContractError::NotFound) => Err(Error::NotFound),
            Err(_) => Err(Error::Internal),
        }
    }

    /// Every template, wording and print layout, with whether any published
    /// override exists for it.
    async fn load(&mut self, scope: &Scope) -> Result<()> {
        let none = json!({});
        let wording = self
            .read(scope, "base.templates.catalogue.list", &none)
            .await?;
        let overridden = self
            .read(scope, "base.templates.override.list", &none)
            .await?;
        let prints = self.read(scope, "base.templates.print.list", &none).await?;
        let print_overridden = self
            .read(scope, "base.templates.print.overrides", &none)
            .await?;
        let keys = |value: &Value| -> BTreeSet<String> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| row["key"].as_str().map(str::to_owned))
                .collect()
        };
        let (wording_custom, print_custom) = (keys(&overridden), keys(&print_overridden));
        let mut rows = Vec::new();
        for entry in wording.as_array().into_iter().flatten() {
            let (Some(key), Some(label)) = (entry["key"].as_str(), entry["label"].as_str()) else {
                continue;
            };
            rows.push(Row {
                id: format!("wording:{key}"),
                key: key.into(),
                kind: Kind::Wording,
                label: label.into(),
                used_for: wording_use(entry),
                customised: wording_custom.contains(key),
                language: entry["base_language"].as_str().unwrap_or("en").into(),
            });
        }
        for entry in prints.as_array().into_iter().flatten() {
            let (Some(key), Some(label)) = (entry["key"].as_str(), entry["label"].as_str()) else {
                continue;
            };
            rows.push(Row {
                id: format!("print:{key}"),
                key: key.into(),
                kind: Kind::Print,
                label: label.into(),
                used_for: format!("{}: printed document", area(key)),
                customised: print_custom.contains(key),
                language: entry["languages"][0].as_str().unwrap_or("en").into(),
            });
        }
        rows.sort_by_key(|row| (row.label.to_lowercase(), row.id.clone()));
        self.rows = rows;
        Ok(())
    }

    /// The same read an assistant makes, so the dialog shows what is in force.
    async fn inspect(&mut self, scope: &Scope, id: &str) -> Result<()> {
        let Some(row) = self.rows.iter().find(|row| row.id == id).cloned() else {
            return Ok(());
        };
        let input = json!({"key": row.key, "language": row.language});
        self.detail = Some(match row.kind {
            Kind::Wording => {
                let reply = self
                    .read(scope, "base.templates.template.get", &input)
                    .await?;
                let slots = &reply["wording"]["effective"]["slots"];
                let preview = serde_json::from_value::<Text>(slots.clone())
                    .ok()
                    .and_then(|text| owner().ok()?.get(&row.key).ok()?.preview(&text).ok())
                    .map(|text| slot_text(&json!(text)));
                Detail {
                    title: row.label,
                    wording: slot_text(slots),
                    preview,
                    sample_pdf: None,
                }
            }
            Kind::Print => {
                let reply = self
                    .read(scope, "base.templates.print.preview", &input)
                    .await?;
                Detail {
                    title: row.label,
                    wording: String::new(),
                    preview: None,
                    sample_pdf: reply["preview_path"].as_str().map(str::to_owned),
                }
            }
        });
        Ok(())
    }

    async fn event(&mut self, scope: &Scope, value: &Value) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self.columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "view" => {
                let id = get("key").ok_or(Error::Invalid)?.to_owned();
                if let Err(error) = self.inspect(scope, &id).await {
                    if matches!(error, Error::Unauthorized | Error::StepUpRequired { .. }) {
                        return Err(error);
                    }
                    self.detail = None;
                    self.flash = Some((
                        StatusKind::Error,
                        "The wording could not be shown. Reload the page and try again.".into(),
                    ));
                }
            }
            "close_view" => self.detail = None,
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn render(&mut self, scope: &Scope) -> Result<String> {
        self.load(scope).await?;
        let can_audit = {
            let client = self.pages.db.get().await?;
            bilibi_authz::effective_capabilities(&**client, scope)
                .await?
                .contains(AUDIT_LIST)
        };
        let kind = self.state.filters.get("kind").map_or("all", String::as_str);
        let status = self
            .state
            .filters
            .get("status")
            .map_or("all", String::as_str);
        let search = self.state.search.to_lowercase();
        let rows: Vec<Row> = self
            .rows
            .iter()
            .filter(|row| kind == "all" || row.kind.key() == kind)
            .filter(|row| match status {
                "standard" => !row.customised,
                "customised" => row.customised,
                _ => true,
            })
            .filter(|row| {
                search.is_empty()
                    || row.label.to_lowercase().contains(&search)
                    || row.used_for.to_lowercase().contains(&search)
            })
            .cloned()
            .collect();
        let page = self.state.paginate(&rows);
        let counts = page.counts;
        self.shown = page.entries.len();
        if self.rows_changed {
            self.columns.load(page.entries, |row| row.id.clone());
        }
        let history = if can_audit {
            let query = HashMap::from([("search".to_owned(), "base/templates".to_owned())]);
            render(IconButton {
                href: &params::address("/audit/mutations", &query),
                ..IconButton::new("history", "History of template changes")
            })?
        } else {
            Html::EMPTY
        };
        let header = render(Header {
            title: Html::text("Templates"),
            subtitle:
                "Email and message wording, and print layouts such as invoices and delivery orders.",
            actions: history,
            ..Header::default()
        })?;
        let mut line = Html::text("Change a template with your AI app. Set it up in ");
        line.push(&render(ActionLink {
            href: "/settings/ai-connections",
            body: Html::text("My settings › AI connections"),
            ..ActionLink::default()
        })?);
        let help = render(Alert {
            id: "templates-help",
            kind: StatusKind::Info,
            body: line,
            ..Alert::default()
        })?;
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "templates-filters",
            vec![
                ToolbarControl::search(
                    "templates-search",
                    "search",
                    "Search templates",
                    &form["search"],
                    "Search by name...",
                ),
                ToolbarControl::select(
                    "templates-kind",
                    "kind",
                    "Type",
                    &form["kind"],
                    vec![
                        Choice::new("All", "all"),
                        Choice::new("Wording", "wording"),
                        Choice::new("Print layout", "print"),
                    ],
                ),
                ToolbarControl::select(
                    "templates-status",
                    "status",
                    "Status",
                    &form["status"],
                    vec![
                        Choice::new("All", "all"),
                        Choice::new("Standard", "standard"),
                        Choice::new("Customised", "customised"),
                    ],
                ),
            ],
        ))?;
        let mut table_rows = Vec::with_capacity(page.entries.len());
        for row in page.entries {
            let mut table_row = FlexRow::new(row.id.clone())
                .slot("label", Html::text(&row.label))
                .slot("kind", Html::text(row.kind.noun()))
                .slot("used_for", Html::text(&row.used_for))
                .slot(
                    "status",
                    Html::text(if row.customised {
                        "Customised"
                    } else {
                        "Standard"
                    }),
                );
            table_row.actions = render(IconButton {
                event: "view",
                name: "key",
                value: &row.id,
                ..IconButton::new("eye", "View wording and preview")
            })?;
            table_rows.push(table_row);
        }
        let mut table = FlexTable::new("templates-table", self.columns.flex_columns(), table_rows);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.add_query = &self.columns.add_query;
        table.caption = "Templates";
        table.framed = false;
        table.actions = true;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No template matches these filters.",
            )));
        }
        let mut body = render(table)?;
        body.push(&render(Pagination::new(
            "templates-pagination",
            counts,
            &PAGE_SIZES,
        ))?);
        let card = render(Card {
            id: "templates-card",
            inner_class: "p-0",
            body,
            ..Card::default()
        })?;
        let dialog = match &self.detail {
            Some(detail) => {
                let mut body = Html::EMPTY;
                let block = |id: &str, name: &str, title: &str, text: &str| -> Result<Html> {
                    let mut html = render(SectionHeading {
                        title,
                        id: &format!("{id}-heading"),
                        ..SectionHeading::default()
                    })?;
                    html.push(&render(InlineLongText {
                        field: InlineField::new(id, name, title, text).readonly(),
                        rows: 4,
                    })?);
                    Ok(html)
                };
                if !detail.wording.is_empty() {
                    body.push(&block(
                        "templates-view-wording",
                        "wording",
                        "Wording",
                        &detail.wording,
                    )?);
                }
                // A preview that reads the same as the wording says nothing more.
                if let Some(preview) = detail.preview.as_ref().filter(|p| **p != detail.wording) {
                    body.push(&block(
                        "templates-view-preview",
                        "preview",
                        "Preview with sample facts",
                        preview,
                    )?);
                }
                if let Some(path) = &detail.sample_pdf {
                    body.push(&render(Button {
                        href: path,
                        body: Html::text("Open sample PDF"),
                        ..Button::default()
                    })?);
                }
                render(Modal {
                    id: "templates-view",
                    title: &detail.title,
                    cancel_event: "close_view",
                    close_icon: true,
                    width: ModalWidth::Wide,
                    body,
                    ..Modal::default()
                })?
            }
            None => Html::EMPTY,
        };
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        View {
            flash,
            header,
            help,
            toolbar,
            card,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Event(value) => self.event(request.scope, value).await?,
            }
            let html = self.render(request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                rows: self.shown,
                ..LiveBody::default()
            })
        })
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Templates")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation != "index" {
                return Err(Error::NotFound);
            }
            let html = Index::new(self.clone(), request.query)?
                .render(scope)
                .await?;
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(match request.operation {
                "index" => Some(Box::new(Index::new(self.clone(), request.query)?)
                    as Box<dyn LiveState<Scope, Error>>),
                _ => None,
            })
        })
    }
}
